// SPDX-License-Identifier: MIT
//! T-5.3.6: the internal viewer (F3, FR-TOOL-01, design.md §9.6) -- a
//! full-window overlay the workspace owns like its dialogs, showing the
//! cursor file as text, binary, hex or an image.
//!
//! Layout of the module:
//! - `source.rs`, `text.rs`, `index.rs`, `search.rs`, `hex.rs`: the pure
//!   engine (no gpui, no threads), unit-tested over in-memory bytes.
//! - `image.rs`: decoding pictures within limits.
//! - `worker.rs`: the one blocking task per open file that runs the
//!   engine; the only code that reads the file.
//! - this file: `ViewerState`, the gpui entity -- key handling, the
//!   request/reply dance with the worker, and rendering (`render.rs`).
//!
//! The viewer never waits for the whole file: a page is a byte-offset
//! anchor plus as many rows as fit (`text::Pager`), so a 5 GB log and
//! a 200 MB single-line file open and jump to the end the same way a
//! small one does. The line index that makes "line N of M" and
//! `Ctrl+G <line>` possible is built in the background and is optional.
//!
//! T-5.3.8's quick view (Ctrl+Q, FR-TOOL-02) is the same entity in an
//! embedded flavour ([`ViewerState::new_embedded`]): it sits in place of
//! the inactive panel, follows the other panel's cursor through
//! [`ViewerState::show`], builds no line index, and Esc or Tab hand the
//! keyboard back to the file panel.
//!
//! Keys (design.md Appendix A, viewer context): Esc/F3 close, Space /
//! PgDn and Backspace / PgUp page, arrows line and column, Home/End,
//! Ctrl+F (and F7) find, Ctrl+G goto, Ctrl+PgDn/PgUp next/previous file,
//! W wrap, Ctrl+1/2/3/4 text/hex/binary/image. Duet additions: Ctrl+E
//! cycles the encoding override; inside the find bar Enter finds the next
//! hit and Shift+Enter the previous.

pub(crate) mod hex;
pub(crate) mod image;
pub(crate) mod index;
mod render;
pub(crate) mod search;
pub(crate) mod source;
pub(crate) mod text;
pub(crate) mod worker;

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use duet_vfs::MountLease;
use duet_widgets::input::{InputEvent, InputState};
use gpui::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, FocusHandle, Focusable, KeyBinding,
    Pixels, RenderImage, Size, Subscription, Task, WeakEntity, Window, actions, px,
};

use crate::archives::{Archives, PasswordNeed, ToUnlock, Why};
use crate::dialog_job::SAID_AFTER;
use crate::file_table::QuickSearchCancel;
use crate::location::{PanelLocation, escape_for_display};
use crate::password_dialog::Question;
use crate::workspace::{Asking, PanelSide, Workspace, yield_once};
use hex::{BINARY_WIDTH, HEX_WIDTHS, HexLayout, HexRow};
use source::ViewFile;
use text::{Detected, Page, Position, TextEncoding};
use worker::{Anchor, Reply, Request, WorkerHandle};

actions!(
    duet_viewer,
    [
        ViewerClose,
        ViewerPageDown,
        ViewerPageUp,
        ViewerLineDown,
        ViewerLineUp,
        ViewerHome,
        ViewerEnd,
        ViewerLeft,
        ViewerRight,
        ViewerFind,
        ViewerFindPrev,
        ViewerGoto,
        ViewerWrap,
        ViewerModeText,
        ViewerModeHex,
        ViewerModeBinary,
        ViewerModeImage,
        ViewerEncoding,
        ViewerNextFile,
        ViewerPrevFile,
        ViewerPassword,
    ]
);

pub(crate) fn bind_viewer_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", ViewerClose, Some("Viewer")),
        KeyBinding::new("f3", ViewerClose, Some("Viewer")),
        KeyBinding::new("enter", ViewerPassword, Some("Viewer")),
        KeyBinding::new("space", ViewerPageDown, Some("Viewer")),
        KeyBinding::new("pagedown", ViewerPageDown, Some("Viewer")),
        KeyBinding::new("backspace", ViewerPageUp, Some("Viewer")),
        KeyBinding::new("pageup", ViewerPageUp, Some("Viewer")),
        KeyBinding::new("down", ViewerLineDown, Some("Viewer")),
        KeyBinding::new("up", ViewerLineUp, Some("Viewer")),
        KeyBinding::new("home", ViewerHome, Some("Viewer")),
        KeyBinding::new("ctrl-home", ViewerHome, Some("Viewer")),
        KeyBinding::new("end", ViewerEnd, Some("Viewer")),
        KeyBinding::new("ctrl-end", ViewerEnd, Some("Viewer")),
        KeyBinding::new("left", ViewerLeft, Some("Viewer")),
        KeyBinding::new("right", ViewerRight, Some("Viewer")),
        KeyBinding::new("ctrl-f", ViewerFind, Some("Viewer")),
        KeyBinding::new("f7", ViewerFind, Some("Viewer")),
        KeyBinding::new("shift-enter", ViewerFindPrev, Some("Viewer > Input")),
        KeyBinding::new("ctrl-g", ViewerGoto, Some("Viewer")),
        KeyBinding::new("w", ViewerWrap, Some("Viewer")),
        KeyBinding::new("ctrl-1", ViewerModeText, Some("Viewer")),
        KeyBinding::new("ctrl-2", ViewerModeHex, Some("Viewer")),
        KeyBinding::new("ctrl-3", ViewerModeBinary, Some("Viewer")),
        KeyBinding::new("ctrl-4", ViewerModeImage, Some("Viewer")),
        KeyBinding::new("ctrl-e", ViewerEncoding, Some("Viewer")),
        KeyBinding::new("ctrl-pagedown", ViewerNextFile, Some("Viewer")),
        KeyBinding::new("ctrl-pageup", ViewerPrevFile, Some("Viewer")),
        // The panels' own Esc, which gives up a dialog on its way first.
        // F3, which closes as well, does not.
        KeyBinding::new("escape", QuickSearchCancel, Some("QuickView")),
    ]);
}

/// Monospace metrics; fixed, so a page's row count is viewport height
/// over [`LINE_HEIGHT`].
pub(crate) const FONT_SIZE: Pixels = px(13.);
pub(crate) const LINE_HEIGHT: Pixels = px(18.);
/// Columns a Left/Right press moves in no-wrap mode.
const H_STEP: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Text,
    Binary,
    Hex,
    Image,
}

impl Mode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Mode::Text => "Text",
            Mode::Binary => "Binary",
            Mode::Hex => "Hex",
            Mode::Image => "Image",
        }
    }
}

/// Which bar sits above the status line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Bar {
    None,
    Find,
    Goto,
}

/// The last text page received and what it was requested for.
pub(crate) struct TextView {
    pub(crate) page: Page,
    /// The encoding the page was decoded with (the override, or the
    /// detected one).
    pub(crate) encoding: TextEncoding,
    pub(crate) line: Option<u64>,
    pub(crate) total_lines: Option<u64>,
}

pub(crate) struct HexView {
    pub(crate) rows: Vec<HexRow>,
    pub(crate) first_row: u64,
    pub(crate) row_count: u64,
}

/// Where a viewer's files are: a panel's location and, inside an archive,
/// what reads them there.
#[derive(Clone)]
pub(crate) struct ViewPlace {
    pub(crate) location: PanelLocation,
    pub(crate) archive: Option<(MountLease, tokio::runtime::Handle)>,
}

impl ViewPlace {
    /// The file `name` here; `None` for a name that leads nowhere below.
    fn file(&self, name: &str) -> Option<ViewFile> {
        Some(match self.location.join(name)? {
            PanelLocation::Local(path) => ViewFile::Local(path),
            PanelLocation::Virtual(at) => {
                let (lease, runtime) = self.archive.clone()?;
                ViewFile::Archived { at, lease, runtime }
            }
        })
    }

    /// Which opening of the archive reads here: after the archive changed
    /// and was opened again, the same file is another one.
    fn opening(&self) -> Option<*const ()> {
        self.archive
            .as_ref()
            .map(|(lease, _)| Arc::as_ptr(lease.fs()).cast::<()>())
    }
}

/// The file `name` in `place`.
#[derive(Clone)]
pub(crate) struct ViewTarget {
    pub(crate) place: ViewPlace,
    pub(crate) name: String,
}

impl PartialEq for ViewTarget {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.place.location == other.place.location
            && self.place.opening() == other.place.opening()
    }
}

/// What the quick view should show for the cursor entry. One at a time, so
/// its size does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq)]
pub(crate) enum QuickTarget {
    File(ViewTarget),
    /// Its name, ready to show.
    Directory(String),
    Nothing,
}

/// Where the user wants to be in the file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Move {
    Start,
    End,
    /// So many rows on, or back.
    Rows(i64),
    Goto(Anchor),
    /// Where a search found something.
    Hit(u64),
}

impl Move {
    fn is_jump(self) -> bool {
        !matches!(self, Move::Rows(_))
    }
}

struct Going {
    /// The request's.
    id: u64,
    /// `None`: only what is shown, for another size, say.
    to: Option<Move>,
    /// Where he was then: asked for once more, so many rows on is the same
    /// place, whatever came meanwhile.
    from: Position,
}

pub(crate) struct ViewerState {
    /// The quick view flavour -- see the module doc comment.
    embedded: bool,
    /// Shown instead of a page: a directory under the cursor, or none.
    placeholder: Option<String>,
    place: ViewPlace,
    /// Regular files of the panel in display order; Ctrl+PgDn/PgUp walk
    /// them.
    files: Vec<String>,
    file_ix: usize,
    side: PanelSide,
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,

    worker: Option<WorkerHandle>,
    /// Hands on what `worker` answers.
    replies: Option<Task<()>>,
    len: u64,
    detected: Option<Detected>,
    mime: Option<&'static str>,
    /// `None` until the file's head has been sniffed.
    mode: Option<Mode>,
    /// The user picked a mode; auto-detection no longer overrides it on
    /// the next file.
    mode_forced: bool,
    /// The file last opened: Image mode is forced for that one only.
    opened: Option<ViewTarget>,
    encoding_override: Option<TextEncoding>,
    wrap: bool,
    h_offset: usize,
    hex_layout: HexLayout,

    top: Position,
    text: Option<TextView>,
    hex_first_row: u64,
    hex: Option<HexView>,
    image: Option<(Arc<RenderImage>, u32, u32)>,
    index_progress: Option<f32>,
    status: Option<String>,
    /// Why the page last asked for isn't shown, until one is.
    no_page: Option<String>,
    /// The page asked for and not here yet.
    going: Option<Going>,
    /// The last id of one.
    pages_asked: u64,
    /// Pages before this one are not waited for any more.
    first_wanted_page: u64,
    /// A key pressed before there was a page to move: done when there is one.
    wanted: Option<Move>,
    /// Runs while the user waits to get somewhere; then it is said where.
    patience: Option<Task<()>>,
    is_slow: bool,
    /// Why what is shown may be noise.
    unproven: Option<worker::Unproven>,
    /// Why its lines aren't counted.
    unread: Option<String>,
    /// The password without which the file cannot be shown.
    locked: Option<PasswordNeed>,
    /// While it is asked for. Dropped, the question goes.
    asking: Option<(tokio::sync::watch::Sender<()>, Task<()>)>,
    /// Giving up the password leaves the viewer open: Ctrl+PgDn/PgUp led here,
    /// or the file was shown before its password turned out wrong.
    stays: bool,
    window: AnyWindowHandle,

    viewport: Size<Pixels>,
    rows_visible: usize,
    cols_visible: usize,
    ch_width: Option<Pixels>,

    bar: Bar,
    find_input: Entity<InputState>,
    goto_input: Entity<InputState>,
    fold_case: bool,
    highlight: Option<Range<u64>>,
    search_progress: Option<f32>,
    /// The notice and the keys in the status line, as last drawn.
    #[cfg(test)]
    drawn_status: (String, String),
    fitted: render::Fitted,
    _subscriptions: Vec<Subscription>,
}

impl ViewerState {
    /// The F3 viewer on `files[file_ix]` in `place`.
    pub(crate) fn new(
        place: ViewPlace,
        files: Vec<String>,
        file_ix: usize,
        side: PanelSide,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(place, files, file_ix, side, workspace, false, window, cx);
        this.open_current(cx);
        this
    }

    /// The quick view, showing nothing until [`Self::show`]. `side` is
    /// the panel it replaces.
    pub(crate) fn new_embedded(
        side: PanelSide,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(
            ViewPlace {
                location: PathBuf::new().into(),
                archive: None,
            },
            Vec::new(),
            0,
            side,
            workspace,
            true,
            window,
            cx,
        );
        this.placeholder = Some("No file under the cursor".to_string());
        this
    }

    #[allow(clippy::too_many_arguments)] // every argument is a distinct piece of panel context
    fn build(
        place: ViewPlace,
        files: Vec<String>,
        file_ix: usize,
        side: PanelSide,
        workspace: WeakEntity<Workspace>,
        embedded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let find_input = cx.new(|cx| InputState::new(window, cx).placeholder("Find"));
        let goto_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Line, 50%, or 0x1F offset"));
        let _subscriptions = vec![
            cx.subscribe_in(&find_input, window, Self::on_find_event),
            cx.subscribe_in(&goto_input, window, Self::on_goto_event),
        ];
        Self {
            embedded,
            placeholder: None,
            place,
            files,
            file_ix,
            side,
            workspace,
            focus_handle: cx.focus_handle(),
            worker: None,
            replies: None,
            len: 0,
            detected: None,
            mime: None,
            mode: None,
            mode_forced: false,
            opened: None,
            encoding_override: None,
            wrap: false,
            h_offset: 0,
            hex_layout: HexLayout {
                width: 16,
                decimal: false,
                chars_only: false,
            },
            top: Position {
                row_start: 0,
                piece: 0,
            },
            text: None,
            hex_first_row: 0,
            hex: None,
            image: None,
            index_progress: None,
            status: None,
            no_page: None,
            going: None,
            pages_asked: 0,
            first_wanted_page: 0,
            wanted: None,
            patience: None,
            is_slow: false,
            unproven: None,
            unread: None,
            locked: None,
            asking: None,
            stays: false,
            window: window.window_handle(),
            viewport: Size::default(),
            rows_visible: 40,
            cols_visible: 120,
            ch_width: None,
            bar: Bar::None,
            find_input,
            goto_input,
            fold_case: true,
            highlight: None,
            search_progress: None,
            #[cfg(test)]
            drawn_status: Default::default(),
            fitted: Default::default(),
            _subscriptions,
        }
    }

    pub(crate) fn file(&self) -> Option<ViewFile> {
        self.place.file(self.files.get(self.file_ix)?)
    }

    /// The archive file on disk that what is shown is in.
    pub(crate) fn archive_file(&self) -> Option<PathBuf> {
        self.place.archive.as_ref()?;
        self.place.location.container_on_disk()
    }

    /// The file's name, ready to show.
    pub(crate) fn file_name(&self) -> String {
        let name = self.files.get(self.file_ix).map_or("", String::as_str);
        if self.place.location.is_virtual() {
            escape_for_display(name).into_owned()
        } else {
            name.to_string()
        }
    }

    #[cfg(test)]
    pub(crate) fn embedded(&self) -> bool {
        self.embedded
    }

    /// Quick view: show `target`, replacing whatever is shown. A new
    /// file reopens the worker; a directory or nothing shows a label.
    pub(crate) fn show(&mut self, target: QuickTarget, cx: &mut Context<Self>) {
        match target {
            QuickTarget::File(target) => {
                self.wanted = None;
                self.place = target.place;
                self.files = vec![target.name];
                self.file_ix = 0;
                self.placeholder = None;
                self.open_current(cx);
            }
            QuickTarget::Directory(name) => {
                self.clear_file(cx);
                self.placeholder = Some(format!("{name}/\ndirectory"));
                cx.notify();
            }
            QuickTarget::Nothing => {
                self.clear_file(cx);
                self.placeholder = Some("No file under the cursor".to_string());
                cx.notify();
            }
        }
    }

    /// Text and hex mode stay as chosen from one file to the next. Image
    /// mode does not: it would hand every file passed -- in quick view,
    /// every one the cursor reaches -- to an image decoder.
    fn end_forced_image(&mut self, next: Option<ViewTarget>) {
        if self.mode == Some(Mode::Image) && self.opened != next {
            self.mode_forced = false;
        }
        self.opened = next;
    }

    fn clear_file(&mut self, cx: &mut Context<Self>) {
        self.end_forced_image(None);
        self.worker = None;
        self.place.archive = None;
        self.replies = None;
        self.locked = None;
        self.unproven = None;
        self.unread = None;
        self.asking = None;
        self.files.clear();
        self.file_ix = 0;
        self.len = 0;
        self.detected = None;
        self.mime = None;
        if !self.mode_forced {
            self.mode = None;
        }
        self.text = None;
        self.hex = None;
        self.image = None;
        self.highlight = None;
        self.status = None;
        self.wanted = None;
        self.no_page_yet(cx);
        self.search_progress = None;
        self.index_progress = None;
    }

    #[cfg(test)]
    pub(crate) fn mode(&self) -> Option<Mode> {
        self.mode
    }

    pub(crate) fn encoding(&self) -> Option<TextEncoding> {
        self.encoding_override
            .or_else(|| self.detected.map(|d| d.encoding))
    }

    #[cfg(test)]
    pub(crate) fn wrap(&self) -> bool {
        self.wrap
    }

    fn status_text(&self) -> Option<&String> {
        self.status.as_ref().or(self.no_page.as_ref())
    }

    #[cfg(test)]
    pub(crate) fn status(&self) -> Option<&str> {
        self.status_text().map(String::as_str)
    }

    #[cfg(test)]
    pub(crate) fn highlight(&self) -> Option<Range<u64>> {
        self.highlight.clone()
    }

    #[cfg(test)]
    pub(crate) fn has_image(&self) -> bool {
        self.image.is_some()
    }

    #[cfg(test)]
    pub(crate) fn find_bar_open(&self) -> bool {
        self.bar == Bar::Find
    }

    #[cfg(test)]
    pub(crate) fn find_input(&self) -> &Entity<InputState> {
        &self.find_input
    }

    #[cfg(test)]
    pub(crate) fn placeholder(&self) -> Option<&str> {
        self.placeholder.as_deref()
    }

    // -- opening -----------------------------------------------------------

    /// (Re)opens the current file: a fresh worker, state reset, the
    /// first page requested once the head has been sniffed.
    fn open_current(&mut self, cx: &mut Context<Self>) {
        let Some(file) = self.file() else {
            return;
        };
        let target = self.files.get(self.file_ix).map(|name| ViewTarget {
            place: self.place.clone(),
            name: name.clone(),
        });
        self.end_forced_image(target);
        self.worker = None;
        self.len = 0;
        self.detected = None;
        self.mime = None;
        if !self.mode_forced {
            self.mode = None;
        }
        self.top = Position {
            row_start: 0,
            piece: 0,
        };
        self.h_offset = 0;
        self.text = None;
        self.hex_first_row = 0;
        self.hex = None;
        self.image = None;
        self.index_progress = None;
        self.status = None;
        self.no_page_yet(cx);
        self.unproven = None;
        self.unread = None;
        self.locked = None;
        self.asking = None;
        self.highlight = None;
        self.search_progress = None;

        let archives = cx.try_global::<Archives>().cloned();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Reply>();
        let handle = worker::spawn(file, archives, tx, !self.embedded);
        self.worker = Some(handle);
        // Replacing the task also drops what the previous file's worker has
        // sent and nobody has seen yet.
        self.replies = Some(cx.spawn(async move |this, cx| {
            while let Some(reply) = rx.recv().await {
                if this
                    .update(cx, |this, cx| this.on_reply(reply, cx))
                    .is_err()
                {
                    return;
                }
                yield_once().await;
            }
        }));
        cx.notify();
    }

    pub(crate) fn on_reply(&mut self, reply: Reply, cx: &mut Context<Self>) {
        // What was on its way when the password turned out wrong is noise.
        if self.locked.is_some() {
            return;
        }
        match reply {
            Reply::Opened {
                len,
                detected,
                mime,
            } => {
                self.len = len;
                self.detected = Some(detected);
                self.mime = mime;
                if self.mode.is_none() {
                    self.mode = Some(self.auto_mode());
                }
                if detected.bom > 0 {
                    self.top = Position {
                        row_start: detected.bom,
                        piece: 0,
                    };
                }
                self.request_current(cx);
            }
            Reply::Text { id, .. } | Reply::Hex { id, .. } | Reply::NoPage { id, .. }
                if id < self.first_wanted_page => {}
            Reply::Text {
                id,
                page,
                encoding,
                line,
                total_lines,
            } => {
                self.top = page.top;
                self.text = Some(TextView {
                    page,
                    encoding,
                    line,
                    total_lines,
                });
                self.no_page = None;
                self.page_came(id, cx);
            }
            Reply::Hex {
                id,
                rows,
                first_row,
                row_count,
            } => {
                self.hex_first_row = first_row;
                self.hex = Some(HexView {
                    rows,
                    first_row,
                    row_count,
                });
                self.no_page = None;
                self.page_came(id, cx);
            }
            Reply::NoPage { id, why } => {
                self.no_page = Some(why);
                self.page_came(id, cx);
            }
            Reply::Image {
                image,
                width,
                height,
            } => {
                self.image = Some((image, width, height));
            }
            Reply::SearchHit(range) => {
                self.search_progress = None;
                self.status = None;
                self.highlight = Some(range.clone());
                self.go(Move::Hit(range.start), cx);
            }
            Reply::SearchMiss => {
                self.search_progress = None;
                self.status = Some("Not found".to_string());
            }
            Reply::SearchProgress(fraction) => {
                self.search_progress = Some(fraction);
            }
            Reply::IndexProgress { fraction, complete } => {
                self.index_progress = (!complete).then_some(fraction);
                // They are counted once more, or were to the end.
                self.unread = None;
                if complete && self.mode == Some(Mode::Text) {
                    // Line numbers are final now.
                    self.request_current(cx);
                    return;
                }
            }
            Reply::Error(message) => {
                self.search_progress = None;
                self.status = Some(message);
                if self.detected.is_none() {
                    // It can't be opened: no key gets anywhere.
                    self.worker = None;
                    self.wanted = None;
                    self.no_page_yet(cx);
                }
            }
            Reply::Unproven(why) => {
                self.unproven = why;
                if why != Some(worker::Unproven::Checking) {
                    // Whoever counted the lines is through as well.
                    self.index_progress = None;
                }
            }
            Reply::Unread(why) => {
                self.index_progress = None;
                self.unread = Some(why);
            }
            Reply::Locked(need) => {
                (self.unproven, self.unread) = (None, None);
                self.stays |= self.detected.is_some();
                let text = match (need.why, self.embedded) {
                    (Why::Missing | Why::Wrong, false) => {
                        "This file is password-protected. Enter asks for the password."
                    }
                    (Why::Missing | Why::Wrong, true) => {
                        // (The pane is narrow.)
                        "Password-protected. F3 asks for it."
                    }
                    (Why::WrongOrDamaged, false) => {
                        "The password is wrong, or the file is damaged. Enter asks for the \
                         password."
                    }
                    (Why::WrongOrDamaged, true) => "Wrong password or damaged. F3 asks again.",
                };
                self.status = Some(text.to_string());
                self.locked = Some(need);
                // Found out late, what is shown so far is noise.
                (self.text, self.hex, self.image) = (None, None, None);
                (self.search_progress, self.index_progress) = (None, None);
                // Where he was going he wants to be with the right password too.
                let jump = self.going_to().filter(|to| to.is_jump());
                self.wanted = self.wanted.or(jump).filter(|_| !self.embedded);
                self.no_page_yet(cx);
                // And nothing more is read of it: a resize or a key would
                // bring the noise back.
                self.worker = None;
                // The quick view asks nothing: the cursor only passes.
                if !self.embedded {
                    self.ask_password(cx);
                }
            }
        }
        cx.notify();
    }

    /// Asks for the password of the file shown, and shows it then. Given up,
    /// the viewer closes, unless this or another file was seen in it before.
    pub(crate) fn ask_password(&mut self, cx: &mut Context<Self>) {
        let (Some(need), Some(ViewFile::Archived { at, lease, .. }), None) =
            (&self.locked, self.file(), &self.asking)
        else {
            return;
        };
        let (answer, answered) = tokio::sync::oneshot::channel();
        let (asking, wanted) = tokio::sync::watch::channel(());
        let question = Question {
            need: need.clone(),
            what: ToUnlock::Read { at, lease },
            answer,
            wanted,
        };
        let (workspace, window) = (self.workspace.clone(), self.window);
        let embedded = self.embedded;
        let task = cx.spawn(async move |this, cx| {
            let asked = window.update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.ask_password(question, Asking::Viewer { embedded }, window, cx)
                })
            });
            let fits = match asked {
                Ok(Ok(true)) => Some(matches!(answered.await, Ok(Ok(_)))),
                _ => None,
            };
            let _ = window.update(cx, |_, window, cx| {
                this.update(cx, |this, cx| {
                    this.asking = None;
                    if fits != Some(true) {
                        this.wanted = None;
                        this.mind_the_wait(cx);
                    }
                    match fits {
                        Some(true) => this.open_current(cx),
                        Some(false) if !this.stays && !this.embedded => this.close(window, cx),
                        _ => {}
                    }
                })
            });
        });
        self.asking = Some((asking, task));
    }

    /// A password was given: tries again to show a file that needs one.
    pub(crate) fn try_unlocked(&mut self, cx: &mut Context<Self>) {
        if self.locked.is_some() && self.asking.is_none() {
            self.open_current(cx);
        }
    }

    /// The id of the page asked for and not here yet.
    #[cfg(test)]
    pub(crate) fn page_under_way(&self) -> Option<u64> {
        self.going.as_ref().map(|going| going.id)
    }

    #[cfg(test)]
    pub(crate) fn drawn_status(&self) -> (String, String) {
        self.drawn_status.clone()
    }

    #[cfg(test)]
    pub(crate) fn is_counting(&self) -> bool {
        self.index_progress.is_some()
    }

    #[cfg(test)]
    pub(crate) fn unproven(&self) -> Option<worker::Unproven> {
        self.unproven
    }

    #[cfg(test)]
    pub(crate) fn is_locked(&self) -> bool {
        self.locked.is_some()
    }

    /// Image for `image/*`, hex for binary, text otherwise.
    fn auto_mode(&self) -> Mode {
        if self.mime.is_some_and(|m| m.starts_with("image/")) {
            Mode::Image
        } else if self.detected.is_some_and(|d| d.binary) {
            Mode::Hex
        } else {
            Mode::Text
        }
    }

    // -- requests ----------------------------------------------------------

    /// The page shown once more, for another size, say, or the one the user is
    /// waiting for.
    fn request_current(&mut self, cx: &mut Context<Self>) {
        match self.mode {
            Some(Mode::Text | Mode::Hex | Mode::Binary) if self.going_to().is_some() => {
                self.request_move_again(cx);
            }
            Some(Mode::Text) => self.request_text(Anchor::At(self.top), cx),
            Some(Mode::Hex) | Some(Mode::Binary) => self.request_hex(self.hex_first_row, cx),
            Some(Mode::Image) => {
                // A picture doesn't move: a key kept for the file is for nothing.
                self.wanted = None;
                self.mind_the_wait(cx);
                if self.image.is_none()
                    && let Some(worker) = &self.worker
                {
                    worker.send(Request::Image);
                }
            }
            None => {}
        }
        cx.notify();
    }

    /// The next page's id. `None`: there is nobody to ask, or not yet; the
    /// first page is asked for when the file is open.
    fn next_page(&mut self) -> Option<(u64, &WorkerHandle)> {
        let from = self.place();
        let worker = self.worker.as_ref().filter(|_| self.detected.is_some())?;
        self.pages_asked += 1;
        let id = self.pages_asked;
        self.going = Some(Going { id, to: None, from });
        Some((id, worker))
    }

    fn request_text(&mut self, anchor: Anchor, _cx: &mut Context<Self>) {
        let (rows, cols) = (
            self.rows_visible.max(1),
            self.wrap.then_some(self.cols_visible.max(1)),
        );
        let (encoding, highlight) = (self.encoding_override, self.highlight.clone());
        let Some((id, worker)) = self.next_page() else {
            return;
        };
        worker.send(Request::TextPage {
            id,
            anchor,
            rows,
            cols,
            encoding,
            highlight,
        });
    }

    fn request_hex(&mut self, first_row: u64, _cx: &mut Context<Self>) {
        let (rows, layout) = (self.rows_visible.max(1), self.current_hex_layout());
        let highlight = self.highlight.clone();
        let Some((id, worker)) = self.next_page() else {
            return;
        };
        worker.send(Request::HexPage {
            id,
            first_row,
            rows,
            layout,
            highlight,
        });
    }

    fn current_hex_layout(&self) -> HexLayout {
        if self.mode == Some(Mode::Binary) {
            HexLayout {
                width: BINARY_WIDTH,
                decimal: self.hex_layout.decimal,
                chars_only: true,
            }
        } else {
            HexLayout {
                chars_only: false,
                ..self.hex_layout
            }
        }
    }

    /// Whether the byte at `offset` is on the screen.
    fn shows(&self, offset: u64) -> bool {
        match self.mode {
            Some(Mode::Text) => self.text.as_ref().is_some_and(|t| {
                let rows = &t.page.rows;
                match (rows.first(), rows.last()) {
                    (Some(first), Some(last)) => offset >= first.row.start && offset < last.row.end,
                    _ => false,
                }
            }),
            Some(Mode::Hex) | Some(Mode::Binary) => {
                let row = offset / self.current_hex_layout().width as u64;
                self.hex
                    .as_ref()
                    .is_some_and(|h| row >= h.first_row && row < h.first_row + h.rows.len() as u64)
            }
            _ => false,
        }
    }

    /// Called from the render-time canvas with the body's size.
    fn record_viewport(&mut self, size: Size<Pixels>, cx: &mut Context<Self>) {
        if (self.viewport.width - size.width).abs() < px(1.0)
            && (self.viewport.height - size.height).abs() < px(1.0)
        {
            return;
        }
        self.viewport = size;
        let rows = (f32::from(size.height) / f32::from(LINE_HEIGHT)).floor() as usize;
        let ch = self.ch_width.map_or(8.0, f32::from).max(1.0);
        let cols = ((f32::from(size.width) - 16.0) / ch).floor() as usize;
        let changed = rows != self.rows_visible || cols != self.cols_visible;
        self.rows_visible = rows.max(1);
        self.cols_visible = cols.max(1);
        if changed {
            self.request_current(cx);
        }
    }

    // -- navigation ---------------------------------------------------------

    /// Where the page the user waits for is.
    fn going_to(&self) -> Option<Move> {
        self.going.as_ref()?.to
    }

    /// Every key that moves about in the file ends here. Before there is a page
    /// to move, the last one is kept; later the next one takes the place of one
    /// still under way, whose reading ends if that is far off.
    pub(crate) fn go(&mut self, to: Move, cx: &mut Context<Self>) {
        let can_open = self.worker.is_some() && self.locked.is_none();
        if self.mode == Some(Mode::Image) || !(can_open || self.asking.is_some()) {
            return;
        }
        if to == Move::Start {
            self.h_offset = 0;
        }
        let under_way = self.going_to();
        let is_shown = match self.mode {
            Some(Mode::Text) => self.text.is_some(),
            _ => self.hex.is_some(),
        };
        let first_comes = !is_shown && self.going.is_some() && under_way.is_none();
        if self.detected.is_none() || self.locked.is_some() || first_comes {
            self.wanted = Some(to);
        } else if under_way != Some(to) || !matches!(to, Move::Start | Move::End) {
            self.leave_the_jump();
            self.request_move(to, self.place(), cx);
        }
        self.mind_the_wait(cx);
        cx.notify();
    }

    /// The top of the screen.
    fn place(&self) -> Position {
        match self.mode {
            Some(Mode::Text) => self.top,
            _ => Position {
                row_start: self.current_offset(),
                piece: 0,
            },
        }
    }

    /// The page the user waits for, for another size, say.
    fn request_move_again(&mut self, cx: &mut Context<Self>) {
        if let Some(Going {
            to: Some(to), from, ..
        }) = self.going
        {
            self.request_move(to, from, cx);
        }
    }

    /// `from`: where the user was when he pressed the key.
    fn request_move(&mut self, to: Move, from: Position, cx: &mut Context<Self>) {
        match self.mode {
            Some(Mode::Text) => {
                let anchor = match to {
                    Move::Start => Anchor::Start,
                    Move::End => Anchor::End,
                    Move::Rows(delta) => Anchor::Scroll { from, delta },
                    Move::Goto(anchor) => anchor,
                    Move::Hit(offset) if self.shows(offset) => Anchor::At(self.top),
                    Move::Hit(offset) => Anchor::Offset(offset),
                };
                self.request_text(anchor, cx);
            }
            Some(Mode::Hex | Mode::Binary) => {
                let width = self.current_hex_layout().width as u64;
                let first = match to {
                    Move::Start => 0,
                    Move::End | Move::Goto(Anchor::End) => u64::MAX,
                    Move::Rows(delta) => (from.row_start / width).saturating_add_signed(delta),
                    Move::Goto(Anchor::Offset(o) | Anchor::Line(o)) => o / width,
                    Move::Goto(Anchor::Percent(p)) => (self.len as f64 * p / 100.0) as u64 / width,
                    Move::Goto(_) => 0,
                    Move::Hit(offset) if self.shows(offset) => self.hex_first_row,
                    Move::Hit(offset) => offset / width,
                };
                self.request_hex(first, cx);
            }
            Some(Mode::Image) | None => return,
        }
        if let Some(going) = &mut self.going {
            (going.to, going.from) = (Some(to), from);
        }
    }

    /// A jump under way is not waited for any more. (A step to the next rows is:
    /// each one of a key held down would begin anew.)
    fn leave_the_jump(&mut self) {
        if self.going_to().is_some_and(Move::is_jump) {
            self.first_wanted_page = self.pages_asked + 1;
            self.going = None;
            if let Some(worker) = &self.worker {
                worker.leave_pages_before(self.first_wanted_page);
            }
        }
    }

    /// The page with this id came, or can't: what was pressed meanwhile is done.
    fn page_came(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.going.as_ref().is_some_and(|going| going.id == id) {
            self.going = None;
            if let Some(to) = self.wanted.take() {
                self.request_move(to, self.place(), cx);
            }
        }
        self.mind_the_wait(cx);
    }

    /// None of this file is asked for: it is opened, or gone.
    fn no_page_yet(&mut self, cx: &mut Context<Self>) {
        self.first_wanted_page = self.pages_asked + 1;
        self.going = None;
        self.no_page = None;
        self.mind_the_wait(cx);
    }

    fn mind_the_wait(&mut self, cx: &mut Context<Self>) {
        if self.wanted.or(self.going_to()).is_none() {
            self.patience = None;
            self.is_slow = false;
        } else if self.patience.is_none() {
            self.patience = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SAID_AFTER).await;
                let _ = this.update(cx, |this, cx| {
                    this.is_slow = true;
                    cx.notify();
                });
            }));
        }
    }

    /// What the user waits for, once that takes a while.
    fn going_text(&self) -> Option<String> {
        let to = self.wanted.or(self.going_to());
        let to = to.filter(|_| self.is_slow && self.locked.is_none())?;
        Some(match to {
            Move::Start => "Going to the start\u{2026}".to_string(),
            Move::End | Move::Goto(Anchor::End) => "Going to the end\u{2026}".to_string(),
            Move::Goto(Anchor::Line(line)) => {
                format!("Going to line {}\u{2026}", thousands(line + 1))
            }
            Move::Goto(_) => "Going there\u{2026}".to_string(),
            Move::Hit(_) => "Going to the match\u{2026}".to_string(),
            Move::Rows(_) => "Reading the file\u{2026}".to_string(),
        })
    }

    fn scroll_rows(&mut self, delta: i64, cx: &mut Context<Self>) {
        self.go(Move::Rows(delta), cx);
    }

    fn page_down(&mut self, cx: &mut Context<Self>) {
        let rows = self.rows_visible.saturating_sub(1).max(1) as i64;
        self.scroll_rows(rows, cx);
    }

    fn page_up(&mut self, cx: &mut Context<Self>) {
        let rows = self.rows_visible.saturating_sub(1).max(1) as i64;
        self.scroll_rows(-rows, cx);
    }

    fn go_home(&mut self, cx: &mut Context<Self>) {
        self.go(Move::Start, cx);
    }

    fn go_end(&mut self, cx: &mut Context<Self>) {
        self.go(Move::End, cx);
    }

    fn scroll_left(&mut self, cx: &mut Context<Self>) {
        if self.h_offset > 0 {
            self.h_offset = self.h_offset.saturating_sub(H_STEP);
            cx.notify();
        }
    }

    fn scroll_right(&mut self, cx: &mut Context<Self>) {
        if self.mode == Some(Mode::Text) && !self.wrap {
            self.h_offset += H_STEP;
            cx.notify();
        }
    }

    pub(crate) fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        self.mode_forced = true;
        if self.mode == Some(mode) {
            return;
        }
        // Keep the place: carry the byte offset across modes.
        let offset = self.current_offset();
        self.leave_the_jump();
        self.going = None;
        self.mind_the_wait(cx);
        self.mode = Some(mode);
        self.h_offset = 0;
        // Such as why there is no picture.
        self.no_page = None;
        self.status = None;
        match mode {
            Mode::Text => {
                self.top = Position {
                    row_start: offset,
                    piece: 0,
                };
                self.request_text(Anchor::Offset(offset), cx);
            }
            Mode::Hex | Mode::Binary => {
                let width = self.current_hex_layout().width as u64;
                self.hex_first_row = offset / width;
                self.request_hex(self.hex_first_row, cx);
            }
            Mode::Image => self.request_current(cx),
        }
        cx.notify();
    }

    /// Auto mode again: re-detect for this file.
    fn set_mode_auto(&mut self, cx: &mut Context<Self>) {
        self.mode_forced = false;
        let mode = self.auto_mode();
        self.mode_forced = false;
        if self.mode != Some(mode) {
            self.set_mode(mode, cx);
            self.mode_forced = false;
        }
    }

    /// The byte offset of the top of the screen.
    pub(crate) fn current_offset(&self) -> u64 {
        match self.mode {
            Some(Mode::Text) | None => self.top.row_start,
            Some(Mode::Hex) | Some(Mode::Binary) => {
                self.hex_first_row * self.current_hex_layout().width as u64
            }
            Some(Mode::Image) => 0,
        }
    }

    fn toggle_wrap(&mut self, cx: &mut Context<Self>) {
        self.wrap = !self.wrap;
        self.h_offset = 0;
        if self.mode == Some(Mode::Text) {
            // Re-anchor on the row; the piece index changes meaning.
            self.request_row_again(cx);
        }
        cx.notify();
    }

    fn cycle_encoding(&mut self, cx: &mut Context<Self>) {
        let current = self.encoding();
        let Some(current) = current else {
            return;
        };
        self.encoding_override = Some(current.next());
        if self.mode == Some(Mode::Text) {
            self.request_row_again(cx);
        }
        cx.notify();
    }

    /// The row at the top once more, unless the user is on his way elsewhere.
    fn request_row_again(&mut self, cx: &mut Context<Self>) {
        match &mut self.going {
            Some(going) if going.to.is_some() => {
                // (The piece index changes meaning.)
                going.from.piece = 0;
                self.request_move_again(cx);
            }
            _ => self.request_text(Anchor::Offset(self.top.row_start), cx),
        }
    }

    fn cycle_hex_width(&mut self, cx: &mut Context<Self>) {
        let pos = HEX_WIDTHS
            .iter()
            .position(|w| *w == self.hex_layout.width)
            .unwrap_or(0);
        let offset = self.current_offset();
        self.hex_layout.width = HEX_WIDTHS[(pos + 1) % HEX_WIDTHS.len()];
        if self.mode == Some(Mode::Hex) {
            self.hex_first_row = offset / self.hex_layout.width as u64;
            self.request_current(cx);
        }
        cx.notify();
    }

    fn toggle_offset_base(&mut self, cx: &mut Context<Self>) {
        self.hex_layout.decimal = !self.hex_layout.decimal;
        if matches!(self.mode, Some(Mode::Hex) | Some(Mode::Binary)) {
            self.request_current(cx);
        }
        cx.notify();
    }

    fn step_file(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(next) = self.file_ix.checked_add_signed(delta) else {
            return;
        };
        if next >= self.files.len() {
            return;
        }
        self.file_ix = next;
        self.stays = true;
        self.wanted = None;
        self.close_bar(window, cx);
        self.open_current(cx);
        let name = self.files[next].clone();
        let side = self.side;
        let _ = self.workspace.update(cx, |workspace, cx| {
            workspace.viewer_moved_to(side, &name, cx);
        });
    }

    // -- find / goto bars --------------------------------------------------

    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bar = Bar::Find;
        self.no_page = None;
        self.status = None;
        self.find_input
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn open_goto(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bar = Bar::Goto;
        self.no_page = None;
        self.status = None;
        self.goto_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    fn close_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.bar == Bar::None {
            return;
        }
        self.bar = Bar::None;
        if let Some(worker) = &self.worker {
            worker
                .search_cancel
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.search_progress = None;
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn on_find_event(
        &mut self,
        _emitter: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::PressEnter { .. } = event {
            self.find(false, cx);
        }
    }

    fn on_goto_event(
        &mut self,
        _emitter: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::PressEnter { .. } = event {
            let text = self.goto_input.read(cx).value().to_string();
            self.goto(text.trim(), cx);
            self.close_bar(window, cx);
        }
    }

    /// Searches from just after the current hit (or the top of the
    /// screen) forward, or from the current hit backward.
    pub(crate) fn find(&mut self, backward: bool, cx: &mut Context<Self>) {
        // Enter in the search field too does what the status line says.
        if self.locked.is_some() && !self.embedded {
            self.ask_password(cx);
            return;
        }
        let query = self.find_input.read(cx).value().to_string();
        if query.is_empty() {
            return;
        }
        let Some(worker) = &self.worker else {
            return;
        };
        let from = match (&self.highlight, backward) {
            (Some(hit), false) => hit.start + 1,
            (Some(hit), true) => hit.start,
            (None, false) => self.current_offset(),
            (None, true) => self.len,
        };
        self.no_page = None;
        self.status = None;
        self.search_progress = Some(0.0);
        worker.send(Request::Search {
            query,
            from,
            backward,
            fold_case: self.fold_case,
            encoding: self.encoding_override,
        });
        cx.notify();
    }

    /// `123` is a line (hex mode: a byte offset), `45%` a position,
    /// `0x1F` a byte offset.
    pub(crate) fn goto(&mut self, text: &str, cx: &mut Context<Self>) {
        let Some(target) = parse_goto(text, matches!(self.mode, Some(Mode::Hex | Mode::Binary)))
        else {
            self.status = Some(format!("Can't go to \u{201c}{text}\u{201d}"));
            cx.notify();
            return;
        };
        self.go(Move::Goto(target), cx);
    }

    // -- workspace integration ---------------------------------------------

    pub(crate) fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let embedded = self.embedded;
        let focused = self.focus_handle.is_focused(window);
        let _ = self.workspace.update(cx, |workspace, cx| {
            if embedded {
                workspace.close_quick_view(focused, window, cx);
            } else {
                workspace.close_viewer(window, cx);
            }
        });
    }

    /// The palette's `view.*` commands (`docs/commands.md`); `view.open`
    /// is the workspace's. `false` for an id this doesn't know.
    pub(crate) fn run_command(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match id {
            "view.close" => self.close(window, cx),
            "view.mode_text" => self.set_mode(Mode::Text, cx),
            "view.mode_hex" => self.set_mode(Mode::Hex, cx),
            "view.mode_binary" => self.set_mode(Mode::Binary, cx),
            "view.mode_image" => self.set_mode(Mode::Image, cx),
            "view.mode_auto" => self.set_mode_auto(cx),
            "view.set_encoding" => self.cycle_encoding(cx),
            "view.search" => self.open_find(window, cx),
            "view.search_next" => self.find(false, cx),
            "view.search_prev" => self.find(true, cx),
            "view.hex_set_width" => self.cycle_hex_width(cx),
            "view.hex_toggle_offset_base" => self.toggle_offset_base(cx),
            "view.next_file" => self.step_file(1, window, cx),
            "view.prev_file" => self.step_file(-1, window, cx),
            "view.wrap_toggle" => self.toggle_wrap(cx),
            _ => return false,
        }
        true
    }

    // -- test seams ----------------------------------------------------------

    #[cfg(test)]
    pub(crate) fn visible_rows(&self) -> Vec<String> {
        match self.mode {
            Some(Mode::Text) => self
                .text
                .as_ref()
                .map(|t| t.page.rows.iter().map(|r| r.text.clone()).collect())
                .unwrap_or_default(),
            Some(Mode::Hex) | Some(Mode::Binary) => self
                .hex
                .as_ref()
                .map(|h| h.rows.iter().map(|r| r.text.clone()).collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }
}

/// See [`ViewerState::goto`].
fn parse_goto(text: &str, byte_mode: bool) -> Option<Anchor> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(pct) = text.strip_suffix('%') {
        let pct: f64 = pct.trim().parse().ok()?;
        return Some(Anchor::Percent(pct));
    }
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        let offset = u64::from_str_radix(hex, 16).ok()?;
        return Some(Anchor::Offset(offset));
    }
    let number: u64 = text.replace([',', '_', ' '], "").parse().ok()?;
    if byte_mode {
        Some(Anchor::Offset(number))
    } else {
        Some(Anchor::Line(number.saturating_sub(1)))
    }
}

impl Focusable for ViewerState {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Regular files (anything but directories) of a listing, for the
/// viewer's sibling walk; the workspace builds it from the panel.
pub(crate) fn file_index(files: &[String], name: &str) -> Option<usize> {
    files.iter().position(|f| f == name)
}

/// Human-readable byte count for the status line.
pub(crate) fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `1,234,567`.
pub(crate) fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goto_parses_lines_percentages_and_offsets() {
        assert_eq!(parse_goto("12", false), Some(Anchor::Line(11)));
        assert_eq!(parse_goto("1,200", false), Some(Anchor::Line(1199)));
        assert_eq!(parse_goto("0", false), Some(Anchor::Line(0)));
        assert_eq!(parse_goto("12", true), Some(Anchor::Offset(12)));
        assert_eq!(parse_goto(" 50 % ", false), Some(Anchor::Percent(50.0)));
        assert_eq!(parse_goto("0x1F", false), Some(Anchor::Offset(31)));
        assert_eq!(parse_goto("abc", false), None);
        assert_eq!(parse_goto("", false), None);
    }

    #[test]
    fn status_formatting_helpers() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(5 * 1024 * 1024 * 1024), "5.0 GiB");
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(file_index(&["a".into(), "b".into()], "b"), Some(1));
    }
}
