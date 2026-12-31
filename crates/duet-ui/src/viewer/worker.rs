// SPDX-License-Identifier: MIT
//! The viewer's I/O thread (T-5.3.6): everything that touches the file
//! runs here, never on the UI thread. The entity sends [`Request`]s
//! down a channel and receives [`Reply`]s on another; page requests
//! coalesce (only the newest matters while the user holds a key),
//! searches never drop.
//!
//! A second thread builds the sparse line index (`index.rs`) for text
//! files and reports progress through the same reply channel; it stops
//! when the handle is dropped (the viewer closed or moved on).
//!
//! Both are plain named threads rather than `spawn_blocking` tasks on
//! the core Tokio runtime, deliberately: the serve loop lives as long as
//! the viewer, and `tokio::runtime::Runtime`'s `Drop` waits for every
//! blocking task to finish -- a test that drops its runtime before the
//! GPUI entities (every `#[gpui::test]` does) would then hang forever
//! on a loop that is waiting for those very entities to drop its
//! sender. The UI-thread rule is what matters here, and these threads
//! honour it exactly as the command line's reader threads do.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::RenderImage;

use crate::archives::{Archives, PROOF, PasswordNeed};
use crate::svg_helper::Refusal;

use super::hex::{self, HexLayout, HexRow};
use super::image::Decoded;
use super::index::{self, LineIndex};
use super::search::{self, SearchSpec};
use super::source::{
    ByteSource, CHUNK, FileSource, Leave, RestState, StopSignal, ViewFile, is_left,
    is_out_of_memory, page_error_text, password_need, read_error_text, search_error_text,
    unread_text,
};
use super::text::{self, Detected, HEAD_BYTES, Page, Pager, Position, TextEncoding, Walker};

/// Where a text page should start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Anchor {
    /// Exactly here (a re-render after a resize or a mode change).
    At(Position),
    /// `delta` visual rows from `from`, clamped to the file.
    Scroll {
        from: Position,
        delta: i64,
    },
    Start,
    End,
    /// The row containing this byte.
    Offset(u64),
    /// 0-based line; waits briefly for the index to reach it.
    Line(u64),
    /// 0.0 ..= 100.0.
    Percent(f64),
}

#[derive(Debug)]
pub(crate) enum Request {
    TextPage {
        /// Counts the pages asked for.
        id: u64,
        anchor: Anchor,
        rows: usize,
        /// `None`: no wrapping.
        cols: Option<usize>,
        encoding: Option<TextEncoding>,
        highlight: Option<Range<u64>>,
    },
    HexPage {
        id: u64,
        first_row: u64,
        rows: usize,
        layout: HexLayout,
        highlight: Option<Range<u64>>,
    },
    Image,
    Search {
        query: String,
        from: u64,
        backward: bool,
        fold_case: bool,
        encoding: Option<TextEncoding>,
    },
}

pub(crate) enum Reply {
    Opened {
        len: u64,
        detected: Detected,
        /// `duet_meta::sniff` on the head.
        mime: Option<&'static str>,
    },
    Text {
        /// Of the request.
        id: u64,
        page: Page,
        encoding: TextEncoding,
        /// 0-based line of the top row, when indexed.
        line: Option<u64>,
        total_lines: Option<u64>,
    },
    Hex {
        id: u64,
        rows: Vec<HexRow>,
        first_row: u64,
        row_count: u64,
    },
    /// The page asked for can't be shown, and why. What is shown stays.
    NoPage {
        id: u64,
        why: String,
    },
    Image {
        image: Arc<RenderImage>,
        width: u32,
        height: u32,
    },
    SearchHit(Range<u64>),
    SearchMiss,
    SearchProgress(f32),
    IndexProgress {
        fraction: f32,
        complete: bool,
    },
    /// What is shown may be the noise a wrong password makes. `None`: the
    /// file was read to its end, and the password fits.
    Unproven(Option<Unproven>),
    /// Its lines can't be counted, as the file can't be read to its end: what
    /// to say for as long as it is shown.
    Unread(String),
    /// The file cannot be read without a password, or without another one.
    Locked(PasswordNeed),
    /// Human-readable; the viewer shows it in its status line.
    Error(String),
}

/// Why it is not known that the password of a file fits: its formats say so
/// only at its end, further on than [`PROOF`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unproven {
    /// The rest is being read.
    Checking,
    /// The quick view reads no more of a file under the cursor.
    QuickView,
    /// It is over [`MOST_CHECKED`].
    TooBig,
    /// The rest could not be read, for another reason than the password.
    Unread,
    /// Others use the memory it takes to unpack it.
    NoMemory,
}

/// The largest file that is read to its end only to see whether its password
/// fits, which keeps a processor busy for as long. (Text is read anyway, to
/// count its lines.)
const MOST_CHECKED: u64 = 1 << 30;

impl Unproven {
    /// About a file of `len` bytes which `may_be_noise`. `quick_view`: it is
    /// not read further than needed; `is_counted`: its lines are counted.
    fn of(len: u64, quick_view: bool, is_counted: bool) -> Option<Self> {
        match len {
            0..=PROOF => None,
            _ if quick_view => Some(Unproven::QuickView),
            _ if is_counted || len <= MOST_CHECKED => Some(Unproven::Checking),
            _ => Some(Unproven::TooBig),
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Unproven::Checking => "Password not confirmed yet: checking the file\u{2026}",
            // The pane is narrow; F3 says more.
            Unproven::QuickView => "Password not confirmed",
            Unproven::TooBig => "Password not confirmed: files over 1 GiB are not checked.",
            Unproven::NoMemory => {
                "Password not confirmed: not enough memory to check the file now."
            }
            Unproven::Unread => "Password not confirmed: the file can\u{2019}t be read to its end.",
        }
    }
}

/// Reads `src` to its end, which says whether its password fits.
fn check(src: &mut FileSource, stopped: &AtomicBool) -> std::io::Result<()> {
    let mut at = 0;
    while at < src.len() && !stopped.load(Ordering::Relaxed) {
        match src.read(at, CHUNK as usize)? {
            read if read.is_empty() => break,
            read => at += read.len() as u64,
        }
        #[cfg(test)]
        if at >= src.len() / 2 {
            let _ = src.wait_for(&checking_gate(&src.name()));
        }
    }
    Ok(())
}

/// Held, the check of a file of this name doesn't begin.
#[cfg(test)]
pub(crate) fn check_gate(name: &str) -> std::path::PathBuf {
    std::path::Path::new("\0check").join(name)
}

/// Held, one stops after the first half, for as long as it may go on.
#[cfg(test)]
pub(crate) fn checking_gate(name: &str) -> std::path::PathBuf {
    std::path::Path::new("\0checking").join(name)
}

/// Held, no page is read that is not at the beginning of a file of this name.
#[cfg(test)]
pub(crate) fn page_gate(name: &str) -> std::path::PathBuf {
    std::path::Path::new("\0page").join(name)
}

/// What a read to the end of `file` says about its password.
fn verdict(file: &ViewFile, read: std::io::Result<()>) -> Reply {
    match read {
        Ok(()) => Reply::Unproven(None),
        Err(e) if password_need(file, &e).is_some() => failed(file, &e),
        Err(e) if is_out_of_memory(&e) => Reply::Unproven(Some(Unproven::NoMemory)),
        Err(_) => Reply::Unproven(Some(Unproven::Unread)),
    }
}

fn count_lines(
    src: &mut FileSource,
    enc: TextEncoding,
    index: &Mutex<LineIndex>,
    state: &RestState,
    replies: &ReplySender,
) -> std::io::Result<()> {
    let mut last_report = Instant::now();
    let report = || {
        if last_report.elapsed() >= Duration::from_millis(100) {
            last_report = Instant::now();
            let index = index.lock().unwrap_or_else(|e| e.into_inner());
            let _ = replies.send(Reply::IndexProgress {
                fraction: index.progress(),
                complete: false,
            });
        }
    };
    index::build(src, enc, index, &state.stopped, report)
}

/// The entity's end: dropping it ends both blocking tasks.
pub(crate) struct WorkerHandle {
    requests: mpsc::Sender<Request>,
    stop: Arc<AtomicBool>,
    /// Dropping it ends a read of a slow archive ([`StopSignal`]).
    _reading: tokio::sync::watch::Sender<()>,
    first_wanted: tokio::sync::watch::Sender<u64>,
    /// Set to abandon the search in flight (Esc).
    pub(crate) search_cancel: Arc<AtomicBool>,
    /// Whether the picture is wanted: from the last request for it until
    /// one for a page of text or bytes.
    image_wanted: Arc<AtomicBool>,
    #[cfg(test)]
    thread: Option<std::thread::ThreadId>,
}

impl WorkerHandle {
    pub(crate) fn send(&self, request: Request) {
        match request {
            Request::Image => self.image_wanted.store(true, Ordering::Relaxed),
            Request::TextPage { .. } | Request::HexPage { .. } => {
                self.image_wanted.store(false, Ordering::Relaxed);
            }
            Request::Search { .. } => {}
        }
        let _ = self.requests.send(request);
    }

    /// Nobody waits for a page before the one with this id: one that is being
    /// read ends ([`Leave`]).
    pub(crate) fn leave_pages_before(&self, id: u64) {
        self.first_wanted.send_replace(id);
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.search_cancel.store(true, Ordering::Relaxed);
    }
}

pub(crate) type ReplySender = tokio::sync::mpsc::UnboundedSender<Reply>;

/// Opens `file` on its own thread and serves requests until the handle
/// is dropped. `build_index`: scan the file for line numbers in the
/// background (the F3 viewer); the quick view passes `false` so a large
/// file under the cursor costs one page, not a full read. `archives`: whose
/// passwords read it, if it is in one.
pub(crate) fn spawn(
    file: ViewFile,
    archives: Option<Archives>,
    replies: ReplySender,
    build_index: bool,
) -> WorkerHandle {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let search_cancel = Arc::new(AtomicBool::new(false));
    let (reading, stopped) = tokio::sync::watch::channel(());
    let (first_wanted, first_wanted_page) = tokio::sync::watch::channel(0);
    let image_wanted = Arc::new(AtomicBool::new(false));
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut handle = WorkerHandle {
        requests: tx,
        stop: stop.clone(),
        _reading: reading,
        first_wanted,
        search_cancel: search_cancel.clone(),
        image_wanted: image_wanted.clone(),
        #[cfg(test)]
        thread: None,
    };
    let spawned = std::thread::Builder::new()
        .name("duet-viewer".to_string())
        .spawn(move || {
            serve(
                file,
                archives,
                stopped,
                rx,
                replies,
                Signals {
                    stop,
                    first_wanted_page,
                    search_cancel,
                    image_wanted,
                },
                build_index,
            );
        });
    match spawned {
        #[cfg(test)]
        Ok(spawned) => handle.thread = Some(spawned.thread().id()),
        #[cfg(not(test))]
        Ok(_) => {}
        Err(e) => {
            tracing::error!(target: "duet_ui::viewer", error = %e, "viewer thread failed to start");
        }
    }
    handle
}

/// The largest image file that is opened.
const MAX_IMAGE_BYTES: u64 = 256 << 20;

/// All of `src`, or `None` once it is `unwanted`: a large member of a slow
/// archive takes a while, and a page of text may be waiting.
fn read_while_wanted(
    src: &mut impl ByteSource,
    unwanted: &dyn Fn() -> bool,
) -> Option<std::io::Result<Vec<u8>>> {
    let mut bytes = Vec::new();
    while (bytes.len() as u64) < src.len() {
        if unwanted() {
            return None;
        }
        match src.read(bytes.len() as u64, CHUNK as usize) {
            // It shrank meanwhile: what there is.
            Ok(read) if read.is_empty() => break,
            Ok(read) => bytes.extend_from_slice(&read),
            Err(err) => return Some(Err(err)),
        }
    }
    Some(Ok(bytes))
}

struct Worker {
    svg_by_name: bool,
    file: ViewFile,
    src: FileSource,
    detected: Detected,
    index: Option<Arc<Mutex<LineIndex>>>,
    /// Whether the password is to be checked by reading the file to its end.
    is_checked: bool,
    replies: ReplySender,
    first_wanted_page: tokio::sync::watch::Receiver<u64>,
    search_cancel: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    image_wanted: Arc<AtomicBool>,
    /// The picture has been sent, or why there is none: the view asks again
    /// whenever its size changes.
    image_answer: Option<Result<(), String>>,
    /// [`crate::svg_helper::draw`], except in a test.
    draw_svg: DrawSvg,
}

type DrawSvg = Box<dyn Fn(&[u8], &dyn Fn() -> bool) -> Result<Decoded, Refusal>>;

/// What the view tells a worker while it is busy.
struct Signals {
    stop: Arc<AtomicBool>,
    first_wanted_page: tokio::sync::watch::Receiver<u64>,
    search_cancel: Arc<AtomicBool>,
    image_wanted: Arc<AtomicBool>,
}

/// Why reading `file` failed.
fn failed(file: &ViewFile, e: &std::io::Error) -> Reply {
    match password_need(file, e) {
        Some(need) => Reply::Locked(need),
        None => Reply::Error(read_error_text(e)),
    }
}

/// So long after the view needed the file for itself the rest of it is read
/// again, from its beginning; twice as long the next time, and so on.
const REST_AGAIN_AFTER: Duration = Duration::from_secs(2);
const REST_AGAIN_AT_MOST: Duration = Duration::from_secs(60);

fn serve(
    file: ViewFile,
    archives: Option<Archives>,
    stopped: StopSignal,
    rx: mpsc::Receiver<Request>,
    replies: ReplySender,
    signals: Signals,
    build_index: bool,
) {
    let Signals {
        stop,
        first_wanted_page,
        search_cancel,
        image_wanted,
    } = signals;
    let mut src = match FileSource::open(&file, &stopped, archives) {
        Ok(src) => src,
        Err(e) => {
            let _ = replies.send(failed(&file, &e));
            return;
        }
    };
    let head = match src.read(0, HEAD_BYTES) {
        Ok(h) => h,
        Err(e) => {
            let _ = replies.send(failed(&file, &e));
            return;
        }
    };
    // Shown only once a password is known to fit, where that costs no more
    // than when it is asked for: what a wrong one makes of the file is noise.
    let may_be_noise = file.may_be_noise() && !src.is_confirmed();
    if may_be_noise {
        let end = src.len().min(PROOF);
        let mut at = head.len() as u64;
        while at < end {
            match src.read(at, CHUNK as usize) {
                Ok(read) if read.is_empty() => break,
                Ok(read) => at += read.len() as u64,
                Err(e) => {
                    let _ = replies.send(failed(&file, &e));
                    return;
                }
            }
        }
    }
    let detected = text::detect(&head);
    let mime = duet_meta::sniff(&head);
    let len = src.len();
    if replies
        .send(Reply::Opened {
            len,
            detected,
            mime,
        })
        .is_err()
    {
        return;
    }

    // The line index, for text that is worth counting.
    let is_image = mime.is_some_and(|m| m.starts_with("image/"));
    let is_counted = build_index && !detected.binary && !is_image;
    let unproven = may_be_noise
        .then(|| Unproven::of(len, !build_index, is_counted))
        .flatten();
    if unproven.is_some() {
        // Before whoever finds out more.
        let _ = replies.send(Reply::Unproven(unproven));
    }
    let index = is_counted.then(|| Arc::new(Mutex::new(LineIndex::new(detected.bom, len))));

    let mut worker = Worker {
        svg_by_name: std::path::Path::new(&file.name())
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("svg") || e.eq_ignore_ascii_case("svgz")),
        file,
        src,
        detected,
        index,
        is_checked: unproven == Some(Unproven::Checking),
        replies,
        first_wanted_page,
        search_cancel,
        stop: stop.clone(),
        image_wanted,
        image_answer: None,
        draw_svg: Box::new(crate::svg_helper::draw),
    };
    worker.read_the_rest();
    let mut again_after = REST_AGAIN_AFTER;
    loop {
        let first = match worker.src.rest_is_due() {
            false => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            true => rx.recv_timeout(again_after),
        };
        let first = match first {
            Ok(first) => first,
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                if worker.src.rest_gave_way() {
                    again_after = (again_after * 2).min(REST_AGAIN_AT_MOST);
                    worker.read_the_rest();
                }
                continue;
            }
        };
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // Coalesce: the newest page request wins; searches and image
        // loads are kept, in order, and served first.
        let mut page: Option<Request> = None;
        let mut others = Vec::new();
        let mut queue = vec![first];
        while let Ok(more) = rx.try_recv() {
            queue.push(more);
        }
        for request in queue {
            match request {
                Request::TextPage { .. } | Request::HexPage { .. } => page = Some(request),
                other => others.push(other),
            }
        }
        for request in others.into_iter().chain(page) {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if let Some(reply) = worker.handle(request)
                && worker.replies.send(reply).is_err()
            {
                return;
            }
        }
    }
}

/// The end of the thread that reads the rest, however it comes: sets
/// [`RestState::ended`] when dropped, and says that the file wasn't read if it
/// didn't come to its regular end.
struct Ending {
    state: Arc<RestState>,
    /// What to say then.
    otherwise: Option<(ReplySender, Reply)>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        self.state.ended.store(true, Ordering::Relaxed);
        if let Some((replies, reply)) = self.otherwise.take()
            && !self.state.stopped.load(Ordering::Relaxed)
        {
            let _ = replies.send(reply);
        }
    }
}

impl Worker {
    /// Reads the file to its end on another thread, if its lines are to be
    /// counted or its password is to be checked.
    fn read_the_rest(&mut self) {
        let (index, is_checked) = (self.index.clone(), self.is_checked);
        if index.is_none() && !is_checked {
            return;
        }
        if let Some(index) = &index {
            // Not where one that gave way had got to.
            let fresh = LineIndex::new(self.detected.bom, self.src.len());
            *index.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
            let _ = self.replies.send(Reply::IndexProgress {
                fraction: 0.0,
                complete: false,
            });
        }
        let (src, state) = self.src.for_the_rest();
        let (file, replies) = (self.file.clone(), self.replies.clone());
        let enc = self.detected.encoding;
        let otherwise = match is_checked {
            true => Reply::Unproven(Some(Unproven::Unread)),
            false => Reply::Unread("The file can\u{2019}t be read to its end.".to_string()),
        };
        let ending = Ending {
            state: state.clone(),
            otherwise: Some((self.replies.clone(), otherwise)),
        };
        let name = match index {
            Some(_) => "duet-viewer-index",
            None => "duet-viewer-check",
        };
        let reader = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                // `src` and its memory go first.
                let mut ending = ending;
                let mut src = src;
                #[cfg(test)]
                if is_checked {
                    let _ = src.wait_for(&check_gate(&src.name()));
                }
                let read = match &index {
                    Some(index) => count_lines(&mut src, enc, index, &state, &replies),
                    None => check(&mut src, &state.stopped),
                };
                if state.stopped.load(Ordering::Relaxed) {
                    return;
                }
                if index.is_some() && read.is_ok() {
                    let _ = replies.send(Reply::IndexProgress {
                        fraction: 1.0,
                        complete: true,
                    });
                }
                if is_checked {
                    if read.is_ok() {
                        src.confirm();
                    }
                    let _ = replies.send(verdict(&file, read));
                } else if let Err(e) = read {
                    let _ = replies.send(Reply::Unread(unread_text(&e)));
                }
                ending.otherwise = None;
            });
        if let Err(e) = reader {
            tracing::error!(target: "duet_ui::viewer", error = %e, "{name} thread failed to start");
        }
    }

    fn pager(&self, encoding: Option<TextEncoding>) -> Pager {
        let mut pager = Pager::new(self.detected);
        if let Some(enc) = encoding
            && enc != self.detected.encoding
        {
            pager.enc = enc;
            // A manual override keeps a real BOM skipped only when it
            // belongs to the chosen encoding.
            pager.bom = 0;
        }
        pager
    }

    /// `None`: nobody waits for an answer.
    fn handle(&mut self, request: Request) -> Option<Reply> {
        let page = match &request {
            Request::TextPage { id, .. } | Request::HexPage { id, .. } => Some(*id),
            Request::Image | Request::Search { .. } => None,
        };
        self.src.leave = page.map(|page| Leave {
            page,
            first_wanted: self.first_wanted_page.clone(),
        });
        let result = self.answer(request);
        self.src.leave = None;
        match (result, page) {
            (Ok(reply), _) => reply,
            (Err(e), Some(_)) if is_left(&e) => None,
            (Err(e), page) => Some(match (password_need(&self.file, &e), page) {
                (Some(need), _) => Reply::Locked(need),
                (None, Some(id)) => Reply::NoPage {
                    id,
                    why: page_error_text(&e),
                },
                (None, None) => Reply::Error(search_error_text(&e)),
            }),
        }
    }

    fn answer(&mut self, request: Request) -> std::io::Result<Option<Reply>> {
        #[cfg(test)]
        if !matches!(
            request,
            Request::TextPage {
                anchor: Anchor::Start | Anchor::At(Position { row_start: 0, .. }),
                ..
            } | Request::HexPage { first_row: 0, .. }
        ) {
            self.src.wait_for(&page_gate(&self.src.name()))?;
        }
        match request {
            Request::TextPage {
                id,
                anchor,
                rows,
                cols,
                encoding,
                highlight,
            } => self.text_page(id, anchor, rows, cols, encoding, highlight),
            Request::HexPage {
                id,
                first_row,
                rows,
                layout,
                highlight,
            } => self.hex_page(id, first_row, rows, layout, highlight),
            Request::Image => return Ok(self.image()),
            Request::Search {
                query,
                from,
                backward,
                fold_case,
                encoding,
            } => self.search(&query, from, backward, fold_case, encoding),
        }
        .map(Some)
    }

    fn text_page(
        &mut self,
        id: u64,
        anchor: Anchor,
        rows: usize,
        cols: Option<usize>,
        encoding: Option<TextEncoding>,
        highlight: Option<Range<u64>>,
    ) -> std::io::Result<Reply> {
        let pager = self.pager(encoding);
        let rows = rows.max(1);
        let len = self.src.len();
        let line_target = match anchor {
            Anchor::Line(line) => Some(line),
            _ => None,
        };
        let line_offset = match line_target {
            Some(line) => Some(self.wait_for_line(pager.enc, line)?),
            None => None,
        };
        let mut walker = Walker::new(pager, &mut self.src, cols, highlight);
        let top = match anchor {
            Anchor::At(pos) => pos,
            Anchor::Scroll { from, delta } => walker.scroll(from, delta, rows)?,
            Anchor::Start => walker.start(),
            Anchor::End => walker.end_top(rows)?,
            Anchor::Offset(offset) => walker.position_at(offset)?,
            Anchor::Line(_) => match line_offset.flatten() {
                Some(offset) => walker.position_at(offset)?,
                None => {
                    return Ok(Reply::NoPage {
                        id,
                        why: "That line isn't indexed yet (or doesn't exist)".to_string(),
                    });
                }
            },
            Anchor::Percent(pct) => {
                let offset = ((len as f64) * (pct.clamp(0.0, 100.0) / 100.0)) as u64;
                walker.position_at(offset.min(len.saturating_sub(1)))?
            }
        };
        // Clamp a stale `At`/`Scroll` position after a resize.
        let top = walker.held_back(top, rows)?;
        let page = walker.page(top, rows)?;
        let (line, total_lines) = match &self.index {
            Some(index) => {
                let total = index
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .total_lines();
                let line = if encoding.is_some_and(|e| e != self.detected.encoding) {
                    None
                } else {
                    index::line_of_offset(&mut self.src, pager.enc, index, top.row_start)?
                };
                (line, total)
            }
            None => (None, None),
        };
        Ok(Reply::Text {
            id,
            page,
            encoding: pager.enc,
            line,
            total_lines,
        })
    }

    /// Waits up to a second for the index to reach `line`.
    fn wait_for_line(&mut self, enc: TextEncoding, line: u64) -> std::io::Result<Option<u64>> {
        let Some(index) = self.index.clone() else {
            return Ok(None);
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(offset) = index::offset_of_line(&mut self.src, enc, &index, line)? {
                return Ok(Some(offset));
            }
            let complete = index.lock().unwrap_or_else(|e| e.into_inner()).complete;
            if complete || Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn hex_page(
        &mut self,
        id: u64,
        first_row: u64,
        rows: usize,
        layout: HexLayout,
        highlight: Option<Range<u64>>,
    ) -> std::io::Result<Reply> {
        let row_count = hex::row_count(self.src.len(), layout.width);
        let floor = row_count.saturating_sub(rows as u64);
        let first_row = first_row.min(floor);
        let rows = hex::rows(&mut self.src, layout, first_row, rows, highlight)?;
        Ok(Reply::Hex {
            id,
            rows,
            first_row,
            row_count,
        })
    }

    fn search(
        &mut self,
        query: &str,
        from: u64,
        backward: bool,
        fold_case: bool,
        encoding: Option<TextEncoding>,
    ) -> std::io::Result<Reply> {
        let pager = self.pager(encoding);
        let spec = SearchSpec {
            needle: pager.enc.encode(query),
            fold_case,
            unit: pager.enc.unit(),
            bom: pager.bom,
        };
        if spec.needle.is_empty() {
            return Ok(Reply::SearchMiss);
        }
        self.search_cancel.store(false, Ordering::Relaxed);
        let replies = self.replies.clone();
        let mut last = Instant::now();
        let mut progress = |fraction: f32| {
            if last.elapsed() >= Duration::from_millis(100) {
                last = Instant::now();
                let _ = replies.send(Reply::SearchProgress(fraction));
            }
        };
        let hit = if backward {
            search::search_backward(
                &mut self.src,
                &spec,
                from,
                &self.search_cancel,
                &mut progress,
            )?
        } else {
            search::search_forward(
                &mut self.src,
                &spec,
                from,
                &self.search_cancel,
                &mut progress,
            )?
        };
        Ok(match hit {
            Some(offset) => Reply::SearchHit(offset..offset + spec.needle.len() as u64),
            None => Reply::SearchMiss,
        })
    }

    fn image(&mut self) -> Option<Reply> {
        let unwanted =
            || self.stop.load(Ordering::Relaxed) || !self.image_wanted.load(Ordering::Relaxed);
        if unwanted() {
            return None;
        }
        match &self.image_answer {
            Some(Ok(())) => return None,
            Some(Err(message)) => return Some(Reply::Error(message.clone())),
            None => {}
        }
        let len = self.src.len();
        // Through the file already open, not by its path once more: another
        // file may have taken its place.
        let bytes = match len {
            0..=MAX_IMAGE_BYTES => match read_while_wanted(&mut self.src, &unwanted)? {
                Err(e) if password_need(&self.file, &e).is_some() => {
                    return Some(failed(&self.file, &e));
                }
                read => read.map_err(|e| read_error_text(&e)),
            },
            _ => Err("Image is larger than 256 MiB".to_string()),
        };
        let decoded = match bytes {
            Ok(bytes) if super::image::is_svg(&bytes, self.svg_by_name) => {
                match (self.draw_svg)(&bytes, &unwanted) {
                    // Not an answer, even if the picture is wanted again by
                    // now: then there is a new request for it.
                    Err(Refusal::Cancelled) => return None,
                    drawn => drawn.map_err(|refusal| refusal.message().to_string()),
                }
            }
            Ok(bytes) => super::image::decode_bitmap(bytes),
            Err(message) => Err(message),
        };
        if unwanted() {
            return None;
        }
        let image = decoded.and_then(|picture| {
            let (width, height) = (picture.width, picture.height);
            let buffer = image::ImageBuffer::from_raw(width, height, picture.bgra)
                .ok_or_else(|| "Image buffer mismatch".to_string())?;
            let image = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
            Ok((image, width, height))
        });
        self.image_answer = Some(image.as_ref().map(|_| ()).map_err(String::clone));
        Some(match image {
            Ok((image, width, height)) => Reply::Image {
                image,
                width,
                height,
            },
            Err(message) => Reply::Error(message),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use tokio::sync::mpsc::UnboundedReceiver;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    fn open(rt: &tokio::runtime::Runtime, path: &Path) -> (WorkerHandle, UnboundedReceiver<Reply>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = rt;
        let handle = spawn(ViewFile::Local(path.to_path_buf()), None, tx, true);
        (handle, rx)
    }

    /// The next reply that isn't index progress.
    fn recv(rt: &tokio::runtime::Runtime, rx: &mut UnboundedReceiver<Reply>, secs: u64) -> Reply {
        loop {
            let reply = rt
                .block_on(async {
                    tokio::time::timeout(Duration::from_secs(secs), rx.recv()).await
                })
                .expect("a reply within the deadline")
                .expect("worker alive");
            match reply {
                Reply::IndexProgress { .. } | Reply::SearchProgress(_) => continue,
                other => return other,
            }
        }
    }

    fn text_rows(reply: Reply) -> Vec<String> {
        match reply {
            Reply::Text { page, .. } => page.rows.into_iter().map(|r| r.text).collect(),
            Reply::Error(e) => panic!("worker error: {e}"),
            _ => panic!("expected a text page"),
        }
    }

    fn page(anchor: Anchor, rows: usize, cols: Option<usize>) -> Request {
        Request::TextPage {
            id: 0,
            anchor,
            rows,
            cols,
            encoding: None,
            highlight: None,
        }
    }

    /// A file under `/dev/shm`, removed on drop (also on panic).
    struct ShmFile(PathBuf);

    impl ShmFile {
        fn create(name: &str) -> Option<(Self, std::fs::File)> {
            let dir = Path::new("/dev/shm");
            if !dir.is_dir() {
                return None;
            }
            let path = dir.join(format!("duet-viewer-{}-{name}", std::process::id()));
            let file = std::fs::File::create(&path).ok()?;
            Some((Self(path), file))
        }
    }

    impl Drop for ShmFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// A check that has no memory is no word about the file or the password.
    #[test]
    fn a_check_without_memory_says_so() {
        let file = ViewFile::Local("/a".into());
        let said = |err| match verdict(&file, Err(err)) {
            Reply::Unproven(why) => why,
            _ => panic!("no word about the check"),
        };
        let vfs = duet_types::VfsError::new(duet_types::ErrorKind::Memory, "all in use");
        assert_eq!(said(std::io::Error::other(vfs)), Some(Unproven::NoMemory));
        let own = std::io::ErrorKind::OutOfMemory.into();
        assert_eq!(said(own), Some(Unproven::NoMemory));
        let other = std::io::ErrorKind::InvalidData.into();
        assert_eq!(said(other), Some(Unproven::Unread));
    }

    #[test]
    fn how_far_a_password_is_checked() {
        let of = Unproven::of;
        for (quick_view, is_counted) in [(false, false), (false, true), (true, false)] {
            assert_eq!(of(PROOF, quick_view, is_counted), None);
        }
        assert_eq!(of(PROOF + 1, false, false), Some(Unproven::Checking));
        assert_eq!(of(PROOF + 1, true, false), Some(Unproven::QuickView));
        assert_eq!(of(MOST_CHECKED, false, false), Some(Unproven::Checking));
        assert_eq!(of(MOST_CHECKED + 1, false, false), Some(Unproven::TooBig));
        // Read to its end in any case.
        assert_eq!(of(u64::MAX, false, true), Some(Unproven::Checking));
    }

    #[test]
    fn opens_pages_searches_and_decodes_images() {
        let rt = runtime();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.txt");
        let body: String = (1..=200).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&path, &body).unwrap();
        let (handle, mut rx) = open(&rt, &path);
        match recv(&rt, &mut rx, 5) {
            Reply::Opened { len, detected, .. } => {
                assert_eq!(len, body.len() as u64);
                assert_eq!(detected.encoding.name(), "UTF-8");
                assert!(!detected.binary);
            }
            _ => panic!("expected Opened first"),
        }
        handle.send(page(Anchor::Start, 10, None));
        let rows = text_rows(recv(&rt, &mut rx, 5));
        assert_eq!(rows.len(), 10);
        assert_eq!((rows[0].as_str(), rows[9].as_str()), ("line 1", "line 10"));
        handle.send(page(Anchor::End, 10, None));
        let rows = text_rows(recv(&rt, &mut rx, 5));
        assert_eq!(
            (rows[0].as_str(), rows[9].as_str()),
            ("line 191", "line 200")
        );
        let top = Position {
            row_start: 0,
            piece: 0,
        };
        handle.send(page(
            Anchor::Scroll {
                from: top,
                delta: 5,
            },
            10,
            None,
        ));
        assert_eq!(text_rows(recv(&rt, &mut rx, 5))[0], "line 6");
        handle.send(page(Anchor::Line(49), 10, None));
        match recv(&rt, &mut rx, 5) {
            Reply::Text { page, line, .. } => {
                assert_eq!(page.rows[0].text, "line 50");
                assert_eq!(line, Some(49), "the index resolves the top row's line");
            }
            _ => panic!("expected a text page"),
        }
        handle.send(page(Anchor::Percent(50.0), 10, None));
        let rows = text_rows(recv(&rt, &mut rx, 5));
        assert!(rows[0].starts_with("line 1"), "{rows:?}");
        // Wrapped at 4 columns, "line 1" is two pieces.
        handle.send(page(Anchor::Start, 3, Some(4)));
        assert_eq!(text_rows(recv(&rt, &mut rx, 5)), ["line", " 1", "line"]);

        handle.send(Request::HexPage {
            id: 0,
            first_row: 0,
            rows: 2,
            layout: HexLayout {
                width: 16,
                decimal: false,
                chars_only: false,
            },
            highlight: None,
        });
        match recv(&rt, &mut rx, 5) {
            Reply::Hex {
                rows,
                first_row,
                row_count,
                ..
            } => {
                assert_eq!(first_row, 0);
                assert_eq!(row_count, (body.len() as u64).div_ceil(16));
                assert!(
                    rows[0].text.starts_with("00000000  6C 69 6E 65 20 31 0A"),
                    "{}",
                    rows[0].text
                );
            }
            _ => panic!("expected a hex page"),
        }

        let needle_at = body.find("line 150\n").unwrap() as u64;
        handle.send(Request::Search {
            query: "LINE 150".to_string(),
            from: 0,
            backward: false,
            fold_case: true,
            encoding: None,
        });
        match recv(&rt, &mut rx, 5) {
            Reply::SearchHit(range) => assert_eq!(range, needle_at..needle_at + 8),
            _ => panic!("expected a hit"),
        }
        handle.send(Request::Search {
            query: "line 150".to_string(),
            from: needle_at,
            backward: true,
            fold_case: false,
            encoding: None,
        });
        assert!(matches!(recv(&rt, &mut rx, 5), Reply::SearchMiss));
        handle.send(Request::Image);
        assert!(matches!(recv(&rt, &mut rx, 5), Reply::Error(_)));
        drop(handle);

        // A real PNG decodes to a RenderImage of its size.
        let png = dir.path().join("p.png");
        let mut buffer = image::RgbaImage::new(3, 2);
        buffer.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        buffer.save(&png).unwrap();
        let (handle, mut rx) = open(&rt, &png);
        match recv(&rt, &mut rx, 5) {
            Reply::Opened { mime, .. } => assert_eq!(mime, Some("image/png")),
            _ => panic!("expected Opened"),
        }
        handle.send(Request::Image);
        match recv(&rt, &mut rx, 5) {
            Reply::Image { width, height, .. } => assert_eq!((width, height), (3, 2)),
            Reply::Error(e) => panic!("{e}"),
            _ => panic!("expected an image"),
        }
    }

    /// Also if the thread that checks the password panics, it is said that it
    /// isn't confirmed; not if it was told to end, or said more itself.
    #[test]
    fn a_check_that_ends_without_a_verdict_is_said() {
        // Also of a file without a password, whose lines were counted.
        let cases = [(false, false), (true, false), (false, true)];
        for (n, (is_stopped, has_verdict)) in cases.into_iter().cycle().take(6).enumerate() {
            let is_checked = n < 3;
            let otherwise = match is_checked {
                true => Reply::Unproven(Some(Unproven::Unread)),
                false => Reply::Unread("why".to_string()),
            };
            let (replies, mut said) = tokio::sync::mpsc::unbounded_channel();
            let state = Arc::new(RestState::default());
            let ending = Ending {
                state: state.clone(),
                otherwise: Some((replies, otherwise)),
            };
            state.stopped.store(is_stopped, Ordering::Relaxed);
            let thread = std::thread::spawn(move || {
                let mut ending = ending;
                if has_verdict {
                    ending.otherwise = None;
                }
                panic!("as a decoder with a mistake in it");
            });
            assert!(thread.join().is_err());
            assert!(state.ended.load(Ordering::Relaxed));
            let is_said = match said.try_recv() {
                Ok(Reply::Unproven(Some(Unproven::Unread))) => is_checked,
                Ok(Reply::Unread(why)) => !is_checked && why == "why",
                _ => false,
            };
            assert_eq!(is_said, !is_stopped && !has_verdict);
        }
    }

    /// An SVG naming a FIFO nobody writes to must not hang the viewer.
    #[test]
    fn an_svg_naming_a_fifo_does_not_hang() {
        let rt = runtime();
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.svg");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        let path = dir.path().join("a.svg");
        std::fs::write(
            &path,
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'>\
                 <image href='{}' width='8' height='8'/></svg>",
                fifo.display()
            ),
        )
        .unwrap();
        let (handle, mut rx) = open(&rt, &path);
        assert!(matches!(recv(&rt, &mut rx, 10), Reply::Opened { .. }));
        handle.send(Request::Image);
        assert!(matches!(recv(&rt, &mut rx, 10), Reply::Image { .. }));
    }

    /// Plain nesting, near the most `usvg` allows, does not run out of stack.
    #[test]
    fn a_deeply_nested_svg_does_not_overflow_the_stack() {
        let rt = runtime();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.svg");
        let depth = 1000;
        std::fs::write(
            &path,
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='300'>{}\
                 <rect width='8' height='8'/>{}</svg>",
                "<g opacity='0.9'>".repeat(depth),
                "</g>".repeat(depth)
            ),
        )
        .unwrap();
        let (handle, mut rx) = open(&rt, &path);
        assert!(matches!(recv(&rt, &mut rx, 10), Reply::Opened { .. }));
        handle.send(Request::Image);
        assert!(matches!(recv(&rt, &mut rx, 60), Reply::Image { .. }));
    }

    /// A viewer drawing something that never finishes, and its file.
    fn drawing_without_end(
        rt: &tokio::runtime::Runtime,
    ) -> (tempfile::TempDir, WorkerHandle, UnboundedReceiver<Reply>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.svg");
        std::fs::write(&path, crate::svg_helper::tests::endless()).unwrap();
        let (handle, mut rx) = open(rt, &path);
        assert!(matches!(recv(rt, &mut rx, 10), Reply::Opened { .. }));
        handle.send(Request::Image);
        // As the view does when its size changes.
        handle.send(Request::Image);
        wait_for_children(handle.thread, 1);
        (dir, handle, rx)
    }

    fn wait_for_children(thread: Option<std::thread::ThreadId>, count: usize) {
        let started = Instant::now();
        while crate::svg_helper::tests::children_of(thread.unwrap()).len() != count {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "not {count} helper processes"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Closing the viewer, and moving on to another file, drop the handle.
    #[test]
    fn closing_the_viewer_ends_a_drawing_and_leaves_no_zombie() {
        let rt = runtime();
        let (_dir, handle, _rx) = drawing_without_end(&rt);
        let thread = handle.thread;
        drop(handle);
        wait_for_children(thread, 0);
    }

    #[test]
    fn leaving_image_mode_ends_a_drawing_that_can_be_asked_for_again() {
        let rt = runtime();
        let (_dir, handle, mut rx) = drawing_without_end(&rt);
        let started = Instant::now();
        handle.send(page(Anchor::Start, 40, None));
        text_rows(recv(&rt, &mut rx, 10));
        assert!(started.elapsed() < Duration::from_secs(5), "text waited");
        wait_for_children(handle.thread, 0);
        handle.send(Request::Image);
        wait_for_children(handle.thread, 1);
    }

    /// Text mode while a picture of many chunks is being read.
    #[test]
    fn reading_a_picture_stops_when_it_is_no_longer_wanted() {
        struct Slow<'a> {
            reads: &'a std::cell::Cell<u64>,
            len: u64,
        }
        impl ByteSource for Slow<'_> {
            fn len(&self) -> u64 {
                self.len
            }
            fn read(&mut self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
                self.reads.set(self.reads.get() + 1);
                let left = self.len.saturating_sub(offset);
                Ok(vec![7; left.min(len as u64) as usize])
            }
        }
        let reads = std::cell::Cell::new(0);
        let len = 100 * CHUNK + 3;
        let mut src = Slow { reads: &reads, len };
        assert!(read_while_wanted(&mut src, &|| reads.get() == 3).is_none());
        assert_eq!(reads.get(), 3);
        let all = read_while_wanted(&mut src, &|| false).unwrap().unwrap();
        assert_eq!(all, vec![7; len as usize]);
    }

    /// A worker without its thread, on a file with an SVG.
    fn svg_worker(dir: &Path, draw_svg: DrawSvg) -> Worker {
        let path = dir.join("a.svg");
        std::fs::write(&path, crate::svg_helper::tests::svg(8, "")).unwrap();
        Worker {
            svg_by_name: true,
            src: FileSource::open(
                &ViewFile::Local(path.clone()),
                &tokio::sync::watch::channel(()).1,
                None,
            )
            .unwrap(),
            file: ViewFile::Local(path),
            detected: text::detect(b""),
            is_checked: false,
            index: None,
            replies: tokio::sync::mpsc::unbounded_channel().0,
            first_wanted_page: tokio::sync::watch::channel(0).1,
            search_cancel: Arc::default(),
            stop: Arc::default(),
            image_wanted: Arc::new(AtomicBool::new(true)),
            image_answer: None,
            draw_svg,
        }
    }

    /// Text mode and back while the child is being killed.
    #[test]
    fn a_drawing_broken_off_and_wanted_again_is_drawn_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut worker = svg_worker(dir.path(), Box::new(crate::svg_helper::draw));
        let wanted = worker.image_wanted.clone();
        worker.draw_svg = Box::new(move |_, cancelled| {
            wanted.store(false, Ordering::Relaxed);
            assert!(cancelled());
            // It stops here, and before anyone hears of it:
            wanted.store(true, Ordering::Relaxed);
            Err(Refusal::Cancelled)
        });
        assert!(worker.image().is_none());
        worker.draw_svg = Box::new(crate::svg_helper::draw);
        assert!(matches!(worker.image(), Some(Reply::Image { .. })));
    }

    #[test]
    fn a_helper_that_does_not_start_is_answered_with_a_message() {
        let dir = tempfile::tempdir().unwrap();
        let missing = crate::svg_helper::tests::draw_without_a_helper;
        let mut worker = svg_worker(dir.path(), Box::new(missing));
        let Some(Reply::Error(message)) = worker.image() else {
            panic!("expected a message");
        };
        assert_eq!(message, "This image can't be shown.");
    }

    #[test]
    fn a_picture_that_cannot_be_drawn_is_tried_once_and_says_why() {
        let rt = runtime();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.svg");
        std::fs::write(&path, "<svg").unwrap();
        let (handle, mut rx) = open(&rt, &path);
        assert!(matches!(recv(&rt, &mut rx, 10), Reply::Opened { .. }));
        for _ in 0..2 {
            handle.send(Request::Image);
            let Reply::Error(message) = recv(&rt, &mut rx, 10) else {
                panic!("expected a message");
            };
            assert_eq!(message, "This image can't be shown. It is not a valid SVG.");
        }
    }

    /// T-5.3.6 AC: "A 5 GB log opens in <= 300 ms and scrolls to the end
    /// instantly." A sparse file on tmpfs: real lines at both ends, a
    /// hole in the middle, so the test costs no disk and no RAM.
    #[test]
    fn five_gb_log_opens_and_reaches_the_end_within_the_budget() {
        const SIZE: u64 = 5 << 30;
        let Some((shm, mut file)) = ShmFile::create("5g.log") else {
            eprintln!("no /dev/shm; skipping");
            return;
        };
        let head: String = (1..=1000).map(|i| format!("start {i}\n")).collect();
        let tail: String = (1..=1000).map(|i| format!("tail {i}\n")).collect();
        if file.write_all(head.as_bytes()).is_err()
            || file.set_len(SIZE).is_err()
            || file
                .seek(SeekFrom::Start(SIZE - tail.len() as u64))
                .is_err()
            || file.write_all(tail.as_bytes()).is_err()
            || file.sync_all().is_err()
        {
            eprintln!("/dev/shm can't hold a sparse 5 GB file here; skipping");
            return;
        }
        drop(file);

        let rt = runtime();
        let started = Instant::now();
        let (handle, mut rx) = open(&rt, &shm.0);
        match recv(&rt, &mut rx, 10) {
            Reply::Opened { len, .. } => assert_eq!(len, SIZE),
            _ => panic!("expected Opened"),
        }
        handle.send(page(Anchor::Start, 40, None));
        let rows = text_rows(recv(&rt, &mut rx, 10));
        let opened_in = started.elapsed();
        assert_eq!(rows[0], "start 1");

        let end_started = Instant::now();
        handle.send(page(Anchor::End, 40, None));
        let rows = text_rows(recv(&rt, &mut rx, 10));
        let end_in = end_started.elapsed();
        assert_eq!(rows.last().map(String::as_str), Some("tail 1000"));
        assert_eq!(rows[0], "tail 961");

        let mid_started = Instant::now();
        handle.send(page(Anchor::Percent(50.0), 40, None));
        let rows = text_rows(recv(&rt, &mut rx, 10));
        let mid_in = mid_started.elapsed();
        assert_eq!(rows.len(), 40);
        assert!(
            rows[0].chars().all(|c| c == '\u{2400}'),
            "the hole shows as NULs"
        );
        assert_eq!(rows[0].chars().count(), 4096, "a 4 KiB chop per row");

        eprintln!("5 GB: first page {opened_in:?}, End {end_in:?}, 50% {mid_in:?} (debug build)");
        let budget = Duration::from_millis(300);
        assert!(opened_in <= budget, "first page took {opened_in:?}");
        assert!(end_in <= budget, "End took {end_in:?}");
        assert!(mid_in <= budget, "50% took {mid_in:?}");
    }

    /// T-5.3.6 AC: "a minified 200 MB single-line JSON does not hang".
    #[test]
    fn a_200_mb_single_line_json_pages_wraps_and_searches() {
        const SIZE: usize = 200 << 20;
        let Some((shm, mut file)) = ShmFile::create("200m.json") else {
            eprintln!("no /dev/shm; skipping");
            return;
        };
        let unit = br#"{"key":"value","n":123456},"#;
        let mut block = Vec::with_capacity(1 << 20);
        while block.len() + unit.len() <= 1 << 20 {
            block.extend_from_slice(unit);
        }
        let mut written = 0usize;
        let needle_block = 199;
        let mut block_ix = 0;
        let mut needle_at = 0u64;
        let mut ok = true;
        while written < SIZE {
            let mut chunk = block.clone();
            if block_ix == needle_block {
                needle_at = written as u64 + 1000;
                chunk[1000..1006].copy_from_slice(b"NEEDLE");
            }
            if file.write_all(&chunk).is_err() {
                ok = false;
                break;
            }
            written += chunk.len();
            block_ix += 1;
        }
        if !ok || file.sync_all().is_err() {
            eprintln!("/dev/shm can't hold 200 MB here; skipping");
            return;
        }
        drop(file);

        let rt = runtime();
        let started = Instant::now();
        let (handle, mut rx) = open(&rt, &shm.0);
        let len = match recv(&rt, &mut rx, 10) {
            Reply::Opened { len, .. } => len,
            _ => panic!("expected Opened"),
        };
        handle.send(page(Anchor::Start, 30, None));
        let rows = text_rows(recv(&rt, &mut rx, 10));
        let opened_in = started.elapsed();
        assert_eq!(rows.len(), 30);
        assert_eq!(rows[0].len(), 4096, "the line is chopped into 4 KiB rows");

        let end_started = Instant::now();
        handle.send(page(Anchor::End, 30, None));
        let rows = text_rows(recv(&rt, &mut rx, 10));
        let end_in = end_started.elapsed();
        assert_eq!(rows.len(), 30);
        assert!(rows.last().unwrap().ends_with("},"));

        // Wrapped at 100 columns the same rows become 41 pieces each.
        handle.send(page(Anchor::End, 30, Some(100)));
        let rows = text_rows(recv(&rt, &mut rx, 10));
        assert_eq!(rows.len(), 30);
        assert!(rows.iter().all(|r| r.chars().count() <= 100));

        let search_started = Instant::now();
        handle.send(Request::Search {
            query: "NEEDLE".to_string(),
            from: 0,
            backward: false,
            fold_case: false,
            encoding: None,
        });
        let hit = match recv(&rt, &mut rx, 60) {
            Reply::SearchHit(range) => range,
            Reply::SearchMiss => panic!("the needle is there"),
            _ => panic!("expected a search result"),
        };
        let search_in = search_started.elapsed();
        assert_eq!(hit.start, needle_at);
        handle.send(Request::TextPage {
            id: 0,
            anchor: Anchor::Offset(hit.start),
            rows: 30,
            cols: None,
            encoding: None,
            highlight: Some(hit.clone()),
        });
        match recv(&rt, &mut rx, 10) {
            Reply::Text { page, .. } => {
                let row = &page.rows[0];
                let hl = row.highlight.clone().expect("the hit row is highlighted");
                assert_eq!(&row.text[hl], "NEEDLE");
            }
            _ => panic!("expected a text page"),
        }
        eprintln!(
            "200 MB: first page {opened_in:?}, End {end_in:?}, search {search_in:?} (debug build), len {len}"
        );
        assert!(
            opened_in <= Duration::from_millis(300),
            "first page took {opened_in:?}"
        );
        assert!(end_in <= Duration::from_millis(300), "End took {end_in:?}");
    }
}
