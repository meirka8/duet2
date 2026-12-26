// SPDX-License-Identifier: MIT
//! T-5.3.7's Find Files dialog (Alt+F7 or F9, `tool.search`, FR-TOOL-04): name
//! masks or a name regex, content search, size/date/kind filters, results
//! streamed in while the search runs, "go to file", and **feed to panel**.
//!
//! The search itself is `duet_search` (masks, content matcher, the
//! parallel walk -- see that crate's docs); this module is the form in
//! front of it and the list behind it.
//!
//! # Fields and toggles
//!
//! Eight text fields, in Tab order: *Search for* (a Total Commander mask
//! such as `*.c;*.h | *.bak .git/`, or with Alt+E a regex on the file
//! name), *Search in* (`;`-separated folders, pre-filled with the panel's
//! folder), *Containing* (text to find inside files; empty means no
//! content search), size from/to (`10k`, `1.5G`), modified after/before
//! (`2026-01-31`, `2026-01-31 14:00`, or an age: `7d`, `12h`), and
//! *Subfolder levels*: how deep below each folder to search (empty = every
//! level, `0` = the folder itself only).
//!
//! The switches are `Alt+letter` chords, Total Commander's own dialog
//! accelerator style, each also clickable in the dialog:
//!
//! | Key | Switch |
//! |---|---|
//! | Alt+E | name is a regular expression |
//! | Alt+X | text is a regular expression |
//! | Alt+V | case sensitive (names and text) |
//! | Alt+W | whole words (text) |
//! | Alt+O | find files *not* containing the text |
//! | Ctrl+E | text encoding (UTF-8, +UTF-16, UTF-16, windows-1252/1251/1255, KOI8-R) -- the viewer's key |
//! | Alt+B | skip binary files |
//! | Alt+K | files and directories / files only / directories only |
//! | Alt+H | include hidden entries |
//! | Alt+Y | follow symlinks |
//! | Alt+M | stay on one filesystem |
//! | Alt+A | search archives too (TC's "Search archives", with a letter of Duet's own; see below) |
//! | Alt+L | feed the results to the panel (TC's "Feed to listbox", same accelerator) |
//! | Alt+S | the archives that were not searched, instead of the results, and back |
//!
//! None of these chords is claimed by the text input's own key context
//! (`gpui-component`'s `InputState` binds only Alt+arrows/Backspace/
//! Delete on Linux), so they work with a field focused, which is how they
//! are used. They are Duet's own choices except Alt+L; `docs/keymap-tc.csv`
//! has no rows for the dialog's internals.
//!
//! # Keyboard model
//!
//! Enter in any field starts the search (a running one is replaced).
//! Escape stops a running search, or closes the dialog when none runs.
//! Tab/Shift+Tab walk the fields and then the result list -- caught as the
//! `IndentInline`/`OutdentInline` actions a single-line `InputState`
//! propagates, the way `conflict_dialog` does it. In the list,
//! Up/Down/PageUp/PageDown/Home/End move, and Enter goes to the result:
//! the dialog closes and the panel opens the result's folder with the
//! cursor on it (TC's "Go to file"). F3 views it: the viewer covers the
//! dialog, which is there again when it closes. When a search finishes with results
//! while the focus is still in a field, the focus moves to the list, as
//! in TC; not when something was typed since the search began, which may be
//! half of the next one.
//!
//! In a dialog too low for the whole form, the form is folded to one line
//! while the keyboard is in a list with results, and the list has the room.
//! Tab, Shift+Tab, a switch's key or a click on the line unfold it, with the
//! focus in a field. A click on a row doesn't fold it: the rows would move
//! between the two clicks of a double click. The next key that moves the
//! cursor does.
//!
//! # Archives
//!
//! With Alt+A (off by default) the files Enter opens as folders are searched
//! like folders, archives in them included, under the limits in
//! `settings.toml` (`Archives::for_search`). A line says what that costs.
//!
//! A result in an archive has a path to show, `/home/u/a.zip/docs/x`, that
//! names no file, or worse, another one. What acts on a result goes by its
//! [`target`]: Enter goes there through the panel's own opening of archives,
//! F3 opens the archive for the viewer ([`Viewing`]; Esc gives that up), and
//! feeding the panel leaves it out and says so.
//!
//! Archives that were not searched, or only in part, are counted beside the
//! status line; Alt+S lists them with the reason.
//!
//! # Streaming
//!
//! `duet_search::start` runs the walk on its own threads and calls a sink
//! from them; the sink forwards each event into a Tokio unbounded channel
//! that one `cx.spawn` task drains, applying everything queued since its
//! last wake-up in one update (so a burst of hit batches costs one
//! re-render, not one per batch). The UI thread never touches the
//! filesystem. Each search gets its own channel and a generation number,
//! so nothing from a replaced search can land in the next one's list;
//! dropping the `SearchHandle` (a new search, Escape, closing the dialog)
//! cancels the walk.
//!
//! # Feed to panel
//!
//! Alt+L stops a running search and hands what has been found to
//! `Workspace::feed_search_results`, which shows it in the panel the
//! dialog was opened from as a synthetic listing (`file_table::FedListing`):
//! every entry named by its path relative to the search root, so the
//! listing supports the whole selection and operation model -- F5/F6/F8,
//! Enter, F3, Ctrl+Q, the clipboard -- with no second code path.
//!
//! A long list is named and sorted off the UI thread first; Esc gives up.
//!
//! # What persists
//!
//! The fields (except *Search in*, which always starts at the panel's
//! folder) and switches survive closing and reopening the dialog within a
//! session ([`SearchMemory`]), so refining a search is one Alt+F7 away.
//! The results do not, as in TC.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use duet_index::{DirectoryModel, SortOptions};
use duet_search::{
    ContentEncodings, ContentSpec, KindFilter, Place, SearchEvent, SearchHandle, SearchHit,
    SearchProgress, SearchSink, SearchSpec, SkippedArchive, parse_roots, parse_size, parse_time,
    relative_name,
};
use duet_types::{EntryKind, ErrorKind, VPath};
use duet_vfs::mount::{CacheDirProblem, CacheDirRefused};
use duet_widgets::compat::cut_with_ellipsis;
use duet_widgets::cut;
use duet_widgets::input::{
    Escape, IndentInline, InputEvent, InputState, NameField, OutdentInline, focus_and_select,
};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Bounds, ClickEvent, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Pixels, Render,
    ScrollStrategy, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    UniformListScrollHandle, WeakEntity, Window, actions, div, point, px, uniform_list,
};

use crate::archives::{Archives, OpenError, OpenTicket, archive_trouble};
use crate::dialog_job::focus_at_end;
use crate::entry_key::listed_name;
use crate::file_table::{fed_model, write_date, write_size};
use crate::location::{PanelLocation, escape_for_display};
use crate::viewer::ViewPlace;
use crate::workspace::{NoticeLevel, Workspace};

actions!(
    duet_search_dialog,
    [
        SearchToggleNameRegex,
        SearchToggleTextRegex,
        SearchToggleCase,
        SearchToggleWholeWords,
        SearchToggleNotContaining,
        SearchCycleEncoding,
        SearchToggleSkipBinary,
        SearchCycleKind,
        SearchToggleHidden,
        SearchToggleSymlinks,
        SearchToggleOneFilesystem,
        SearchToggleArchives,
        SearchToggleSkipped,
        SearchFeedToPanel,
        SearchResultsUp,
        SearchResultsDown,
        SearchResultsPageUp,
        SearchResultsPageDown,
        SearchResultsHome,
        SearchResultsEnd,
        SearchResultsOpen,
        SearchResultsView,
        SearchResultsEscape,
        SearchFocusNext,
        SearchFocusPrev,
    ]
);

/// The result list takes whatever height the dialog has left over (the
/// workspace sizes the dialog to the window), but never less than this
/// many rows.
const MIN_RESULT_ROWS: f32 = 3.0;
/// In a window lower than this the dialog's lines are closer together.
const LOW_WINDOW: f32 = 640.;
const ROW_HEIGHT: f32 = 20.0;
/// A window that keeps its width for this long is not being dragged.
const WINDOW_IS_STILL: Duration = Duration::from_millis(150);
const ROW_TEXT_SIZE: Pixels = px(12.);
const ROW_PADDING: f32 = 8.;
const COLUMN_GAP: f32 = 12.;
const ARCHIVE_COLUMN: f32 = 64.;
const SIZE_COLUMN: f32 = 80.;
const DATE_COLUMN: f32 = 110.;
/// The list for a panel is made at once from no more results than this, and
/// off the UI thread from more.
const FEED_AT_ONCE: usize = 2_000;
/// How often the progress of an archive being opened is shown.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);

/// Registers the dialog's chords -- see the module doc comment's table.
/// Called once from `workspace::run`.
pub(crate) fn bind_search_dialog_keys(cx: &mut App) {
    const DIALOG: Option<&str> = Some("SearchDialog");
    const LIST: Option<&str> = Some("SearchResults");
    cx.bind_keys([
        KeyBinding::new("alt-e", SearchToggleNameRegex, DIALOG),
        KeyBinding::new("alt-x", SearchToggleTextRegex, DIALOG),
        KeyBinding::new("alt-v", SearchToggleCase, DIALOG),
        KeyBinding::new("alt-w", SearchToggleWholeWords, DIALOG),
        KeyBinding::new("alt-o", SearchToggleNotContaining, DIALOG),
        KeyBinding::new("ctrl-e", SearchCycleEncoding, DIALOG),
        KeyBinding::new("alt-b", SearchToggleSkipBinary, DIALOG),
        KeyBinding::new("alt-k", SearchCycleKind, DIALOG),
        KeyBinding::new("alt-h", SearchToggleHidden, DIALOG),
        KeyBinding::new("alt-y", SearchToggleSymlinks, DIALOG),
        KeyBinding::new("alt-m", SearchToggleOneFilesystem, DIALOG),
        KeyBinding::new("alt-a", SearchToggleArchives, DIALOG),
        KeyBinding::new("alt-s", SearchToggleSkipped, DIALOG),
        KeyBinding::new("alt-l", SearchFeedToPanel, DIALOG),
        KeyBinding::new("up", SearchResultsUp, LIST),
        KeyBinding::new("down", SearchResultsDown, LIST),
        KeyBinding::new("pageup", SearchResultsPageUp, LIST),
        KeyBinding::new("pagedown", SearchResultsPageDown, LIST),
        KeyBinding::new("home", SearchResultsHome, LIST),
        KeyBinding::new("end", SearchResultsEnd, LIST),
        KeyBinding::new("enter", SearchResultsOpen, LIST),
        KeyBinding::new("f3", SearchResultsView, LIST),
        KeyBinding::new("escape", SearchResultsEscape, LIST),
        KeyBinding::new("tab", SearchFocusNext, LIST),
        KeyBinding::new("shift-tab", SearchFocusPrev, LIST),
    ]);
}

/// The dialog's switches -- see the module doc comment's table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SearchOptions {
    pub(crate) name_regex: bool,
    pub(crate) text_regex: bool,
    pub(crate) case_sensitive: bool,
    pub(crate) whole_words: bool,
    pub(crate) not_containing: bool,
    pub(crate) encodings: ContentEncodings,
    pub(crate) skip_binary: bool,
    pub(crate) kind: KindFilter,
    pub(crate) include_hidden: bool,
    pub(crate) follow_symlinks: bool,
    pub(crate) one_filesystem: bool,
    pub(crate) in_archives: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            name_regex: false,
            text_regex: false,
            case_sensitive: false,
            whole_words: false,
            not_containing: false,
            encodings: ContentEncodings::Utf8,
            skip_binary: false,
            kind: KindFilter::Any,
            // TC finds hidden files too; a search that silently skipped
            // every dotfile would read as "not found".
            include_hidden: true,
            follow_symlinks: false,
            one_filesystem: false,
            in_archives: false,
        }
    }
}

/// The text fields, as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchFields {
    pub(crate) name: String,
    pub(crate) roots: String,
    pub(crate) content: String,
    pub(crate) size_min: String,
    pub(crate) size_max: String,
    pub(crate) after: String,
    pub(crate) before: String,
    pub(crate) depth: String,
}

impl Default for SearchFields {
    fn default() -> Self {
        Self {
            name: "*".to_string(),
            roots: String::new(),
            content: String::new(),
            size_min: String::new(),
            size_max: String::new(),
            after: String::new(),
            before: String::new(),
            depth: String::new(),
        }
    }
}

/// What reopening the dialog restores -- see the module doc comment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SearchMemory {
    pub(crate) fields: SearchFields,
    pub(crate) options: SearchOptions,
}

/// The fields and switches as a [`SearchSpec`], or a message saying what
/// is wrong with them. `base` resolves relative folders (the panel's
/// folder), `home` expands `~`, `now` anchors ages like `7d`.
pub(crate) fn build_spec(
    fields: &SearchFields,
    options: &SearchOptions,
    base: &Path,
    home: Option<&Path>,
    now: i64,
) -> Result<SearchSpec, String> {
    // The panel's own folder as it is, whatever is in its name.
    let roots = if fields.roots == base.to_string_lossy() {
        vec![base.to_path_buf()]
    } else {
        parse_roots(&fields.roots, base, home)
    };
    if roots.is_empty() {
        return Err("Enter a folder to search in.".to_string());
    }
    // It would be found only by chance (`duet_search::content`).
    if fields.content.contains('\n') {
        return Err(
            "Files are searched line by line: the text to find can\u{2019}t have a line break \
             in it."
                .to_string(),
        );
    }
    let content = (!fields.content.is_empty()).then(|| ContentSpec {
        text: fields.content.clone(),
        regex: options.text_regex,
        case_sensitive: options.case_sensitive,
        whole_words: options.whole_words,
        not_containing: options.not_containing,
        encodings: options.encodings,
        skip_binary: options.skip_binary,
    });
    let depth = match fields.depth.trim() {
        "" => None,
        text => Some(text.parse::<u32>().map_err(|_| {
            format!("Subfolder levels \u{201c}{text}\u{201d} is not a whole number.")
        })?),
    };
    let name = fields.name.trim();
    Ok(SearchSpec {
        roots,
        name: if name.is_empty() { "*" } else { name }.to_string(),
        name_regex: options.name_regex,
        name_case_sensitive: options.case_sensitive,
        content,
        size_min: parse_size(&fields.size_min)?,
        size_max: parse_size(&fields.size_max)?,
        modified_after: parse_time(&fields.after, now)?,
        modified_before: parse_time(&fields.before, now)?,
        kind: options.kind,
        include_hidden: options.include_hidden,
        follow_symlinks: options.follow_symlinks,
        one_filesystem: options.one_filesystem,
        max_depth: depth,
    })
}

/// How a fed listing describes itself in the panel header and tab:
/// `*.rs`, `/^img_\d+/`, `*.rs containing "todo"`. Ready to show.
pub(crate) fn listing_label(spec: &SearchSpec) -> String {
    let mut label = if spec.name_regex {
        format!("/{}/", escape_for_display(&spec.name))
    } else {
        escape_for_display(&spec.name).into_owned()
    };
    if let Some(content) = &spec.content {
        let verb = if content.not_containing {
            "not containing"
        } else {
            "containing"
        };
        let text = escape_for_display(&content.text);
        label.push_str(&format!(" {verb} \u{201c}{text}\u{201d}"));
    }
    label
}

/// [`listing_label`] for a panel fed with what a search found on disk:
/// `found` results, less the `left_out` ones in archives. It has no other
/// place to say that there are `more`. That comes first: a panel's header
/// and a tab cut the end off.
fn fed_label(label: &str, more: bool, found: usize, left_out: usize) -> String {
    let (found, left) = (group_digits(found as u64), group_digits(left_out as u64));
    match (more, left_out) {
        (false, 0) => label.to_string(),
        (true, 0) => format!("first {found} of {label}"),
        (false, _) => format!("without {left} in archives: {label}"),
        (true, _) => format!("first {found}, without {left} in archives: {label}"),
    }
}

/// The notice for a panel fed without `count` results.
fn left_out_text(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some(
            "1 result is in an archive and was left out: a panel can\u{2019}t list results from \
             archives yet."
                .to_string(),
        ),
        n => Some(format!(
            "{} results are in archives and were left out: a panel can\u{2019}t list results from \
             archives yet.",
            group_digits(n as u64)
        )),
    }
}

/// The list for a panel: the results on disk, named relative to `root`.
fn model_of(results: &[SearchHit], root: &Path, sort: SortOptions) -> DirectoryModel {
    let on_disk = results
        .iter()
        .filter_map(|hit| Some((relative_name(root, hit.on_disk()?), &hit.metadata)));
    fed_model(on_disk, sort)
}

/// Where a result is: what acts on it goes by this, never by the path shown.
fn target(hit: &SearchHit) -> PanelLocation {
    place_of(hit.in_archive(), &hit.shown())
}

fn place_of(in_archive: Option<&VPath>, shown: &Path) -> PanelLocation {
    match in_archive {
        Some(at) => PanelLocation::Virtual(at.clone()),
        None => PanelLocation::Local(shown.to_path_buf()),
    }
}

/// What searching archives costs: `(the line, whether it warns)`.
fn cost_text(by_content: bool) -> (&'static str, bool) {
    if by_content {
        (
            "Archives: every file in them is unpacked and read, which can take much longer.",
            true,
        )
    } else {
        (
            "Archives: only their lists of files are read (a compressed .tar is unpacked for \
             that too).",
            false,
        )
    }
}

/// Why an archive was not searched, or not all of it.
fn skipped_text(archive: &SkippedArchive) -> String {
    if let Some(refused) = &archive.cache_dir {
        return cache_dir_text(refused, archive.partly);
    }
    let text = match (archive.reason, archive.partly) {
        (ErrorKind::NeedsPassword | ErrorKind::BadPassword, false) => {
            "Not searched: it is password-protected."
        }
        (ErrorKind::NeedsPassword | ErrorKind::BadPassword, true) => {
            "Searched in part: files in it are password-protected."
        }
        (ErrorKind::Memory, false) => "Not searched: it takes more memory than a search may use.",
        (ErrorKind::Memory, true) => {
            "Searched in part: the rest takes more memory than a search may use."
        }
        (ErrorKind::Space, false) => {
            "Not searched: there isn\u{2019}t enough free disk space for its temporary copy."
        }
        (ErrorKind::Space, true) => {
            "Searched in part: there isn\u{2019}t enough free disk space for temporary copies."
        }
        (ErrorKind::Permission, false) => {
            "Not searched: you don\u{2019}t have permission to read it."
        }
        (ErrorKind::Permission, true) => {
            "Searched in part: you don\u{2019}t have permission to read all of it."
        }
        (ErrorKind::Retryable, false) => "Not searched: it changed meanwhile.",
        (ErrorKind::Retryable, true) => "Searched in part: it changed meanwhile.",
        (_, false) => {
            return format!("Not searched: {}", archive_trouble(&archive.message, false));
        }
        (_, true) => {
            return format!(
                "Searched in part: {}",
                archive_trouble(&archive.message, true)
            );
        }
    };
    text.to_string()
}

/// The folder results are named relative to: the root itself, or the
/// deepest folder every root is under.
pub(crate) fn common_root(roots: &[PathBuf]) -> PathBuf {
    let Some(first) = roots.first() else {
        return PathBuf::from("/");
    };
    let mut common = first.clone();
    for root in &roots[1..] {
        while !root.starts_with(&common) {
            if !common.pop() {
                return PathBuf::from("/");
            }
        }
    }
    common
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    Running,
    Done { elapsed: Duration, cancelled: bool },
}

/// An archive being opened to view a result in it (F3). Dropping it cancels.
struct Viewing {
    /// The archive's name, ready to show.
    name: String,
    at: VPath,
    ticket: OpenTicket,
    task: tokio::task::AbortHandle,
}

impl Drop for Viewing {
    fn drop(&mut self) {
        self.ticket.cancel();
        self.task.abort();
    }
}

/// The same when the fault is not the archive's but that of the folder for
/// Duet's temporary copies.
fn cache_dir_text(refused: &CacheDirRefused, partly: bool) -> String {
    let dir = refused.dir.to_string_lossy();
    let dir = escape_for_display(&dir);
    let why = match refused.problem {
        CacheDirProblem::OthersCanChangeIt => format!(
            "Duet keeps its temporary copies in \u{201c}{dir}\u{201d}, and other users can change \
             that folder. Take their write permission away and search again."
        ),
        CacheDirProblem::BelongsToAnotherUser => format!(
            "Duet keeps its temporary copies in \u{201c}{dir}\u{201d}, and that folder belongs to \
             another user."
        ),
        CacheDirProblem::NotAFolder => format!(
            "Duet keeps its temporary copies in \u{201c}{dir}\u{201d}, and that is a link or a \
             file, not a folder."
        ),
        CacheDirProblem::NoAccess => format!(
            "Duet keeps its temporary copies in \u{201c}{dir}\u{201d}, and you don\u{2019}t have \
             permission to use that folder."
        ),
    };
    if partly {
        format!("Searched in part: {why}")
    } else {
        format!("Not searched: {why}")
    }
}

/// Which of the dialog's focus stops has the focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Field(usize),
    Results,
}

/// The dialog. `Workspace::open_search_dialog` is the only constructor
/// call site.
pub(crate) struct SearchDialogState {
    /// Tab order: name, roots, content, size from, size to, after,
    /// before, depth.
    inputs: [NameField; 8],
    options: SearchOptions,
    /// The panel's folder: what relative *Search in* entries mean.
    base: PathBuf,
    /// Shared with [`Self::feeding`], and let go of off the UI thread.
    results: Arc<Vec<SearchHit>>,
    /// How many of [`Self::results`] are in archives.
    in_archives: usize,
    /// The archives not searched, or not all of them; the first thousand.
    skipped: Vec<SkippedArchive>,
    /// Alt+S: [`Self::skipped`] is listed instead of [`Self::results`].
    lists_skipped: bool,
    /// Some of an archive in [`Self::skipped`] was searched.
    any_partly: bool,
    /// The search shown went into archives.
    searched_archives: bool,
    skipped_cursor: usize,
    skipped_scroll: UniformListScrollHandle,
    viewing: Option<Viewing>,
    /// The list for the panel is being made (Alt+L). Dropping it gives up.
    feeding: Option<gpui::Task<()>>,
    /// Bumped per [`Self::viewing`].
    viewing_seq: u64,
    /// The core's, for reading archives.
    runtime: tokio::runtime::Handle,
    /// What a search may find at most, instead of the default.
    #[cfg(test)]
    pub(crate) limits: Option<duet_search::walk::HitLimits>,
    /// What [`Self::results`] are named relative to, for this search.
    results_root: PathBuf,
    /// The search the results came from, for the fed listing's label.
    results_label: String,
    cursor: usize,
    results_focus: FocusHandle,
    /// The fields, in a window too low for all of the dialog.
    form_scroll: gpui::ScrollHandle,
    /// The keyboard went to the list: the form is folded if it has to be.
    may_fold: bool,
    /// The form is drawn as one line -- see the module documentation.
    folded: bool,
    /// The field to focus at the next render, as it unfolds the form.
    pending_field: Option<usize>,
    /// The window's size the last time, and the least height that has room
    /// for the whole form, as far as is known.
    window_size: gpui::Size<Pixels>,
    whole_from: Pixels,
    /// The width that was found at.
    whole_at: Pixels,
    /// Runs while a folded form may have room again, until the window is not
    /// being made wider any more: to find out, all of it is drawn once.
    unfolding: Option<gpui::Task<()>>,
    /// Frames with the whole form.
    #[cfg(test)]
    pub(crate) unfolded_frames: usize,
    scroll: UniformListScrollHandle,
    phase: Phase,
    progress: SearchProgress,
    /// The first error the walk reported (a folder it could not read...).
    first_error: Option<String>,
    /// What is wrong with the fields, shown until the next start.
    form_error: Option<String>,
    /// [`Self::form_error`] is an answer, not an error.
    is_hint: bool,
    /// Whether a field's refusal of a text, [`Self::form_error`] and the
    /// folded form were drawn the last time.
    drawn_below: (bool, bool, bool),
    handle: Option<SearchHandle>,
    /// Bumped per search; events from an older one are dropped.
    generation: u64,
    started: Option<Instant>,
    /// Set when a search finishes with results; the next render moves the
    /// focus to the list if it is still in a field (TC's behaviour) and
    /// [`Self::has_typed`] doesn't say no.
    pending_focus_results: bool,
    /// Whether a field was edited since the search began, and what was in
    /// the fields then.
    is_edited: bool,
    searched: SearchFields,
    /// Whether the list had the focus at the start of this render --
    /// `render_row` paints the cursor row by it.
    results_focus_is_focused: bool,
    workspace: WeakEntity<Workspace>,
    _subscriptions: Vec<Subscription>,
}

impl SearchDialogState {
    pub(crate) fn new(
        memory: SearchMemory,
        base: PathBuf,
        runtime: tokio::runtime::Handle,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let fields = SearchFields {
            roots: base.to_string_lossy().into_owned(),
            ..memory.fields
        };
        let make = |value: String,
                    placeholder: &'static str,
                    window: &mut Window,
                    cx: &mut Context<Self>| {
            NameField::new(&value, placeholder, window, cx)
        };
        let inputs = [
            make(fields.name, "*.txt *.md  |  *.bak .git/", window, cx),
            make(fields.roots, "Folder(s), separated by ;", window, cx),
            make(
                fields.content,
                "Text to find inside files (optional)",
                window,
                cx,
            ),
            make(fields.size_min, "e.g. 10k", window, cx),
            make(fields.size_max, "e.g. 2G", window, cx),
            make(fields.after, "2026-01-31 or 7d", window, cx),
            make(fields.before, "2026-12-31 14:00", window, cx),
            make(fields.depth, "all", window, cx),
        ];
        let _subscriptions = inputs
            .iter()
            .map(|input| cx.subscribe_in(input.state(), window, Self::on_input_event))
            .collect();
        inputs[0].state().update(cx, |state, cx| {
            focus_and_select(state, usize::MAX, window, cx)
        });
        Self {
            inputs,
            options: memory.options,
            base,
            results: Arc::default(),
            in_archives: 0,
            skipped: Vec::new(),
            lists_skipped: false,
            any_partly: false,
            searched_archives: false,
            skipped_cursor: 0,
            skipped_scroll: UniformListScrollHandle::new(),
            viewing: None,
            feeding: None,
            viewing_seq: 0,
            runtime,
            #[cfg(test)]
            limits: None,
            results_root: PathBuf::new(),
            results_label: String::new(),
            cursor: 0,
            results_focus: cx.focus_handle(),
            form_scroll: gpui::ScrollHandle::new(),
            may_fold: false,
            folded: false,
            pending_field: None,
            window_size: gpui::Size::default(),
            whole_from: Pixels::ZERO,
            whole_at: Pixels::ZERO,
            unfolding: None,
            #[cfg(test)]
            unfolded_frames: 0,
            scroll: UniformListScrollHandle::new(),
            phase: Phase::Idle,
            progress: SearchProgress::default(),
            first_error: None,
            form_error: None,
            is_hint: false,
            drawn_below: (false, false, false),
            handle: None,
            generation: 0,
            started: None,
            pending_focus_results: false,
            is_edited: false,
            searched: SearchFields::default(),
            results_focus_is_focused: false,
            workspace,
            _subscriptions,
        }
    }

    fn fields(&self, cx: &App) -> SearchFields {
        let value = |ix: usize| self.inputs[ix].value(cx);
        SearchFields {
            name: value(0),
            roots: value(1),
            content: value(2),
            size_min: value(3),
            size_max: value(4),
            after: value(5),
            before: value(6),
            depth: value(7),
        }
    }

    /// What reopening the dialog should restore.
    pub(crate) fn memory(&self, cx: &App) -> SearchMemory {
        SearchMemory {
            fields: self.fields(cx),
            options: self.options,
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.phase == Phase::Running
    }

    #[cfg(test)]
    pub(crate) fn results(&self) -> &[SearchHit] {
        &self.results
    }

    /// Test-only: as if a search below `root` had found `results`.
    #[cfg(test)]
    pub(crate) fn set_results(&mut self, root: &Path, results: Vec<SearchHit>) {
        self.results_root = root.to_path_buf();
        self.results = Arc::new(results);
    }

    /// Test-only: puts the focus back in the name field, where Enter
    /// starts a search (a finished search leaves it in the list).
    #[cfg(test)]
    pub(crate) fn focus_name_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_stop(Stop::Field(0), window, cx);
    }

    #[cfg(test)]
    pub(crate) fn form_error(&self) -> Option<&str> {
        self.form_error.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn refusal(&self) -> Option<SharedString> {
        self.inputs.iter().find_map(NameField::refusal)
    }

    #[cfg(test)]
    pub(crate) fn options_mut(&mut self) -> &mut SearchOptions {
        &mut self.options
    }

    #[cfg(test)]
    pub(crate) fn field(&self, ix: usize) -> &NameField {
        &self.inputs[ix]
    }

    /// Test-only: sets a field the way typing would (see
    /// `MkdirDialogState::set_destination_value` for why tests don't
    /// simulate keystrokes into a focused input).
    #[cfg(test)]
    pub(crate) fn set_field(&self, ix: usize, value: &str, window: &mut Window, cx: &mut App) {
        self.inputs[ix].set_value(value, window, cx);
    }

    fn on_input_event(
        &mut self,
        _emitter: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } => self.start(window, cx),
            InputEvent::Change => {
                self.is_edited = true;
                // What searching archives costs depends on the text field.
                if self.options.in_archives {
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    /// Whether something was typed since the search began. A text an input
    /// method is still composing is in the field, but was no edit yet.
    fn has_typed(&self, cx: &App) -> bool {
        self.is_edited || self.fields(cx) != self.searched
    }

    /// Enter: (re)starts the search from the fields. See the module doc
    /// comment's "Streaming" section.
    pub(crate) fn start(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let spec = build_spec(
            &self.fields(cx),
            &self.options,
            &self.base,
            home.as_deref(),
            now,
        )
        .and_then(|spec| spec.compile().map(|c| (spec, c)).map_err(|e| e.to_string()))
        // It may have what was typed in it.
        .map_err(|message| written_out(&message));
        let with_archives = spec.and_then(|(spec, compiled)| {
            if !self.options.in_archives {
                return Ok((spec, compiled));
            }
            let archives = Archives::current(&self.runtime, cx)
                .for_search(self.runtime.clone())
                .map_err(|err| {
                    let why = escape_for_display(err.message()).into_owned();
                    format!("Archives can\u{2019}t be searched: {why}")
                })?;
            Ok((spec, compiled.in_archives(archives)))
        });
        let (spec, compiled) = match with_archives {
            Ok(pair) => pair,
            Err(message) => {
                self.say(message, cx);
                return;
            }
        };

        #[cfg(test)]
        let compiled = match self.limits {
            Some(limits) => compiled.with_limits(limits),
            None => compiled,
        };

        // Cancels a running search, without waiting for it.
        self.handle = None;
        self.viewing = None;
        self.feeding = None;
        self.generation += 1;
        let generation = self.generation;
        self.form_error = None;
        self.first_error = None;
        self.free_lists();
        self.in_archives = 0;
        self.lists_skipped = false;
        self.any_partly = false;
        self.searched_archives = self.options.in_archives;
        self.skipped_cursor = 0;
        self.results_root = common_root(&spec.roots);
        self.results_label = listing_label(&spec);
        self.cursor = 0;
        self.progress = SearchProgress::default();
        self.phase = Phase::Running;
        self.pending_focus_results = false;
        self.is_edited = false;
        self.searched = self.fields(cx);
        self.started = Some(Instant::now());

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SearchEvent>();
        let sink: SearchSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        self.handle = Some(duet_search::start(compiled, sink));
        cx.spawn(async move |this, cx| {
            while let Some(event) = rx.recv().await {
                let mut batch = vec![event];
                while let Ok(event) = rx.try_recv() {
                    batch.push(event);
                }
                let current = this
                    .update(cx, |this, cx| this.apply_events(generation, batch, cx))
                    .unwrap_or(false);
                if !current {
                    break;
                }
                // As in the workspace's loop over the queue's events: the
                // search reports its progress for as long as it runs.
                crate::workspace::yield_once().await;
            }
        })
        .detach();
        cx.notify();
    }

    /// Applies one drained batch. `false` once `generation` is stale (the
    /// draining task then stops).
    fn apply_events(
        &mut self,
        generation: u64,
        events: Vec<SearchEvent>,
        cx: &mut Context<Self>,
    ) -> bool {
        if generation != self.generation {
            return false;
        }
        for event in events {
            match event {
                SearchEvent::Hits(hits) => {
                    let in_archives = hits.iter().filter(|hit| hit.in_archive().is_some());
                    self.in_archives += in_archives.count();
                    Arc::make_mut(&mut self.results).extend(hits);
                }
                SearchEvent::Progress(progress) => self.progress = progress,
                SearchEvent::Error { path, message } => {
                    if self.first_error.is_none() {
                        let path = path.to_string_lossy();
                        let message = escape_for_display(&message);
                        self.first_error =
                            Some(format!("{}: {message}", escape_for_display(&path)));
                    }
                }
                SearchEvent::ArchiveSkipped(archive) => {
                    self.any_partly |= archive.partly;
                    self.skipped.push(archive);
                }
                SearchEvent::Finished {
                    progress,
                    elapsed,
                    cancelled,
                } => {
                    self.progress = progress;
                    self.phase = Phase::Done { elapsed, cancelled };
                    self.handle = None;
                    if !self.results.is_empty() {
                        self.pending_focus_results = true;
                    }
                }
            }
        }
        cx.notify();
        true
    }

    /// Escape, one step at a time: gives up what F3 or Alt+L is at, goes
    /// back to the results, stops a running search, closes the dialog.
    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.viewing.take().is_some() || self.feeding.take().is_some() {
            cx.notify();
            return;
        }
        if self.lists_skipped {
            self.toggle_skipped(window, cx);
            return;
        }
        if self.is_running() {
            self.stop(cx);
            return;
        }
        let memory = self.memory(cx);
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.close_search_dialog(memory, window, cx);
        });
    }

    /// Empties the lists. A million results take a tenth of a second to
    /// free: not on the UI thread.
    fn free_lists(&mut self) {
        let results = std::mem::take(&mut self.results);
        let skipped = std::mem::take(&mut self.skipped);
        if !results.is_empty() || !skipped.is_empty() {
            self.runtime
                .spawn_blocking(move || drop((results, skipped)));
        }
    }

    /// Cancels the running search; what has been found stays listed.
    pub(crate) fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.handle.take() {
            handle.cancel();
        }
        if self.is_running() {
            self.phase = Phase::Done {
                elapsed: self.started.map_or(Duration::ZERO, |s| s.elapsed()),
                cancelled: true,
            };
            // The walk's own `Finished` would arrive after this; nothing
            // from it is needed any more.
            self.generation += 1;
        }
        cx.notify();
    }

    /// Alt+L: hands the results to the panel. See the module doc comment.
    pub(crate) fn feed_to_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.results.is_empty() {
            self.say("Nothing to feed to the panel yet.".to_string(), cx);
            return;
        }
        if self.feeding.is_some() {
            return; // The key held down.
        }
        // (What is in an archive comes with T-6.1.11, step 3.)
        let left_out = self.in_archives;
        if left_out == self.results.len() {
            let message = "All the results are in archives, and a panel can\u{2019}t list results \
                           from archives yet. Enter on a result goes to it.";
            self.say(message.to_string(), cx);
            return;
        }
        self.stop(cx);
        self.viewing = None;
        let Ok(sort) = self
            .workspace
            .read_with(cx, |workspace, cx| workspace.search_target_sort(cx))
        else {
            return;
        };
        if self.results.len() <= FEED_AT_ONCE {
            let model = model_of(&self.results, &self.results_root, sort);
            self.feed(model, window, cx);
            return;
        }
        let (results, root) = (self.results.clone(), self.results_root.clone());
        let (tx, rx) = tokio::sync::oneshot::channel();
        #[cfg(test)]
        let runtime = self.runtime.clone();
        self.runtime.spawn_blocking(move || {
            #[cfg(test)]
            runtime.block_on(crate::file_table::listing_gate::pass(&root));
            // Given up, it is freed here.
            let _ = tx.send(model_of(&results, &root, sort));
        });
        self.feeding = Some(cx.spawn_in(window, async move |this, cx| {
            let Ok(model) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(task) = this.feeding.take() {
                    task.detach(); // This one.
                }
                this.feed(model, window, cx);
            });
        }));
        cx.notify();
    }

    /// Closes the dialog and has the panel show `model`, unless something
    /// came up over the dialog meanwhile.
    fn feed(&mut self, model: DirectoryModel, window: &mut Window, cx: &mut Context<Self>) {
        let on_top = self
            .workspace
            .read_with(cx, |workspace, _| workspace.search_dialog_is_on_top());
        if !on_top.unwrap_or(false) {
            let message = "The results were not given to the panel, because another dialog opened \
                           first. Alt+L tries again.";
            self.hint(message.to_string(), cx);
            return;
        }
        let (root, left_out) = (self.results_root.clone(), self.in_archives);
        let found = self.results.len();
        let label = fed_label(&self.results_label, self.progress.more, found, left_out);
        let memory = self.memory(cx);
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.feed_search_results(memory, root, label, model, window, cx);
            if let Some(message) = left_out_text(left_out) {
                workspace.push_pending_notice(NoticeLevel::Warning, message, cx);
            }
        });
    }

    /// Where the entry under the list's cursor is, and whether it is a folder.
    fn cursor_target(&self) -> Option<(PanelLocation, bool)> {
        if self.lists_skipped {
            let archive = self.skipped.get(self.skipped_cursor)?;
            let place = place_of(archive.in_archive.as_ref(), &archive.path);
            return Some((place, false));
        }
        let hit = self.results.get(self.cursor)?;
        Some((target(hit), hit.metadata.kind == EntryKind::Directory))
    }

    /// Enter on a result: the panel goes to it. See the module doc comment.
    fn open_cursor_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((found, _)) = self.cursor_target() else {
            return;
        };
        self.viewing = None;
        self.feeding = None;
        self.stop(cx);
        let memory = self.memory(cx);
        let workspace = self.workspace.clone();
        let _ = workspace.update(cx, |workspace, cx| {
            workspace.go_to_search_result(memory, &found, window, cx);
        });
    }

    /// F3 on a result: the viewer shows it, for one in an archive once that
    /// is open. A search goes on meanwhile; a list being made for the panel
    /// is given up, as by Enter.
    fn view_cursor_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((found, is_folder)) = self.cursor_target() else {
            return;
        };
        let (Some(folder), Some(name)) = (found.parent(), found.file_name()) else {
            return;
        };
        self.form_error = None;
        if is_folder {
            self.hint(folder_text(&name), cx);
            return;
        }
        match &found {
            PanelLocation::Local(path) if path.to_str().is_none() => {
                let message = match folder.up_to_valid() {
                    Some((_, broken)) => {
                        let folder = escape_for_display(listed_name(&broken));
                        format!(
                            "The name of the folder \u{201c}{folder}\u{201d} is not valid text \
                             (UTF-8), so Duet can\u{2019}t view what is in it."
                        )
                    }
                    None => format!(
                        "The name of \u{201c}{}\u{201d} is not valid text (UTF-8), so Duet \
                         can\u{2019}t view it.",
                        escape_for_display(&name)
                    ),
                };
                self.say(message, cx);
            }
            PanelLocation::Local(_) => {
                self.viewing = None;
                self.feeding = None;
                cx.notify();
                let place = ViewPlace {
                    location: folder,
                    archive: None,
                };
                self.show_viewer(place, name.into_owned(), window, cx);
            }
            PanelLocation::Virtual(at) => {
                self.feeding = None;
                cx.notify();
                self.view_in_archive(at.clone(), folder, name.into_owned(), window, cx);
            }
        }
    }

    fn show_viewer(
        &mut self,
        place: ViewPlace,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = format!(
            "\u{201c}{}\u{201d} was not shown, because another dialog opened first. F3 tries again.",
            escape_for_display(&name)
        );
        let shown = self.workspace.clone().update(cx, |workspace, cx| {
            workspace.view_search_result(place, name, window, cx)
        });
        if !shown.unwrap_or(false) {
            self.hint(message, cx);
        }
    }

    fn say(&mut self, message: String, cx: &mut Context<Self>) {
        self.form_error = Some(message);
        self.is_hint = false;
        cx.notify();
    }

    /// Answers a key that has nothing to do here; no error.
    fn hint(&mut self, message: String, cx: &mut Context<Self>) {
        self.say(message, cx);
        self.is_hint = true;
    }

    /// Opens the archive the file `at` is in, through the panels' own table,
    /// and then the viewer on it. What went wrong is said in the dialog.
    fn view_in_archive(
        &mut self,
        at: VPath,
        folder: PanelLocation,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.viewing.as_ref().is_some_and(|v| v.at == at) {
            return; // The key held down.
        }
        let archive = at
            .mount()
            .parent()
            .and_then(|file| file.inner().file_name());
        let archive = archive.unwrap_or_default().to_string();
        let archives = Archives::current(&self.runtime, cx);
        let ticket = OpenTicket::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        #[cfg(test)]
        let gate = crate::location::container_on_disk(&at)
            .map(|file| crate::file_table::listing_gate::opening(&file));
        let task = self.runtime.spawn({
            let (at, ticket) = (at.clone(), ticket.clone());
            async move {
                #[cfg(test)]
                if let Some(gate) = gate {
                    crate::file_table::listing_gate::pass(&gate).await;
                }
                let looked = async {
                    let lease = archives.mount(at.mount(), &ticket).await?;
                    let kind = match lease.fs().stat(&at, false).await {
                        Ok(metadata) => Some(metadata.kind),
                        Err(err) if err.kind() == ErrorKind::NotFound => None,
                        Err(err) => return Err(err.into()),
                    };
                    Ok::<_, OpenError>((lease, kind))
                };
                let _ = tx.send(looked.await);
            }
        });
        self.viewing_seq += 1;
        let seq = self.viewing_seq;
        self.viewing = Some(Viewing {
            name: escape_for_display(&archive).into_owned(),
            at,
            ticket,
            task: task.abort_handle(),
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PROGRESS_EVERY).await;
                let running = this.update(cx, |this, cx| {
                    cx.notify();
                    this.viewing.is_some() && this.viewing_seq == seq
                });
                if !running.unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await.unwrap_or(Err(OpenError::Cancelled));
            let _ = this.update_in(cx, |this, window, cx| {
                if this.viewing_seq != seq || this.viewing.take().is_none() {
                    return; // Given up.
                }
                cx.notify();
                match result {
                    Ok((_, Some(EntryKind::Directory))) => this.hint(folder_text(&name), cx),
                    Ok((lease, Some(_))) => {
                        let place = ViewPlace {
                            location: folder,
                            archive: Some((lease, this.runtime.clone())),
                        };
                        this.show_viewer(place, name, window, cx);
                    }
                    Ok((_, None)) => {
                        let (name, archive) =
                            (escape_for_display(&name), escape_for_display(&archive));
                        let message = format!(
                            "\u{201c}{name}\u{201d} is no longer in \u{201c}{archive}\u{201d}."
                        );
                        this.say(message, cx);
                    }
                    Err(err) => {
                        if let Some(message) = err.message(&archive) {
                            this.say(message, cx);
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// Alt+S: lists the archives that were not searched, or the results
    /// again.
    fn toggle_skipped(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.lists_skipped && self.skipped.is_empty() {
            let message = match (self.searched_archives, self.options.in_archives) {
                (true, _) => "No archive was skipped or searched only in part.",
                (false, false) => {
                    "Archives were not searched. Turn on Search archives (Alt+A) and search again."
                }
                (false, true) => {
                    "Archives were not searched yet. Enter in a field starts a search that \
                     includes them."
                }
            };
            self.hint(message.to_string(), cx);
            return;
        }
        self.lists_skipped = !self.lists_skipped;
        self.form_error = None;
        self.focus_stop(Stop::Results, window, cx);
    }

    fn move_cursor(&mut self, delta: i64, cx: &mut Context<Self>) {
        let (count, cursor) = if self.lists_skipped {
            (self.skipped.len(), &mut self.skipped_cursor)
        } else {
            (self.results.len(), &mut self.cursor)
        };
        if count == 0 {
            return;
        }
        let last = count as i64 - 1;
        *cursor = (*cursor as i64 + delta).clamp(0, last) as usize;
        self.scroll_to_cursor();
        // It was about the entry the cursor was on.
        self.form_error = None;
        // After a click on a row the form is still there.
        self.may_fold = true;
        cx.notify();
    }

    /// Brings the row with the cursor into sight in the next frame, if it is
    /// not.
    fn scroll_to_cursor(&self) {
        let (cursor, scroll) = if self.lists_skipped {
            (self.skipped_cursor, &self.skipped_scroll)
        } else {
            (self.cursor, &self.scroll)
        };
        scroll.scroll_to_item(cursor, ScrollStrategy::Center);
    }

    /// What PageUp/PageDown move by: one row short of what the result
    /// list showed when it was last laid out.
    fn page_rows(&self) -> i64 {
        let scroll = if self.lists_skipped {
            &self.skipped_scroll
        } else {
            &self.scroll
        };
        let height = scroll.0.borrow().base_handle.bounds().size.height;
        ((height / px(ROW_HEIGHT)) as i64 - 1).max(1)
    }

    fn current_stop(&self, window: &Window, cx: &App) -> Option<Stop> {
        if self.results_focus.is_focused(window) {
            return Some(Stop::Results);
        }
        self.inputs
            .iter()
            .position(|input| input.state().read(cx).focus_handle(cx).is_focused(window))
            .map(Stop::Field)
    }

    fn scroll_to_field(&self, ix: usize) {
        // Its place among the children of the form.
        let item = [1, 3, 4].get(ix).copied().unwrap_or(ix + 3);
        self.form_scroll.scroll_to_item(item);
    }

    /// Brings the field with the focus into sight once this frame is drawn:
    /// the form has its new height only then.
    fn follow_focus(&self, window: &Window, cx: &mut Context<Self>) {
        cx.defer_in(window, |this, window, cx| {
            if let Some(Stop::Field(ix)) = this.current_stop(window, cx) {
                this.scroll_to_field(ix);
                cx.notify();
            }
        });
    }

    fn focus_stop(&mut self, stop: Stop, window: &mut Window, cx: &mut Context<Self>) {
        match stop {
            Stop::Field(ix) => {
                self.scroll_to_field(ix);
                self.inputs[ix]
                    .state()
                    .update(cx, |state, cx| focus_at_end(state, window, cx));
            }
            Stop::Results => {
                window.focus(&self.results_focus);
                self.may_fold = true;
            }
        }
        cx.notify();
    }

    /// Tab / Shift+Tab: fields, then the result list, round and round.
    fn cycle_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let stops = self.inputs.len() + 1; // + the list
        let current = match self.current_stop(window, cx) {
            Some(Stop::Field(ix)) => ix,
            Some(Stop::Results) | None => self.inputs.len(),
        };
        let next = if forward {
            (current + 1) % stops
        } else {
            (current + stops - 1) % stops
        };
        let stop = if next == self.inputs.len() {
            Stop::Results
        } else {
            Stop::Field(next)
        };
        self.focus_stop(stop, window, cx);
    }

    fn toggle(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut SearchOptions)) {
        let before = self.options;
        f(&mut self.options);
        if self.folded {
            let (now, content) = (self.options, 2);
            let of_text = now.text_regex != before.text_regex
                || now.whole_words != before.whole_words
                || now.not_containing != before.not_containing
                || now.encodings != before.encodings
                || now.skip_binary != before.skip_binary;
            self.pending_field = Some(if of_text { content } else { 0 });
        }
        cx.notify();
    }

    /// Decides whether the form is folded in the frame now drawn.
    fn fold_or_unfold(&mut self, window: &Window, cx: &mut Context<Self>) {
        let size = window.viewport_size();
        if self.folded {
            // There may be fewer lines in a wider form: it is measured anew.
            if size.width < self.whole_at + px(1.) {
                self.unfolding = None;
            } else if self.window_size != size {
                self.unfolding = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(WINDOW_IS_STILL).await;
                    let _ = this.update(cx, |this, cx| {
                        this.whole_from = Pixels::ZERO;
                        cx.notify();
                    });
                }));
            }
        } else {
            self.unfolding = None;
            self.whole_at = self.window_size.width;
            // How much of the form the last frame had no room for.
            let missing = self.form_scroll.max_offset().height;
            self.whole_from = if missing < px(1.) {
                Pixels::ZERO
            } else {
                self.window_size.height + missing
            };
        }
        let is_resized = std::mem::replace(&mut self.window_size, size) != size;
        if let Some(Stop::Field(_)) = self.current_stop(window, cx) {
            self.may_fold = false;
            if is_resized {
                self.follow_focus(window, cx);
            }
        }
        let has_rows = if self.lists_skipped {
            !self.skipped.is_empty()
        } else {
            !self.results.is_empty()
        };
        let folds = self.may_fold && has_rows;
        let was_folded = self.folded;
        self.folded = folds && size.height < self.whole_from;
        #[cfg(test)]
        if !self.folded {
            self.unfolded_frames += 1;
        }
        if was_folded && !self.folded && self.cursor_in_sight().0 {
            // The list gets lower in this frame, from below. (Out of sight
            // the user scrolled the row away.)
            self.scroll_to_cursor();
        }
        if folds && !self.folded {
            // Whether it had the room is known once it is drawn. Not to be
            // left to the next event: that may be the first click of a double
            // click, and the rows would move before the second.
            cx.defer_in(window, |this, _, cx| {
                if !this.folded && this.form_scroll.max_offset().height >= px(1.) {
                    cx.notify();
                }
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn is_folded(&self) -> bool {
        self.folded
    }

    /// Whether the last frame showed the whole row of the cursor, and that
    /// row's number.
    pub(crate) fn cursor_in_sight(&self) -> (bool, usize) {
        let (cursor, scroll) = if self.lists_skipped {
            (self.skipped_cursor, &self.skipped_scroll)
        } else {
            (self.cursor, &self.scroll)
        };
        let list = scroll.0.borrow().base_handle.clone();
        let top = px(ROW_HEIGHT) * cursor as f32 + list.offset().y;
        let bottom = top + px(ROW_HEIGHT);
        let is_seen = top > px(-1.) && bottom < list.bounds().size.height + px(1.);
        (is_seen, cursor)
    }

    #[cfg(test)]
    pub(crate) fn scroll_to_top(&self) {
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    pub(crate) fn status_text(&self) -> String {
        if self.feeding.is_some() {
            return "Making the list for the panel\u{2026} (Esc cancels)".to_string();
        }
        if let Some(viewing) = &self.viewing {
            let name = &viewing.name;
            return match viewing.ticket.percent() {
                Some(percent) => {
                    format!("Opening \u{201c}{name}\u{201d}\u{2026} {percent}% (Esc cancels)")
                }
                None => format!("Opening \u{201c}{name}\u{201d}\u{2026} (Esc cancels)"),
            };
        }
        let p = &self.progress;
        let found = self.found_text();
        let mut scanned = format!(
            "{} folders, {} entries",
            group_digits(p.dirs),
            group_digits(p.entries)
        );
        match p.archives {
            0 => {}
            1 => scanned.push_str(", 1 archive"),
            n => scanned.push_str(&format!(", {} archives", group_digits(n))),
        }
        let read = if p.bytes > 0 {
            let mut bytes = String::new();
            crate::file_table::write_byte_count(&mut bytes, p.bytes);
            format!(", {bytes} read")
        } else {
            String::new()
        };
        let errors = self.errors_text();
        match self.phase {
            Phase::Idle => "Enter starts the search.".to_string(),
            Phase::Running => {
                let mut current = match p.archives_waiting {
                    0 => String::new(),
                    1 => " \u{b7} 1 archive to go".to_string(),
                    n => format!(" \u{b7} {} archives to go", group_digits(n)),
                };
                if let Some(at) = p.archive.as_ref().or(p.current.as_ref()) {
                    let at = at.to_string_lossy();
                    current.push_str(&format!(" \u{b7} {}", escape_for_display(&at)));
                }
                format!("Searching\u{2026} {found} \u{b7} {scanned}{read}{errors}{current}")
            }
            Phase::Done { elapsed, cancelled } => {
                let verb = if cancelled { "Stopped" } else { "Done" };
                format!(
                    "{verb}: {found} in {:.1} s \u{b7} {scanned}{read}{errors}",
                    elapsed.as_secs_f64()
                )
            }
        }
    }

    fn found_text(&self) -> String {
        let mut found = match self.results.len() {
            n if self.progress.more => format!("the first {} found", group_digits(n as u64)),
            1 => "1 found".to_string(),
            n => format!("{} found", group_digits(n as u64)),
        };
        if self.in_archives > 0 {
            let inside = group_digits(self.in_archives as u64);
            found.push_str(&format!(" ({inside} in archives)"));
        }
        found
    }

    fn errors_text(&self) -> String {
        match self.progress.errors {
            0 => String::new(),
            1 => " \u{b7} 1 error".to_string(),
            n => format!(" \u{b7} {n} errors"),
        }
    }

    /// [`Self::status_text`], and shorter forms of it for where there is no
    /// room.
    fn status_forms(&self) -> Vec<String> {
        let mut forms = vec![self.status_text()];
        if let Phase::Done { elapsed, cancelled } = self.phase {
            let verb = if cancelled { "Stopped" } else { "Done" };
            let (found, errors) = (self.found_text(), self.errors_text());
            let seconds = elapsed.as_secs_f64();
            forms.push(format!("{verb}: {found} in {seconds:.1} s{errors}"));
            forms.push(format!("{verb}: {found}{errors}"));
        }
        forms
    }

    /// The word on archives that were not searched; `None` if there are none.
    pub(crate) fn skipped_line(&self) -> Option<String> {
        let listed = self.skipped.len() as u64;
        let all = self.progress.archives_skipped.max(listed);
        // Of those that are only counted, nobody knows.
        let none_partly = !self.any_partly && all == listed;
        Some(match (self.lists_skipped, all) {
            (_, 0) => return None,
            (false, 1) if none_partly => "1 archive not searched (Alt+S shows it)".to_string(),
            (false, n) if none_partly => {
                format!(
                    "{} archives not searched (Alt+S lists them)",
                    group_digits(n)
                )
            }
            (true, _) if none_partly => "Archives not searched (Alt+S: results)".to_string(),
            (false, 1) => "1 archive not fully searched (Alt+S shows it)".to_string(),
            (false, n) => format!(
                "{} archives not fully searched (Alt+S lists them)",
                group_digits(n)
            ),
            (true, n) if n > listed => format!(
                "The first {} of {} archives not fully searched (Alt+S: results)",
                group_digits(listed),
                group_digits(n)
            ),
            (true, _) => "Archives not fully searched (Alt+S: results)".to_string(),
        })
    }

    /// Why the archive under the cursor of their list was not searched.
    pub(crate) fn cursor_reason(&self) -> Option<String> {
        let archive = self.skipped.get(self.skipped_cursor)?;
        self.lists_skipped.then(|| skipped_text(archive))
    }

    /// A row of the list, still without its cells.
    fn blank_row(
        &self,
        ix: usize,
        is_cursor: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let tokens = TokenPalette::current(cx);
        let list_focused = self.results_focus_is_focused;
        div()
            .id(("search-result", ix))
            // As wide as the list, so that the columns line up.
            .w_full()
            .h(px(ROW_HEIGHT))
            .px(px(ROW_PADDING))
            .flex()
            .items_center()
            .gap(px(COLUMN_GAP))
            .text_size(ROW_TEXT_SIZE)
            .when(is_cursor && list_focused, |row| {
                row.bg(tokens.color.cursor_bg)
                    .text_color(tokens.color.cursor_fg)
            })
            .when(is_cursor && !list_focused, |row| {
                row.bg(tokens.color.selection_bg)
                    .text_color(tokens.color.selection_fg)
            })
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if this.lists_skipped {
                    this.skipped_cursor = ix;
                } else {
                    this.cursor = ix;
                }
                window.focus(&this.results_focus);
                if event.click_count() >= 2 {
                    this.open_cursor_result(window, cx);
                }
                cx.notify();
            }))
    }

    /// `list_width`: of the list the row is in.
    fn render_skipped_row(
        &self,
        ix: usize,
        list_width: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let archive = &self.skipped[ix];
        let name = relative_name(&self.results_root, &archive.path);
        let name = escape_for_display(&name).into_owned();
        let room = (list_width - px(2. * ROW_PADDING + COLUMN_GAP)) / 2.;
        self.blank_row(ix, ix == self.skipped_cursor, cx)
            .child(path_cell(name, 0, room, window))
            .child(cut_with_ellipsis(div().flex_1().min_w_0()).child(skipped_text(archive)))
            .into_any_element()
    }

    /// `list_width`: of the list the row is in.
    fn render_row(
        &self,
        ix: usize,
        list_width: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let hit = &self.results[ix];
        let in_archive = hit.in_archive().is_some();
        // As the panels show names, on disk and in archives.
        let mut name = relative_name(&self.results_root, &hit.shown());
        if let Cow::Owned(shown) = escape_for_display(&name) {
            name = shown;
        }
        if hit.metadata.kind == EntryKind::Directory {
            name.push('/');
        }
        // How much of it is the archive: as much as the archive's own path.
        let archive = match &hit.place {
            Place::Archive { file, .. } => {
                let file = relative_name(&self.results_root, file);
                let len = escape_for_display(&file).len();
                if name[..].as_bytes().get(len) == Some(&b'/') {
                    len + 1
                } else {
                    0
                }
            }
            Place::Disk(_) => 0,
        };
        let mut size = String::new();
        write_size(&mut size, hit.metadata.kind, hit.metadata.size);
        let mut date = String::new();
        write_date(&mut date, hit.metadata.modified.map_or(0, |t| t.secs));
        let mut room =
            list_width - px(2. * ROW_PADDING + SIZE_COLUMN + DATE_COLUMN + 2. * COLUMN_GAP);
        if self.in_archives > 0 {
            room -= px(ARCHIVE_COLUMN + COLUMN_GAP);
        }
        self.blank_row(ix, ix == self.cursor, cx)
            .child(path_cell(name, archive, room, window))
            // In words, not in colour. A column of its own once there is one.
            .when(self.in_archives > 0, |row| {
                row.child(
                    div()
                        .w(px(ARCHIVE_COLUMN))
                        .flex_none()
                        .whitespace_nowrap()
                        .when(in_archive, |cell| {
                            cell.debug_selector(|| "search-in-archive".into())
                                .child("in archive")
                        }),
                )
            })
            .child(
                div()
                    .w(px(SIZE_COLUMN))
                    .flex_none()
                    .whitespace_nowrap()
                    .text_right()
                    .child(size),
            )
            .child(
                div()
                    .debug_selector(move || format!("search-date-{ix}"))
                    .w(px(DATE_COLUMN))
                    .flex_none()
                    .whitespace_nowrap()
                    .child(date),
            )
            .into_any_element()
    }
}

/// A row's cell of `room` px for `path`, whose name stays in sight, and that
/// of the archive in its first `archive` bytes. To be made where the row's
/// font is set.
fn path_cell(path: String, archive: usize, room: Pixels, window: &Window) -> gpui::Div {
    let path = SharedString::from(path);
    let font = window.text_style().font();
    let cut = cut::fit_path(&path, archive, room, &font, ROW_TEXT_SIZE, window);
    let path = cut.unwrap_or(path);
    let shown = path.clone();
    // Not `cut_with_ellipsis`: it adds up the characters without their
    // kerning, and would cut a text that just fits a second time.
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .debug_selector(move || format!("search-path-{shown}"))
        .child(path)
}

/// `list`, a box with a border, as high as its last whole row in the room
/// there is for it.
fn whole_rows(list: gpui::Stateful<gpui::Div>) -> impl IntoElement {
    gpui::canvas(
        move |bounds, window, cx| {
            // (Heights are not always quite whole numbers.)
            let rows = ((bounds.size.height - px(1.5)) / px(ROW_HEIGHT)).floor();
            let size = gpui::size(bounds.size.width, px(rows * ROW_HEIGHT + 2.));
            let mut list = list.w(size.width).h(size.height).into_any_element();
            list.prepaint_as_root(bounds.origin, size.into(), window, cx);
            list
        },
        |_, mut list, window, cx| list.paint(window, cx),
    )
    .w_full()
    .flex_1()
    .min_h(px(ROW_HEIGHT * MIN_RESULT_ROWS + 2.))
}

/// The parts of `area` with lines of `children` at its top and its bottom
/// that are only partly in it.
fn half_seen(
    area: Bounds<Pixels>,
    children: impl Iterator<Item = Bounds<Pixels>>,
) -> impl Iterator<Item = Bounds<Pixels>> {
    let (mut top, mut bottom) = (area.top(), area.bottom());
    // (Whole pixels are not always quite that.)
    let some = px(0.5);
    for child in children.filter(|child| child.size.height <= area.size.height) {
        if child.top() < area.top() - some {
            top = top.max(child.bottom());
        } else if child.bottom() > area.bottom() + some {
            bottom = bottom.min(child.top());
        }
    }
    let part = |from, to| Bounds::from_corners(area.origin + point(px(0.), from), to);
    let above = part(Pixels::ZERO, point(area.right(), top));
    let below = part(bottom - area.top(), area.bottom_right());
    [above, below]
        .into_iter()
        .filter(|part| part.size.height > Pixels::ZERO)
}

/// One line: the first of `forms` there is room for, or the last with an
/// ellipsis.
fn first_that_fits(forms: Vec<String>) -> gpui::Div {
    let line = gpui::canvas(
        move |bounds, window, cx| {
            let style = window.text_style();
            let size = style.font_size.to_pixels(window.rem_size());
            let (font, room) = (style.font(), bounds.size.width);
            let mut forms = forms.into_iter().map(SharedString::from).peekable();
            let text = loop {
                let text = forms.next().unwrap_or_default();
                if forms.peek().is_none() || cut::width(&text, &font, size, window) <= room {
                    break text;
                }
            };
            let shown = text.clone();
            let mut line = cut_with_ellipsis(div().w(room))
                .debug_selector(move || format!("search-status-{shown}"))
                .child(text)
                .into_any_element();
            line.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
            line
        },
        |_, mut line, window, cx| line.paint(window, cx),
    );
    div()
        .relative()
        // As high as a line.
        .child("\u{a0}")
        .child(line.absolute().top_0().left_0().size_full())
}

/// Beside `area`, how much of it is in sight and where: the bar and the part
/// of it to mark. `None` if all of it is.
fn scroll_mark(
    area: Bounds<Pixels>,
    offset: Pixels,
    max_offset: Pixels,
) -> Option<(Bounds<Pixels>, Bounds<Pixels>)> {
    if max_offset < px(1.) || area.size.height < px(1.) {
        return None;
    }
    let height = area.size.height;
    let all = height + max_offset;
    // In the dialog's padding, next to the form.
    let left = area.right() + px(2.);
    let bar = Bounds::new(gpui::point(left, area.top()), gpui::size(px(4.), height));
    let top = area.top() + height * (-offset / all);
    let marked = gpui::size(px(4.), height * (height / all));
    Some((bar, Bounds::new(gpui::point(left, top), marked)))
}

/// F3 on a folder.
fn folder_text(name: &str) -> String {
    let name = escape_for_display(name);
    format!("F3 views files, and \u{201c}{name}\u{201d} is a folder. Enter goes to it.")
}

/// `1234567` -> `1,234,567`.
fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl Drop for SearchDialogState {
    fn drop(&mut self) {
        self.free_lists();
    }
}

impl Focusable for SearchDialogState {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.results_focus.clone()
    }
}

/// A clickable `label: value (key)` switch.
fn switch(
    id: &'static str,
    label: &str,
    value: &str,
    key: &str,
    on: bool,
    tokens: &TokenPalette,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_1()
        .rounded_sm()
        .cursor_pointer()
        .hover(|style| {
            style
                .bg(tokens.color.tab_active_bg)
                .text_color(tokens.color.panel_fg_active)
        })
        .when(on, |this| this.text_color(tokens.color.accent))
        .child(SharedString::from(format!("{label}: {value} ({key})")))
}

/// The fields, as a message below them names them.
const FIELDS: [&str; 8] = [
    "Search for",
    "Search in",
    "Containing",
    "Size from",
    "Size to",
    "Modified after",
    "Modified before",
    "Subfolder levels",
];

/// A message with what was typed in it. It can have several lines, indented
/// ones too: a regular expression's has a mark below the mistake.
fn written_out(message: &str) -> String {
    let line = |line: &str| {
        let text = line.trim_start_matches(' ');
        let indent = &line[..line.len() - text.len()];
        format!("{indent}{}", escape_for_display(text))
    };
    message.split('\n').map(line).collect::<Vec<_>>().join("\n")
}

fn field_row(label: &'static str, input: &NameField) -> impl IntoElement + use<> {
    div()
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(104.))
                .flex_none()
                .whitespace_nowrap()
                .child(label),
        )
        .child(
            div()
                .debug_selector(|| label.into())
                .flex_1()
                .child(input.plain_element()),
        )
}

fn small_field(label: &'static str, input: &NameField, width: f32) -> impl IntoElement + use<> {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap_1()
        .child(div().flex_none().whitespace_nowrap().child(label))
        .child(
            div()
                .debug_selector(|| label.into())
                .w(px(width))
                .child(input.plain_element()),
        )
}

impl Render for SearchDialogState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.pending_focus_results)
            && matches!(self.current_stop(window, cx), Some(Stop::Field(_)))
            && !self.has_typed(cx)
        {
            window.focus(&self.results_focus);
            self.may_fold = true;
        }
        if let Some(ix) = self.pending_field.take() {
            self.focus_stop(Stop::Field(ix), window, cx);
        }
        self.fold_or_unfold(window, cx);
        let folded = self.folded;
        self.results_focus_is_focused = self.results_focus.is_focused(window);
        // Below the form, whole: the small fields have no room for it. And so
        // it says which field.
        let mut fields = self.inputs.iter().zip(FIELDS);
        let refusal =
            fields.find_map(|(input, field)| input.refusal_of(&format!("\u{201c}{field}\u{201d}")));
        // Such a line takes room from the form, which may have to scroll once
        // it has its new height. One that unfolds has none before it is drawn.
        let below = (refusal.is_some(), self.form_error.is_some(), folded);
        if std::mem::replace(&mut self.drawn_below, below) != below {
            self.follow_focus(window, cx);
        }
        let tokens = TokenPalette::current(cx);
        let o = self.options;
        let muted = tokens.color.statusbar_fg;
        let yes_no = |b: bool| if b { "yes" } else { "no" };

        let name_switches =
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .text_size(px(11.))
                .text_color(muted)
                .child(
                    switch(
                        "search-name-regex",
                        "Name",
                        if o.name_regex { "regex" } else { "mask" },
                        "Alt+E",
                        o.name_regex,
                        tokens,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle(cx, |o| o.name_regex = !o.name_regex)
                    })),
                )
                .child(
                    switch(
                        "search-case",
                        "Case",
                        if o.case_sensitive {
                            "matched"
                        } else {
                            "ignored"
                        },
                        "Alt+V",
                        o.case_sensitive,
                        tokens,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle(cx, |o| o.case_sensitive = !o.case_sensitive)
                    })),
                )
                .child(
                    switch(
                        "search-kind",
                        "Find",
                        o.kind.label(),
                        "Alt+K",
                        o.kind != KindFilter::Any,
                        tokens,
                    )
                    .on_click(
                        cx.listener(|this, _, _, cx| this.toggle(cx, |o| o.kind = o.kind.next())),
                    ),
                )
                .child(
                    switch(
                        "search-hidden",
                        "Hidden",
                        if o.include_hidden {
                            "included"
                        } else {
                            "skipped"
                        },
                        "Alt+H",
                        !o.include_hidden,
                        tokens,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle(cx, |o| o.include_hidden = !o.include_hidden)
                    })),
                )
                .child(
                    switch(
                        "search-symlinks",
                        "Follow symlinks",
                        yes_no(o.follow_symlinks),
                        "Alt+Y",
                        o.follow_symlinks,
                        tokens,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle(cx, |o| o.follow_symlinks = !o.follow_symlinks)
                    })),
                )
                .child(
                    switch(
                        "search-onefs",
                        "One filesystem",
                        yes_no(o.one_filesystem),
                        "Alt+M",
                        o.one_filesystem,
                        tokens,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle(cx, |o| o.one_filesystem = !o.one_filesystem)
                    })),
                )
                .child(
                    switch(
                        "search-archives",
                        "Search archives",
                        yes_no(o.in_archives),
                        "Alt+A",
                        o.in_archives,
                        tokens,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle(cx, |o| o.in_archives = !o.in_archives)
                    })),
                );
        // (Not above the list of what was left out: the room is needed.)
        let cost = (o.in_archives && !self.lists_skipped && !folded)
            .then(|| cost_text(!self.inputs[2].value(cx).is_empty()));

        let text_switches =
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .text_size(px(11.))
                .text_color(muted)
                .child(
                    switch(
                        "search-text-regex",
                        "Text",
                        if o.text_regex { "regex" } else { "literal" },
                        "Alt+X",
                        o.text_regex,
                        tokens,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle(cx, |o| o.text_regex = !o.text_regex)
                    })),
                )
                .child(
                    switch(
                        "search-words",
                        "Whole words",
                        yes_no(o.whole_words),
                        "Alt+W",
                        o.whole_words,
                        tokens,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle(cx, |o| o.whole_words = !o.whole_words)
                    })),
                )
                .child(
                    switch(
                        "search-not",
                        "Not containing",
                        yes_no(o.not_containing),
                        "Alt+O",
                        o.not_containing,
                        tokens,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle(cx, |o| o.not_containing = !o.not_containing)
                    })),
                )
                .child(
                    switch(
                        "search-encoding",
                        "Encoding",
                        o.encodings.label(),
                        "Ctrl+E",
                        o.encodings != ContentEncodings::Utf8,
                        tokens,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle(cx, |o| o.encodings = o.encodings.next())
                    })),
                )
                .child(
                    switch(
                        "search-binary",
                        "Binary files",
                        if o.skip_binary { "skipped" } else { "searched" },
                        "Alt+B",
                        o.skip_binary,
                        tokens,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle(cx, |o| o.skip_binary = !o.skip_binary)
                    })),
                );

        let levels = div()
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .child(small_field("Subfolder levels", &self.inputs[7], 44.))
            .child(
                div()
                    .flex_none()
                    .whitespace_nowrap()
                    .text_size(px(11.))
                    .text_color(muted)
                    .child("(empty: all, 0: none)"),
            );

        let is_low = window.viewport_size().height < px(LOW_WINDOW);
        let lists_skipped = self.lists_skipped;
        let (count, scroll) = if lists_skipped {
            (self.skipped.len(), &self.skipped_scroll)
        } else {
            (self.results.len(), &self.scroll)
        };
        let results = div()
            .id("search-results")
            .key_context("SearchResults")
            .track_focus(&self.results_focus)
            .debug_selector(|| "search-results".into())
            .border_1()
            .border_color(if self.results_focus_is_focused {
                tokens.color.border_focus
            } else {
                tokens.color.border_default
            })
            .rounded_sm()
            .child(if count == 0 {
                div()
                    .p_2()
                    .text_size(px(12.))
                    .text_color(muted)
                    .child(match self.phase {
                        Phase::Done { .. } => "No files found.",
                        _ => "",
                    })
                    .into_any_element()
            } else {
                uniform_list(
                    if lists_skipped {
                        "search-skipped-list"
                    } else {
                        "search-results-list"
                    },
                    count,
                    cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                        let scroll = if lists_skipped {
                            &this.skipped_scroll
                        } else {
                            &this.scroll
                        };
                        let width = scroll.0.borrow().base_handle.bounds().size.width;
                        let row = |ix| {
                            if lists_skipped {
                                this.render_skipped_row(ix, width, window, cx)
                            } else {
                                this.render_row(ix, width, window, cx)
                            }
                        };
                        range.map(row).collect::<Vec<_>>()
                    }),
                )
                .size_full()
                .track_scroll(scroll.clone())
                .into_any_element()
            })
            .on_action(cx.listener(|this, _: &SearchResultsUp, _, cx| this.move_cursor(-1, cx)))
            .on_action(cx.listener(|this, _: &SearchResultsDown, _, cx| this.move_cursor(1, cx)))
            .on_action(cx.listener(|this, _: &SearchResultsPageUp, _, cx| {
                this.move_cursor(-this.page_rows(), cx)
            }))
            .on_action(cx.listener(|this, _: &SearchResultsPageDown, _, cx| {
                this.move_cursor(this.page_rows(), cx)
            }))
            .on_action(
                cx.listener(|this, _: &SearchResultsHome, _, cx| {
                    this.move_cursor(i64::MIN / 2, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &SearchResultsEnd, _, cx| this.move_cursor(i64::MAX / 2, cx)),
            )
            .on_action(cx.listener(|this, _: &SearchResultsOpen, window, cx| {
                this.open_cursor_result(window, cx)
            }))
            .on_action(cx.listener(|this, _: &SearchResultsView, window, cx| {
                this.view_cursor_result(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &SearchResultsEscape, window, cx| this.escape(window, cx)),
            )
            .on_action(cx.listener(|this, _: &SearchFocusNext, window, cx| {
                this.cycle_focus(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SearchFocusPrev, window, cx| {
                this.cycle_focus(false, window, cx)
            }));

        let status_color = match self.phase {
            Phase::Running => tokens.color.accent,
            _ => muted,
        };

        div()
            .id("search-dialog")
            .key_context("SearchDialog")
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .map(|dialog| {
                if is_low {
                    dialog.gap_1().p_2()
                } else {
                    dialog.gap_2().p_3()
                }
            })
            .when(folded, |this| {
                this.child(
                    div()
                        .id("search-folded")
                        .debug_selector(|| "search-folded".into())
                        .flex_none()
                        .flex()
                        .gap_3()
                        .text_size(px(12.))
                        .cursor_pointer()
                        .child(
                            cut_with_ellipsis(div().flex_1().min_w_0())
                                .font_weight(FontWeight::BOLD)
                                .child(SharedString::from(self.results_label.clone())),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_color(tokens.color.accent)
                                .child("Tab: change the search"),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.focus_stop(Stop::Field(0), window, cx)
                        })),
                )
            })
            .child(
                // The list gives way first, down to a few rows; then this
                // scrolls. What is below stays in sight. Every field is in a
                // child of its own, for `focus_stop` to scroll to.
                div()
                    .id("search-form")
                    .debug_selector(|| "search-form".into())
                    .min_h(px(0.))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .content_start()
                    .gap_x_3()
                    .map(|form| {
                        if is_low {
                            form.gap_y_1()
                        } else {
                            form.gap_y_2()
                        }
                    })
                    .overflow_y_scroll()
                    .track_scroll(&self.form_scroll)
                    .when(folded, |form| form.hidden())
                    .child(
                        div()
                            .w_full()
                            .font_weight(FontWeight::BOLD)
                            .child("Find files"),
                    )
                    .child(field_row("Search for:", &self.inputs[0]))
                    .child(name_switches.w_full())
                    .child(field_row("Search in:", &self.inputs[1]))
                    .child(field_row("Containing:", &self.inputs[2]))
                    .child(text_switches.w_full())
                    .child(small_field("Size from", &self.inputs[3], 80.))
                    .child(small_field("to", &self.inputs[4], 80.))
                    .child(small_field("Modified after", &self.inputs[5], 150.))
                    .child(small_field("before", &self.inputs[6], 150.))
                    .child(levels),
            )
            // Where only a part of the form is in sight, which one; and no
            // field in part.
            .child({
                let form = self.form_scroll.clone();
                let (track, thumb) = (tokens.color.scrollbar_track, muted);
                let background = tokens.color.panel_bg_active;
                gpui::canvas(
                    |_, _, _| {},
                    move |_, _, window, _| {
                        let children = (0..form.children_count())
                            .filter_map(|ix| form.bounds_for_item(ix))
                            .map(|child| child + form.offset());
                        for part in half_seen(form.bounds(), children) {
                            window.paint_quad(gpui::fill(part, background));
                        }
                        let mark =
                            scroll_mark(form.bounds(), form.offset().y, form.max_offset().height);
                        if let Some((bar, marked)) = mark {
                            window.paint_quad(gpui::fill(bar, track));
                            window.paint_quad(gpui::fill(marked, thumb));
                        }
                    },
                )
                .absolute()
                .size_0()
            })
            .when_some(cost, |this, (text, warns)| {
                let color = if warns {
                    tokens.color.warning_fg
                } else {
                    muted
                };
                this.child(
                    div()
                        .debug_selector(|| "search-archive-cost".into())
                        .flex_none()
                        .text_size(px(11.))
                        .text_color(color)
                        .child(text),
                )
            })
            .when_some(refusal, |this, why| {
                this.child(
                    div()
                        .debug_selector(|| "search-refusal".into())
                        .flex_none()
                        .text_size(px(12.))
                        .text_color(tokens.color.error)
                        .child(why),
                )
            })
            .when_some(self.form_error.clone(), |this, error| {
                this.child(
                    div()
                        .text_size(px(12.))
                        .text_color(if self.is_hint {
                            muted
                        } else {
                            tokens.color.error
                        })
                        .child(SharedString::from(error)),
                )
            })
            .child(
                div()
                    .flex_none()
                    .flex()
                    .gap_3()
                    .text_size(px(11.))
                    .child(
                        first_that_fits(self.status_forms())
                            .flex_1()
                            .min_w_0()
                            .text_color(status_color),
                    )
                    .when_some(self.skipped_line(), |this, line| {
                        this.child(
                            div()
                                .id("search-skipped-line")
                                .debug_selector(|| "search-skipped-line".into())
                                .flex_none()
                                .cursor_pointer()
                                .text_color(tokens.color.warning_fg)
                                .child(SharedString::from(line))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_skipped(window, cx)
                                })),
                        )
                    }),
            )
            .when_some(self.first_error.clone(), |this, error| {
                this.child(
                    cut_with_ellipsis(div().flex_none())
                        .text_size(px(11.))
                        .text_color(tokens.color.warning_fg)
                        .child(SharedString::from(error)),
                )
            })
            .child(whole_rows(results))
            .child(
                div()
                    .debug_selector(|| "search-dialog-hints".into())
                    .flex_none()
                    .text_size(px(11.))
                    .text_color(muted)
                    .child(match self.cursor_reason() {
                        // Whole, where the row may cut it.
                        Some(reason) => reason.into(),
                        None => SharedString::from(
                            "Enter: search, or go to a result \u{b7} F3: view it \u{b7} \
                             Esc: stop / close \u{b7} Tab: next field \u{b7} Alt+L: feed to panel",
                        ),
                    }),
            )
            .on_action(cx.listener(|this, _: &Escape, window, cx| this.escape(window, cx)))
            .on_action(
                cx.listener(|this, _: &IndentInline, window, cx| {
                    this.cycle_focus(true, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &OutdentInline, window, cx| {
                this.cycle_focus(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SearchToggleNameRegex, _, cx| {
                this.toggle(cx, |o| o.name_regex = !o.name_regex)
            }))
            .on_action(cx.listener(|this, _: &SearchToggleTextRegex, _, cx| {
                this.toggle(cx, |o| o.text_regex = !o.text_regex)
            }))
            .on_action(cx.listener(|this, _: &SearchToggleCase, _, cx| {
                this.toggle(cx, |o| o.case_sensitive = !o.case_sensitive)
            }))
            .on_action(cx.listener(|this, _: &SearchToggleWholeWords, _, cx| {
                this.toggle(cx, |o| o.whole_words = !o.whole_words)
            }))
            .on_action(cx.listener(|this, _: &SearchToggleNotContaining, _, cx| {
                this.toggle(cx, |o| o.not_containing = !o.not_containing)
            }))
            .on_action(cx.listener(|this, _: &SearchCycleEncoding, _, cx| {
                this.toggle(cx, |o| o.encodings = o.encodings.next())
            }))
            .on_action(cx.listener(|this, _: &SearchToggleSkipBinary, _, cx| {
                this.toggle(cx, |o| o.skip_binary = !o.skip_binary)
            }))
            .on_action(cx.listener(|this, _: &SearchCycleKind, _, cx| {
                this.toggle(cx, |o| o.kind = o.kind.next())
            }))
            .on_action(cx.listener(|this, _: &SearchToggleHidden, _, cx| {
                this.toggle(cx, |o| o.include_hidden = !o.include_hidden)
            }))
            .on_action(cx.listener(|this, _: &SearchToggleSymlinks, _, cx| {
                this.toggle(cx, |o| o.follow_symlinks = !o.follow_symlinks)
            }))
            .on_action(cx.listener(|this, _: &SearchToggleOneFilesystem, _, cx| {
                this.toggle(cx, |o| o.one_filesystem = !o.one_filesystem)
            }))
            .on_action(cx.listener(|this, _: &SearchToggleArchives, _, cx| {
                this.toggle(cx, |o| o.in_archives = !o.in_archives)
            }))
            .on_action(cx.listener(|this, _: &SearchToggleSkipped, window, cx| {
                this.toggle_skipped(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &SearchFeedToPanel, window, cx| {
                    this.feed_to_panel(window, cx)
                }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(name: &str, roots: &str) -> SearchFields {
        SearchFields {
            name: name.into(),
            roots: roots.into(),
            ..SearchFields::default()
        }
    }

    #[test]
    fn a_line_partly_in_sight_is_covered() {
        let at = |top: f32, height: f32| {
            Bounds::new(point(px(10.), px(top)), gpui::size(px(50.), px(height)))
        };
        let area = Bounds::new(point(px(10.), px(100.)), gpui::size(px(200.), px(100.)));
        let covered = |children: &[Bounds<Pixels>]| -> Vec<(f32, f32)> {
            half_seen(area, children.iter().copied())
                .map(|part| {
                    assert_eq!((part.left(), part.right()), (area.left(), area.right()));
                    (part.top().into(), part.bottom().into())
                })
                .collect()
        };
        assert_eq!(covered(&[at(100., 40.), at(160., 40.)]), []);
        // Out of sight altogether, or about to be.
        assert_eq!(covered(&[at(40., 50.), at(200., 40.), at(160.2, 40.)]), []);
        assert_eq!(covered(&[at(100., 40.), at(180., 30.)]), [(180., 200.)]);
        assert_eq!(
            covered(&[at(80., 30.), at(115., 40.), at(170., 32.), at(175., 30.)]),
            [(100., 110.), (170., 200.)]
        );
        // Nothing else would be left.
        assert_eq!(covered(&[at(90., 120.)]), []);
    }

    #[test]
    fn build_spec_maps_fields_and_switches() {
        let f = SearchFields {
            content: "todo".into(),
            size_min: "1k".into(),
            size_max: "2M".into(),
            after: "7d".into(),
            before: "2026-12-31".into(),
            depth: "3".into(),
            ..fields(" *.rs ", "src; ~/notes")
        };
        let o = SearchOptions {
            case_sensitive: true,
            whole_words: true,
            kind: KindFilter::FilesOnly,
            ..SearchOptions::default()
        };
        let spec = build_spec(&f, &o, Path::new("/p"), Some(Path::new("/h")), 1_000_000).unwrap();
        assert_eq!(
            spec.roots,
            [PathBuf::from("/p/src"), PathBuf::from("/h/notes")]
        );
        assert_eq!(spec.name, "*.rs");
        assert!(spec.name_case_sensitive);
        let content = spec.content.as_ref().unwrap();
        assert_eq!(content.text, "todo");
        assert!(content.case_sensitive && content.whole_words && !content.regex);
        assert_eq!(spec.size_min, Some(1024));
        assert_eq!(spec.size_max, Some(2 << 20));
        assert_eq!(spec.modified_after, Some(1_000_000 - 7 * 86_400));
        assert!(spec.modified_before.is_some());
        assert_eq!(spec.max_depth, Some(3));
        assert_eq!(spec.kind, KindFilter::FilesOnly);
        assert!(spec.include_hidden);
    }

    #[test]
    fn build_spec_defaults_and_errors() {
        let o = SearchOptions::default();
        let spec = build_spec(&fields("", "/x"), &o, Path::new("/p"), None, 0).unwrap();
        assert_eq!(spec.name, "*");
        assert!(spec.content.is_none());
        assert_eq!(spec.max_depth, None);

        assert!(build_spec(&fields("*", " ; "), &o, Path::new("/p"), None, 0).is_err());
        let bad_size = SearchFields {
            size_min: "huge".into(),
            ..fields("*", "/x")
        };
        assert!(build_spec(&bad_size, &o, Path::new("/p"), None, 0).is_err());
        let bad_depth = SearchFields {
            depth: "-1".into(),
            ..fields("*", "/x")
        };
        assert!(build_spec(&bad_depth, &o, Path::new("/p"), None, 0).is_err());
    }

    #[test]
    fn labels_describe_the_search() {
        let o = SearchOptions::default();
        let spec = build_spec(&fields("*.rs", "/x"), &o, Path::new("/"), None, 0).unwrap();
        assert_eq!(listing_label(&spec), "*.rs");
        assert_eq!(fed_label("*.rs", false, 1234, 0), "*.rs");
        assert_eq!(fed_label("*.rs", true, 1234, 0), "first 1,234 of *.rs");
        let without = "without 12 in archives: *.rs";
        assert_eq!(fed_label("*.rs", false, 1234, 12), without);
        let both = "first 1,234, without 12 in archives: *.rs";
        assert_eq!(fed_label("*.rs", true, 1234, 12), both);
        let spec = build_spec(
            &SearchFields {
                content: "todo".into(),
                ..fields("*.rs", "/x")
            },
            &SearchOptions {
                not_containing: true,
                ..o
            },
            Path::new("/"),
            None,
            0,
        )
        .unwrap();
        assert_eq!(
            listing_label(&spec),
            "*.rs not containing \u{201c}todo\u{201d}"
        );
        let spec = build_spec(
            &fields(r"^a\d", "/x"),
            &SearchOptions {
                name_regex: true,
                ..o
            },
            Path::new("/"),
            None,
            0,
        )
        .unwrap();
        assert_eq!(listing_label(&spec), r"/^a\d/");
        let odd = SearchFields {
            content: "p\rq".into(),
            ..fields("\"a\nb\u{fdd0}\"", "/x")
        };
        let spec = build_spec(&odd, &o, Path::new("/"), None, 0).unwrap();
        assert_eq!(spec.name, "\"a\nb\u{fdd0}\"");
        assert_eq!(
            listing_label(&spec),
            "\"a[U+000A]b[U+FDD0]\" containing \u{201c}p[U+000D]q\u{201d}"
        );
        let two_lines = SearchFields {
            content: "p\nq".into(),
            ..fields("*", "/x")
        };
        assert!(build_spec(&two_lines, &o, Path::new("/"), None, 0).is_err());
    }

    #[test]
    fn every_reason_for_leaving_an_archive_out_has_a_sentence() {
        let archive = |reason, partly| SkippedArchive {
            path: "/a.zip".into(),
            in_archive: None,
            reason,
            message: "its list is\ndamaged".into(),
            cache_dir: None,
            partly,
        };
        for reason in [
            ErrorKind::NeedsPassword,
            ErrorKind::Memory,
            ErrorKind::Space,
            ErrorKind::Permission,
            ErrorKind::Retryable,
        ] {
            assert!(skipped_text(&archive(reason, false)).starts_with("Not searched: "));
            assert!(skipped_text(&archive(reason, true)).starts_with("Searched in part: "));
        }
        assert_eq!(
            skipped_text(&archive(ErrorKind::Fatal, true)),
            "Searched in part: its list is[U+000A]damaged"
        );
        // Not the archive's permissions.
        let mut refused = archive(ErrorKind::Permission, false);
        refused.cache_dir = Some(CacheDirRefused {
            dir: "/home/u/.cache/duet".into(),
            problem: CacheDirProblem::OthersCanChangeIt,
        });
        let text = skipped_text(&refused);
        assert!(text.contains("temporary copies in \u{201c}/home/u/.cache/duet\u{201d}"));
        assert!(!text.contains("read it"), "{text}");
    }

    #[test]
    fn common_root_of_several_folders() {
        assert_eq!(common_root(&[PathBuf::from("/a/b")]), PathBuf::from("/a/b"));
        assert_eq!(
            common_root(&[
                PathBuf::from("/a/b/c"),
                PathBuf::from("/a/b/d"),
                PathBuf::from("/a/b")
            ]),
            PathBuf::from("/a/b")
        );
        assert_eq!(
            common_root(&[PathBuf::from("/a"), PathBuf::from("/b")]),
            PathBuf::from("/")
        );
    }

    #[test]
    fn digits_are_grouped() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1000), "1,000");
        assert_eq!(group_digits(1_234_567), "1,234,567");
    }

    #[test]
    fn the_mark_beside_the_form_is_where_the_form_is() {
        let area = Bounds::new(
            gpui::point(px(10.), px(50.)),
            gpui::size(px(300.), px(100.)),
        );
        assert_eq!(scroll_mark(area, px(0.), px(0.)), None, "all in sight");
        let part = |offset| scroll_mark(area, px(offset), px(100.)).unwrap();
        let (bar, top) = part(0.);
        assert_eq!((bar.top(), bar.bottom()), (area.top(), area.bottom()));
        assert!(bar.left() > area.right());
        assert_eq!((top.top(), top.bottom()), (px(50.), px(100.)));
        let (_, end) = part(-100.);
        assert_eq!((end.top(), end.bottom()), (px(100.), px(150.)));
    }
}
