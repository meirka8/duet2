//! Where a panel is: a folder on disk, or a place no system call can reach.
//!
//! [`PanelLocation`] is what a tab shows, what its history holds and what a
//! locked tab goes back to. A folder on disk is a `PathBuf`, byte for byte
//! (a `VPath` is a `String` and would lose a name that is not UTF-8). A
//! place inside an archive is a [`VPath`], and deliberately never a path:
//! its inner path may spell that of a real file (`/etc/hosts` inside
//! `a.zip`), so a `Path` made from it would act on the wrong file.
//!
//! [`PanelLocation::local_dir`] is the only way to a `Path`. An action that
//! needs one asks [`require_local`] (from the workspace,
//! `Workspace::require_local`), which says why not and returns `None`
//! inside an archive.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use duet_types::{MountId, VPath};
use duet_vfs::local::local_path;
use duet_widgets::layout::WindowExt as _;
use duet_widgets::toast;
use gpui::{App, Window};

/// What a panel shows -- see the module documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PanelLocation {
    /// A folder of the local filesystem.
    Local(PathBuf),
    /// A folder inside an archive. Its mount is never the local
    /// filesystem's own; that is what [`Self::Local`] is for.
    Virtual(VPath),
}

impl From<&Path> for PanelLocation {
    fn from(dir: &Path) -> Self {
        PanelLocation::Local(dir.to_path_buf())
    }
}

impl From<PathBuf> for PanelLocation {
    fn from(dir: PathBuf) -> Self {
        PanelLocation::Local(dir)
    }
}

/// A virtual location equals no path, whatever its inner path spells.
impl PartialEq<Path> for PanelLocation {
    fn eq(&self, other: &Path) -> bool {
        self.local_dir() == Some(other)
    }
}

impl PartialEq<PathBuf> for PanelLocation {
    fn eq(&self, other: &PathBuf) -> bool {
        *self == *other.as_path()
    }
}

impl PanelLocation {
    /// The folder on disk, or `None` inside an archive. The only way from
    /// a location to a `Path`.
    pub(crate) fn local_dir(&self) -> Option<&Path> {
        match self {
            PanelLocation::Local(dir) => Some(dir),
            PanelLocation::Virtual(_) => None,
        }
    }

    pub(crate) fn is_virtual(&self) -> bool {
        matches!(self, PanelLocation::Virtual(_))
    }

    /// The entry `name` here. `name` may be a relative path of several
    /// components, as search results and a branch view name their entries.
    /// `None` when it does not name anything below a virtual location:
    /// `..` is refused there, since an archive's member names are not to
    /// be trusted.
    pub(crate) fn join(&self, name: &str) -> Option<PanelLocation> {
        match self {
            PanelLocation::Local(dir) => Some(PanelLocation::Local(dir.join(name))),
            PanelLocation::Virtual(at) => {
                let mut at = at.clone();
                for component in name.split('/') {
                    if component == ".." {
                        return None;
                    }
                    at = at.join(component).ok()?;
                }
                Some(PanelLocation::Virtual(at))
            }
        }
    }

    /// One level up; `None` at `/` and at the root of an archive.
    pub(crate) fn parent(&self) -> Option<PanelLocation> {
        match self {
            PanelLocation::Local(dir) => dir
                .parent()
                .map(|parent| PanelLocation::Local(parent.to_path_buf())),
            PanelLocation::Virtual(at) => at.parent().map(PanelLocation::Virtual),
        }
    }

    /// Where `..` leads and the entry to put the cursor on there: one level
    /// up, and from the root of an archive out of it, to the folder that
    /// holds the archive. `None` at `/`.
    pub(crate) fn up(&self) -> Option<(PanelLocation, Option<String>)> {
        if let Some(parent) = self.parent() {
            return Some((parent, self.entry_key()));
        }
        let PanelLocation::Virtual(at) = self else {
            return None;
        };
        let container = at.mount().parent()?;
        let name = container.inner().file_name().map(str::to_string);
        let folder = container.parent()?;
        Some(match local_path(&folder) {
            Ok(dir) => (PanelLocation::Local(dir), name),
            Err(_) => (PanelLocation::Virtual(folder), name),
        })
    }

    /// The entry of `ancestor` on the way to this place, a folder or an
    /// archive; `None` if this place is not somewhere below it.
    pub(crate) fn child_towards(&self, ancestor: &PanelLocation) -> Option<String> {
        let mut here = self.clone();
        loop {
            let (up, name) = here.up()?;
            if up == *ancestor {
                return name;
            }
            here = up;
        }
    }

    /// The file on disk this place is in: the (outermost) archive. `None`
    /// for a folder on disk and on a remote machine.
    pub(crate) fn container_on_disk(&self) -> Option<PathBuf> {
        match self {
            PanelLocation::Local(_) => None,
            PanelLocation::Virtual(at) => container_on_disk(at),
        }
    }

    /// Where this place, or its entry `cursor`, is in the (outermost)
    /// archive, from the archive's name on: `a.zip/docs/x`. `None` for the
    /// archive itself and outside of one.
    pub(crate) fn inside_archive(&self, cursor: Option<&str>) -> Option<String> {
        let archive = self.container_on_disk()?;
        let folder = archive.parent()?.to_str()?.trim_end_matches('/');
        let mut path = self.path_text();
        if let Some(cursor) = cursor {
            path = format!("{}/{cursor}", path.trim_end_matches('/'));
        }
        let inside = path.strip_prefix(folder)?.trim_start_matches('/');
        inside.contains('/').then(|| inside.to_string())
    }

    /// The name of the (outermost) archive this place is in.
    pub(crate) fn archive_name(&self) -> Option<String> {
        let archive = self.container_on_disk()?;
        Some(archive.file_name()?.to_string_lossy().into_owned())
    }

    /// The folder on disk whose drive this place is on. Only to find the
    /// drive or to watch: an action on files must ask [`Self::local_dir`].
    pub(crate) fn folder_on_disk(&self) -> Option<PathBuf> {
        match self {
            PanelLocation::Local(dir) => Some(dir.clone()),
            PanelLocation::Virtual(at) => container_on_disk(at)?.parent().map(Path::to_path_buf),
        }
    }

    /// The last component as the listing one level up names it, unescaped.
    /// `None` at `/` and at the root of an archive.
    pub(crate) fn file_name(&self) -> Option<Cow<'_, str>> {
        match self {
            PanelLocation::Local(dir) => dir.file_name().map(|name| name.to_string_lossy()),
            PanelLocation::Virtual(at) => at.inner().file_name().map(Cow::Borrowed),
        }
    }

    /// What the listing one level up finds it by ([`crate::entry_key`]).
    pub(crate) fn entry_key(&self) -> Option<String> {
        match self {
            PanelLocation::Local(dir) => dir.file_name().map(crate::entry_key::os_key),
            PanelLocation::Virtual(_) => self.file_name().map(Cow::into_owned),
        }
    }

    /// Whether the location is a folder on disk whose path is not valid
    /// UTF-8: its text is not its path, and may be another folder's.
    pub(crate) fn is_lossy(&self) -> bool {
        self.local_dir().is_some_and(|dir| dir.to_str().is_none())
    }

    /// For a folder that [`Self::is_lossy`]: the last one on the way to it that
    /// is not, and the entry there that leads on.
    pub(crate) fn up_to_valid(&self) -> Option<(PanelLocation, String)> {
        let dir = self.local_dir().filter(|_| self.is_lossy())?;
        let broken = dir
            .components()
            .position(|part| part.as_os_str().to_str().is_none())?;
        let above: PathBuf = dir.components().take(broken).collect();
        let name = dir.components().nth(broken)?;
        Some((above.into(), crate::entry_key::os_key(name.as_os_str())))
    }

    /// `path`, typed or changed by the user where [`Self::path_text`] was
    /// shown to them: as far as it names this folder or one above it, it is
    /// about that one and not a look-alike.
    pub(crate) fn as_meant(&self, path: PathBuf) -> PathBuf {
        let Some(dir) = self.local_dir().filter(|_| self.is_lossy()) else {
            return path;
        };
        let mut meant = PathBuf::new();
        let mut rest = path.components().peekable();
        for here in dir.components() {
            let shown = here.as_os_str().to_string_lossy();
            let same = rest.next_if(|typed| typed.as_os_str().to_string_lossy() == shown);
            if same.is_none() {
                break;
            }
            meant.push(here);
        }
        meant.extend(rest);
        meant
    }

    /// The location as text to copy or edit: `/home/u/a.zip/docs` inside
    /// an archive. Not for display there ([`Self::display_text`]).
    pub(crate) fn path_text(&self) -> String {
        match self {
            PanelLocation::Local(dir) => dir.to_string_lossy().into_owned(),
            PanelLocation::Virtual(at) => virtual_text(at),
        }
    }

    /// What a relative path typed here is relative to. Inside an archive it
    /// leads through the archive's file, so it names nothing a system call
    /// could find: only `crate::archives` can follow it.
    pub(crate) fn typed_base(&self) -> PathBuf {
        match self {
            PanelLocation::Local(dir) => dir.clone(),
            PanelLocation::Virtual(at) => PathBuf::from(virtual_text(at)),
        }
    }

    /// The location as text to show. Inside an archive, whose names come
    /// from whoever made it, control and bidirectional characters are
    /// escaped ([`escape_for_display`]); a folder on disk is shown as it
    /// always was.
    pub(crate) fn display_text(&self) -> String {
        match self {
            PanelLocation::Local(dir) => dir.display().to_string(),
            PanelLocation::Virtual(at) => escape_for_display(&virtual_text(at)).into_owned(),
        }
    }

    /// A short name to show, for a tab: the last component (the archive's
    /// own name at its root), or the whole location when there is none.
    /// Escaped ([`escape_for_display`]), on disk too: it is drawn as one line.
    pub(crate) fn label(&self) -> String {
        let name = match self {
            PanelLocation::Local(_) => self
                .file_name()
                .map(|name| escape_for_display(&name).into_owned()),
            PanelLocation::Virtual(at) => at
                .inner()
                .file_name()
                .or_else(|| at.mount().parent().and_then(|c| c.inner().file_name()))
                .map(|name| escape_for_display(name).into_owned()),
        };
        name.unwrap_or_else(|| self.display_text())
    }

    /// What `session.json` remembers for a tab here with the cursor on
    /// `cursor`: its format holds folders on disk only, so a tab inside an
    /// archive is remembered at the folder holding the (outermost) archive,
    /// with the cursor on it. Only for the session: an action must refuse
    /// instead ([`require_local`]).
    pub(crate) fn session_place(self, cursor: Option<String>) -> (PathBuf, Option<String>) {
        let at = match self {
            PanelLocation::Local(dir) => return (dir, cursor),
            PanelLocation::Virtual(at) => at,
        };
        let Some(archive) = container_on_disk(&at) else {
            // On a remote machine: nothing on disk to come back to.
            return (PathBuf::from("/"), None);
        };
        let name = archive
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        match archive.parent() {
            Some(folder) => (folder.to_path_buf(), name),
            None => (archive, None),
        }
    }

    /// The breadcrumb for this location: each segment's label, ready to
    /// show, and where clicking it goes.
    pub(crate) fn segments(&self) -> Vec<(String, PanelLocation)> {
        match self {
            PanelLocation::Local(dir) => local_segments(dir),
            PanelLocation::Virtual(at) => virtual_segments(at),
        }
    }
}

fn local_segments(dir: &Path) -> Vec<(String, PanelLocation)> {
    use std::path::Component;
    let mut segments = Vec::new();
    let mut so_far = PathBuf::new();
    for component in dir.components() {
        let label = match component {
            Component::RootDir => "/".to_string(),
            Component::Normal(name) => escape_for_display(&name.to_string_lossy()).into_owned(),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => continue,
        };
        so_far.push(component);
        segments.push((label, PanelLocation::Local(so_far.clone())));
    }
    segments
}

/// The archive's own segments, its last one leading to the archive's root
/// (not to the archive file, which is no folder), then one per folder
/// inside it.
fn virtual_segments(at: &VPath) -> Vec<(String, PanelLocation)> {
    let mut up = Vec::new();
    let mut here = at.clone();
    while let Some(parent) = here.parent() {
        let label = here
            .inner()
            .file_name()
            .map(|name| escape_for_display(name).into_owned())
            .unwrap_or_default();
        up.push((label, PanelLocation::Virtual(here)));
        here = parent;
    }
    let mut segments = match here.mount().parent() {
        Some(container) => match local_path(container) {
            Ok(archive) => local_segments(&archive),
            Err(_) => virtual_segments(container),
        },
        None => vec![(
            escape_for_display(&here.to_string()).into_owned(),
            PanelLocation::Virtual(here.clone()),
        )],
    };
    if here.mount().is_nested()
        && let Some(last) = segments.last_mut()
    {
        last.1 = PanelLocation::Virtual(here);
    }
    segments.extend(up.into_iter().rev());
    segments
}

/// The file on disk `at` is in, however many archives deep; `None` when
/// that is not on this machine.
pub(crate) fn container_on_disk(at: &VPath) -> Option<PathBuf> {
    let mut container = at.mount().parent()?;
    while let Some(outer) = container.mount().parent() {
        container = outer;
    }
    local_path(container).ok()
}

/// `at` as a list or a sentence shows it: the plain path on disk, and in an
/// archive the way there through the archive's file. Names come from strangers:
/// see [`escape_for_display`].
pub(crate) fn shown_path(at: &VPath) -> String {
    escape_for_display(&virtual_text(at)).into_owned()
}

/// `/home/u/a.zip/docs` for `docs` inside `/home/u/a.zip`; the URI for a
/// place that is not on this machine.
fn virtual_text(at: &VPath) -> String {
    let Some(container) = at.mount().parent() else {
        return if *at.mount() == MountId::local() {
            at.inner().as_str().to_string()
        } else {
            at.to_string()
        };
    };
    let mut text = virtual_text(container);
    if !at.inner().is_root() {
        text.push_str(at.inner().as_str());
    }
    text
}

/// `text` with every character that shows as nothing, or that changes how
/// others show, written out (`[U+000A]`, `[U+200B]`), and a space at either
/// end (`[U+0020]`), so that a hostile name can neither break the line nor
/// display as a different one. A name that has such a text in it for real
/// shows with its bracket written out (`[U+005B]U+0020]`). Joiners and
/// variation selectors stay where a script or an emoji needs them
/// ([`is_hidden`]).
///
/// Text without any of this, nearly all there is, comes back as it is.
pub(crate) fn escape_for_display(text: &str) -> Cow<'_, str> {
    write_out(text, false)
}

/// [`escape_for_display`] for a question about a file, where two names must
/// not look alike: every space that is not the ordinary one (no-break, em,
/// ideographic) is written out too, wherever it is.
pub(crate) fn escape_to_tell_apart(text: &str) -> Cow<'_, str> {
    write_out(text, true)
}

fn write_out(text: &str, spaces: bool) -> Cow<'_, str> {
    // Every one of them is a control byte, DEL, `[`, or begins with one of
    // these: 0xC2 (U+0080..), 0xCD (U+034F), 0xD8 (U+061C), 0xE1 (U+115F..),
    // 0xE2 (U+2000..), 0xE3 (U+3164), 0xEF (U+FE00..), 0xF0 (U+1D173..),
    // 0xF3 (U+E0000..).
    let suspect = |b: u8| {
        b < 0x20
            || matches!(
                b,
                0x7f | b'[' | 0xc2 | 0xcd | 0xd8 | 0xe1 | 0xe2 | 0xe3 | 0xef | 0xf0 | 0xf3
            )
    };
    let at_an_end = text.starts_with(char::is_whitespace) || text.ends_with(char::is_whitespace);
    if !at_an_end && !text.bytes().any(suspect) {
        return Cow::Borrowed(text);
    }
    let first = text.len() - text.trim_start().len();
    let last = text.trim_end().len();
    let mut out = String::new();
    // Up to where `out` has `text`.
    let mut done = 0;
    let mut before = None;
    for (at, c) in text.char_indices() {
        let end = at + c.len_utf8();
        if at < first
            || at >= last
            || c == '[' && written_out(&text[at..]).is_some()
            || spaces && c != ' ' && c.is_whitespace()
            || is_hidden(c, before, text[end..].chars().next())
        {
            out.push_str(&text[done..at]);
            out.push_str(&format!("[U+{:04X}]", u32::from(c)));
            done = end;
        }
        if c != '\u{fe0f}' {
            before = Some(c);
        }
    }
    if done == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[done..]);
    Cow::Owned(out)
}

/// How long the character is that `text` begins with as
/// [`escape_for_display`] writes it out, if it does.
fn written_out(text: &str) -> Option<usize> {
    let digits = text.strip_prefix("[U+")?;
    let count = digits.bytes().take_while(u8::is_ascii_hexdigit).count();
    ((4..=6).contains(&count) && digits[count..].starts_with(']'))
        .then_some("[U+".len() + count + 1)
}

/// A name as a dialog's title says it, and the whole of it when that is
/// not what the title shows: two names that differ in the middle must not
/// look alike where one of them is about to be deleted.
pub(crate) fn name_for_title(name: &str) -> (String, Option<String>) {
    /// About two lines of the dialog.
    const NAME: usize = 56;
    let whole = escape_to_tell_apart(name);
    match shorten_middle(&whole, NAME) {
        Cow::Borrowed(_) => (whole.into_owned(), None),
        Cow::Owned(short) => (short, Some(whole.into_owned())),
    }
}

/// `text`, a name as [`escape_for_display`] has it in a sentence, cut into
/// the pieces a line may break between: each written-out character
/// (`[U+0001]`) is one. Text without any comes back whole.
fn unbroken_pieces(text: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    // Up to where `pieces` have it.
    let mut done = 0;
    for (at, _) in text.match_indices('[') {
        if let Some(len) = written_out(&text[at..]) {
            if at > done {
                pieces.push(&text[done..at]);
            }
            pieces.push(&text[at..at + len]);
            done = at + len;
        }
    }
    if done < text.len() {
        pieces.push(&text[done..]);
    }
    pieces
}

/// A dialog's title with a name in it. GPUI breaks lines at punctuation,
/// so a written-out character could end one line and begin the next; here
/// each is an element of its own, which does not break.
pub(crate) fn title_line(title: String) -> gpui::Div {
    use gpui::prelude::FluentBuilder as _;
    use gpui::{ParentElement as _, Styled as _};
    let line = gpui::div();
    let pieces = unbroken_pieces(&title);
    if pieces.len() < 2 {
        return line.child(title);
    }
    // Words, so that lines are filled as usual.
    let words = pieces
        .into_iter()
        .flat_map(|piece| piece.split_inclusive(' '));
    line.flex().flex_wrap().children(words.map(|word| {
        gpui::div()
            .max_w_full()
            .when(written_out(word).is_some(), |word| word.whitespace_nowrap())
            .child(word.to_string())
    }))
}

/// `text` in at most `budget` characters: the middle gives way, so that
/// the ending (a file's extension, a number) stays visible.
pub(crate) fn shorten_middle(text: &str, budget: usize) -> Cow<'_, str> {
    let len = text.chars().count();
    if len <= budget {
        return Cow::Borrowed(text);
    }
    let keep = budget.saturating_sub(1);
    let tail = keep / 2;
    let mut out: String = text.chars().take(keep - tail).collect();
    out.push('\u{2026}');
    out.extend(text.chars().skip(len - tail));
    Cow::Owned(out)
}

/// A character that shows as nothing, or changes how others show, between
/// `before` (the last one that is not U+FE0F) and `after`.
///
/// Three kinds are part of ordinary names and hidden only elsewhere, as
/// between Latin letters, where they do nothing but make two names look
/// alike:
/// - U+200D joins the parts of an emoji, forms conjuncts next to a virama
///   in the scripts of India, and shows a letter's joined form at the end
///   of an Arabic word;
/// - U+200C keeps letters apart in Arabic script (Persian writes it inside
///   words) and next to a virama;
/// - variation selectors pick an emoji's colour form or the variant of a
///   Chinese character, as in Japanese names.
fn is_hidden(c: char, before: Option<char>, after: Option<char>) -> bool {
    let virama = |c: Option<char>| c.is_some_and(is_virama);
    let joining = |c: Option<char>| c.is_some_and(is_joining_letter);
    let emoji = |c: Option<char>| c.is_some_and(is_pictograph);
    match c {
        '\u{200d}' => {
            !(virama(before)
                || virama(after)
                || emoji(before) && emoji(after)
                || joining(before) && !joining(after))
        }
        '\u{200c}' => !(virama(before) || virama(after) || joining(before) && joining(after)),
        '\u{fe0e}' | '\u{fe0f}' => {
            let keycap = matches!(before, Some('0'..='9' | '#' | '*')) && after == Some('\u{20e3}');
            !(emoji(before) || keycap)
        }
        '\u{fe00}'..='\u{fe0d}' | '\u{e0100}'..='\u{e01ef}' => !matches!(
            before,
            Some('\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{3ffff}')
        ),
        '\u{180b}'..='\u{180d}' => !matches!(before, Some('\u{1820}'..='\u{18aa}')),
        // Noncharacters: a name's own, drawn like a line break otherwise.
        '\u{fdd0}'..='\u{fdef}' => true,
        _ => {
            c.is_control()
                || matches!(
                    c,
                    '\u{ad}'
                        | '\u{34f}'
                        | '\u{61c}'
                        | '\u{115f}'
                        | '\u{1160}'
                        | '\u{17b4}'
                        | '\u{17b5}'
                        | '\u{180e}'
                        | '\u{180f}'
                        | '\u{200b}'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2060}'..='\u{206f}'
                        | '\u{2800}'
                        | '\u{3164}'
                        | '\u{feff}'
                        | '\u{ffa0}'
                        | '\u{fff0}'..='\u{fffb}'
                        | '\u{1bca0}'..='\u{1bca3}'
                        | '\u{1d173}'..='\u{1d17a}'
                        | '\u{e0000}'..='\u{e0fff}'
                )
        }
    }
}

/// The sign that joins two consonants in a script of India or its kin.
fn is_virama(c: char) -> bool {
    matches!(
        c,
        '\u{94d}'
            | '\u{9cd}'
            | '\u{a4d}'
            | '\u{acd}'
            | '\u{b4d}'
            | '\u{bcd}'
            | '\u{c4d}'
            | '\u{ccd}'
            | '\u{d4d}'
            | '\u{dca}'
            | '\u{f84}'
            | '\u{1039}'
            | '\u{103a}'
            | '\u{17d2}'
    )
}

/// A letter or mark of a script whose letters join: Arabic, Syriac, N'Ko,
/// Mongolian.
fn is_joining_letter(c: char) -> bool {
    matches!(
        c,
        '\u{620}'..='\u{65f}'
            | '\u{66e}'..='\u{6d3}'
            | '\u{6d5}'..='\u{6dc}'
            | '\u{6ee}'..='\u{6ef}'
            | '\u{6fa}'..='\u{77f}'
            | '\u{7ca}'..='\u{7ea}'
            | '\u{860}'..='\u{8ff}'
            | '\u{1820}'..='\u{18aa}'
    )
}

/// What an emoji is made of.
fn is_pictograph(c: char) -> bool {
    matches!(
        c,
        '\u{a9}' | '\u{ae}' | '\u{203c}' | '\u{2049}' | '\u{2122}' | '\u{2139}'
            | '\u{2190}'..='\u{27bf}'
            | '\u{2900}'..='\u{2bff}'
            | '\u{3030}' | '\u{303d}' | '\u{3297}' | '\u{3299}'
            | '\u{1f000}'..='\u{1faff}'
    )
}

/// An action that needs a folder on disk, for the notice that refuses it
/// elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalAction {
    MoveFrom,
    CopyInto,
    MoveInto,
    Delete,
    CreateFolder,
    Rename,
    LinkTo,
    LinkInto,
    Attributes,
    CopyFilesToClipboard,
    CutFilesToClipboard,
    Paste,
    Open,
    RunCommand,
    InsertName,
    Search,
    TreeView,
}

impl LocalAction {
    /// The notice: one whole message per action, ready to become Fluent
    /// messages (T-9.1.14).
    fn refusal(self) -> &'static str {
        match self {
            Self::CopyFilesToClipboard => {
                "Files in an archive can\u{2019}t be copied to the clipboard yet. F5 copies them \
                 to the other panel."
            }
            Self::Open => "Opening files from archives isn\u{2019}t available yet. F3 views them.",
            Self::MoveFrom | Self::CutFilesToClipboard => {
                "Files can\u{2019}t be moved out of an archive. F5 copies them."
            }
            Self::CopyInto | Self::MoveInto | Self::Paste => {
                "Adding files to archives isn\u{2019}t available yet."
            }
            Self::Delete => "Deleting from archives isn\u{2019}t available yet.",
            Self::CreateFolder => "Creating folders in archives isn\u{2019}t available yet.",
            Self::Rename => "Renaming in archives isn\u{2019}t available yet.",
            Self::LinkTo => "Links can\u{2019}t point into an archive.",
            Self::LinkInto => "Links can\u{2019}t be created in an archive.",
            Self::Attributes => "Attributes can\u{2019}t be changed in an archive.",
            Self::RunCommand => "Commands can\u{2019}t run inside an archive. cd still works.",
            Self::InsertName => {
                "Names from an archive can\u{2019}t be used in the command line: commands \
                 can\u{2019}t reach them."
            }
            Self::Search => {
                "A search can\u{2019}t start inside an archive. Search from the folder the archive \
                 is in, with Search archives (Alt+A) on."
            }
            Self::TreeView => "The tree view isn\u{2019}t available in an archive.",
        }
    }
}

/// Marks the refusal notice, so that a repeated key replaces it rather
/// than stacking another.
struct RefusalNotice;

/// The last action refused, for tests: a notice's text cannot be read back.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct LastRefusal(pub(crate) Option<LocalAction>);

#[cfg(test)]
impl gpui::Global for LastRefusal {}

/// The folder on disk `action` works in, or `None` after a notice saying
/// why `action` is not possible at `location`. Every refusal goes through
/// here.
pub(crate) fn require_local(
    location: &PanelLocation,
    action: LocalAction,
    window: &mut Window,
    cx: &mut App,
) -> Option<PathBuf> {
    if let Some(dir) = location.local_dir() {
        return Some(dir.to_path_buf());
    }
    #[cfg(test)]
    cx.set_global(LastRefusal(Some(action)));
    window.push_notification(toast::info(action.refusal()).id::<RefusalNotice>(), cx);
    None
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    use super::*;

    fn at(uri: &str) -> PanelLocation {
        PanelLocation::Virtual(uri.parse().unwrap())
    }

    /// Not the inner path alone, which looks like a file on the disk.
    #[test]
    fn a_path_in_an_archive_is_shown_with_the_archive() {
        for (uri, shown) in [
            ("file:///u/a.txt", "/u/a.txt"),
            ("zip:file:///u/a.zip!/docs/a.txt", "/u/a.zip/docs/a.txt"),
            ("zip:tar:file:///u/b.tar!/in.zip!/a", "/u/b.tar/in.zip/a"),
        ] {
            assert_eq!(shown_path(&uri.parse().unwrap()), shown);
        }
        let named = VPath::local(duet_types::UnixPathBuf::new("/u/a\u{202e}b").unwrap());
        assert_eq!(shown_path(&named), "/u/a[U+202E]b");
    }

    #[test]
    fn moving_out_of_an_archive_says_what_does_work() {
        for action in [LocalAction::MoveFrom, LocalAction::CutFilesToClipboard] {
            assert_eq!(
                action.refusal(),
                "Files can\u{2019}t be moved out of an archive. F5 copies them."
            );
        }
        let clipboard = LocalAction::CopyFilesToClipboard.refusal();
        assert!(clipboard.contains("F5 copies them"), "{clipboard}");
    }

    #[test]
    fn a_virtual_location_has_no_path_and_equals_none() {
        let hosts = at("zip:file:///a.zip!/etc");
        assert_eq!(hosts.local_dir(), None);
        assert!(hosts != *Path::new("/etc"));
        assert!(hosts != PathBuf::from("/a.zip/etc"));
        assert_ne!(hosts, PanelLocation::Local("/etc".into()));
        for step in [hosts.join("x"), hosts.parent()] {
            assert!(step.unwrap().is_virtual());
        }
        assert_eq!(hosts.parent().unwrap().parent(), None, "the archive's root");
        assert_eq!(hosts.folder_on_disk(), Some("/".into()));
        assert_eq!(hosts.container_on_disk(), Some("/a.zip".into()));
    }

    #[test]
    fn up_leaves_an_archive_onto_the_archive() {
        let on = |name: &str| Some(name.to_string());
        let docs = at("zip:zip:file:///u/a.zip!/in/b.zip!/docs");
        let (inner_root, cursor) = docs.up().unwrap();
        assert_eq!(cursor, on("docs"));
        assert_eq!(inner_root, at("zip:zip:file:///u/a.zip!/in/b.zip!/"));
        let (outer, cursor) = inner_root.up().unwrap();
        assert_eq!(
            (&outer, cursor),
            (&at("zip:file:///u/a.zip!/in"), on("b.zip"))
        );
        let (outer_root, cursor) = outer.up().unwrap();
        assert_eq!(cursor, on("in"));
        let expected = (PanelLocation::Local("/u".into()), on("a.zip"));
        assert_eq!(outer_root.up(), Some(expected));
        assert_eq!(PanelLocation::Local("/".into()).up(), None);
        assert_eq!(docs.folder_on_disk(), Some("/u".into()));
        assert_eq!(docs.container_on_disk(), Some("/u/a.zip".into()));
    }

    #[test]
    fn a_folder_that_is_not_utf8_survives_every_step() {
        let dir = PathBuf::from(OsStr::from_bytes(b"/tmp/caf\xe9"));
        let location = PanelLocation::from(dir.clone());
        assert_eq!(location.local_dir(), Some(dir.as_path()));
        let sub = location.join("sub").unwrap();
        assert_eq!(sub.local_dir(), Some(dir.join("sub").as_path()));
        assert_eq!(sub.parent(), Some(location.clone()));
        assert_eq!(location.segments().last().unwrap().1, location);
        let above = (
            PathBuf::from("/tmp").into(),
            crate::entry_key::os_key(dir.file_name().unwrap()),
        );
        assert_eq!(location.up_to_valid(), Some(above));
        assert_eq!(location.session_place(None), (dir, None));
    }

    #[test]
    fn join_takes_relative_names_but_never_climbs_out() {
        let docs = at("zip:file:///a.zip!/docs");
        assert_eq!(
            docs.join("sub/b.txt"),
            Some(at("zip:file:///a.zip!/docs/sub/b.txt"))
        );
        for bad in ["..", "../x", "sub/../../x", "", ".", "/etc", "a//b"] {
            assert_eq!(docs.join(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn text_reads_as_a_path_through_the_archive() {
        let nested = at("zip:zip:file:///u/a.zip!/in/b.zip!/docs");
        assert_eq!(nested.path_text(), "/u/a.zip/in/b.zip/docs");
        assert_eq!(nested.label(), "docs");
        let root = at("zip:file:///u/a.zip!/");
        assert_eq!(root.display_text(), "/u/a.zip");
        assert_eq!(root.label(), "a.zip");
        assert_eq!(
            at("sftp://host/srv/logs").path_text(),
            "sftp://host/srv/logs"
        );
    }

    #[test]
    fn shown_text_escapes_control_and_bidi_characters() {
        let hostile = PanelLocation::Virtual(
            "zip:file:///u/a.zip!/"
                .parse::<VPath>()
                .unwrap()
                .join("ev\u{202e}gpj\n\u{2067}\u{7f}caf\u{e9}")
                .unwrap(),
        );
        let shown = "ev[U+202E]gpj[U+000A][U+2067][U+007F]caf\u{e9}";
        assert_eq!(hostile.label(), shown);
        assert_eq!(hostile.display_text(), format!("/u/a.zip/{shown}"));
        assert_eq!(hostile.segments().last().unwrap().0, shown);
        assert!(hostile.path_text().contains('\u{202e}'), "copied as it is");
        assert_eq!(
            PanelLocation::Local("/a\u{202e}b".into()).display_text(),
            "/a\u{202e}b",
            "folders on disk are shown as before"
        );
    }

    /// Every character that is escaped is noticed by the quick look at the
    /// bytes, and no other makes a copy.
    #[test]
    fn only_names_that_need_it_are_copied() {
        for c in (0..=0x10ffff).filter_map(char::from_u32) {
            let name = format!("a{c}b");
            let shown = escape_for_display(&name);
            let hidden = is_hidden(c, Some('a'), Some('b'));
            assert_eq!(matches!(shown, Cow::Owned(_)), hidden, "{c:?}");
            assert_eq!(shown == name, !hidden, "{c:?}");
        }
    }

    #[test]
    fn characters_that_show_as_nothing_are_written_out() {
        for c in "\u{fdd0}\u{200b}\u{2060}\u{feff}\u{ad}\u{3164}\u{1bca0}\u{e0041}\u{200c}\u{200d}\u{fe0f}\u{e0100}"
            .chars()
        {
            let shown = format!("a[U+{:04X}].txt", c as u32);
            assert_eq!(escape_for_display(&format!("a{c}.txt")), shown);
        }
        // A name can hide nothing at its ends either, nor in an emoji.
        assert_eq!(escape_for_display(" a b "), "[U+0020]a b[U+0020]");
        assert_eq!(escape_for_display("a.txt  "), "a.txt[U+0020][U+0020]");
        assert_eq!(escape_for_display("\u{a0}"), "[U+00A0]");
        assert_eq!(escape_for_display("a\u{200d}"), "a[U+200D]");
        assert_eq!(
            escape_for_display("\u{1f468}\u{200d}\u{200d}\u{1f467}"),
            "\u{1f468}[U+200D][U+200D]\u{1f467}"
        );
    }

    /// The spaces that look like the ordinary one, in a question about a
    /// file; the panel shows them as they are.
    #[test]
    fn other_spaces_are_written_out_in_questions() {
        for c in (0..=0x10ffff).filter_map(char::from_u32) {
            let name = format!("a{c}b");
            let told = escape_to_tell_apart(&name);
            if c != ' ' && c.is_whitespace() {
                assert_eq!(told, format!("a[U+{:04X}]b", c as u32));
            } else {
                assert_eq!(told, escape_for_display(&name), "{c:?}");
            }
        }
        for c in "\u{a0}\u{2003}\u{202f}\u{3000}".chars() {
            assert!(c.is_whitespace(), "{c:?}");
            let name = format!("Screen shot 1{c}PM.png");
            assert_eq!(escape_for_display(&name), name);
            let title = name_for_title(&name).0;
            assert_eq!(title, format!("Screen shot 1[U+{:04X}]PM.png", c as u32));
        }
    }

    /// A name that really has "[U+0020]" in it does not look like one with a
    /// space at its end.
    #[test]
    fn a_name_that_looks_written_out_is_told_apart() {
        for (name, shown) in [
            ("a[U+0020]", "a[U+005B]U+0020]"),
            ("a[U+200B]", "a[U+005B]U+200B]"),
            ("a[U+005B]U+0020]", "a[U+005B]U+005B]U+0020]"),
            ("[[U+1bca0]", "[[U+005B]U+1bca0]"),
        ] {
            assert_eq!(escape_for_display(name), shown);
        }
        for name in [
            "[2020] album",
            "a[U+20]",
            "a[U+200Bx]",
            "a[space]",
            "[",
            "x[U+",
        ] {
            assert!(
                matches!(escape_for_display(name), Cow::Borrowed(_)),
                "{name}"
            );
        }
    }

    #[test]
    fn a_line_does_not_break_in_a_written_out_character() {
        for (text, pieces) in [
            ("", &[][..]),
            ("Delete a.txt?", &["Delete a.txt?"][..]),
            (
                "Move a[U+0001]b.txt[U+202E][U+0020] to trash?",
                &[
                    "Move a",
                    "[U+0001]",
                    "b.txt",
                    "[U+202E]",
                    "[U+0020]",
                    " to trash?",
                ][..],
            ),
            ("[U+0001]", &["[U+0001]"][..]),
            // Not one, or cut short.
            ("[U+zz] [U+20[U+007F]", &["[U+zz] [U+20", "[U+007F]"][..]),
        ] {
            assert_eq!(unbroken_pieces(text), pieces, "{text}");
            assert_eq!(pieces.concat(), text);
        }
    }

    /// Joiners and variation selectors where they belong.
    #[test]
    fn ordinary_names_stay_readable() {
        for name in [
            "family \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}.png",
            "run \u{1f3c3}\u{1f3fd}\u{200d}\u{2640}\u{fe0f}.gif",
            "pride \u{1f3f3}\u{fe0f}\u{200d}\u{1f308}",
            "love \u{2764}\u{fe0f}",
            "1\u{fe0f}\u{20e3} first",
            // Persian "I want", Hindi and Sinhala conjuncts, Bengali "ryab".
            "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}",
            "\u{915}\u{94d}\u{200d}\u{937}",
            "\u{915}\u{94d}\u{200c}\u{937}",
            "\u{dc1}\u{dca}\u{200d}\u{dbb}\u{dd3}",
            "\u{9b0}\u{200d}\u{9cd}\u{9af}\u{9be}\u{9ac}",
            // "Katsuragi", with the form the city writes.
            "\u{845b}\u{e0100}\u{57ce}",
            "caf\u{e9} \u{65e5}\u{672c} \u{d55c}\u{ae00} a b",
        ] {
            assert!(
                matches!(escape_for_display(name), Cow::Borrowed(_)),
                "{name:?}"
            );
        }
    }

    #[test]
    fn segments_lead_through_the_archive() {
        let segments = at("zip:zip:file:///u/a.zip!/in/b.zip!/docs").segments();
        let expected = [
            ("/", PanelLocation::Local("/".into())),
            ("u", PanelLocation::Local("/u".into())),
            ("a.zip", at("zip:file:///u/a.zip!/")),
            ("in", at("zip:file:///u/a.zip!/in")),
            ("b.zip", at("zip:zip:file:///u/a.zip!/in/b.zip!/")),
            ("docs", at("zip:zip:file:///u/a.zip!/in/b.zip!/docs")),
        ];
        assert_eq!(segments.len(), expected.len());
        for ((label, target), (want_label, want)) in segments.iter().zip(expected) {
            assert_eq!(label, want_label);
            assert_eq!(*target, want);
        }
        let remote = at("sftp://host/srv").segments();
        assert_eq!(remote.last(), Some(&("srv".into(), at("sftp://host/srv"))));
        assert_eq!(remote.len(), 2);
    }

    #[test]
    fn the_session_remembers_the_outermost_archive() {
        let nested = at("zip:zip:file:///u/a.zip!/in/b.zip!/docs");
        assert_eq!(
            nested.session_place(Some("x".into())),
            ("/u".into(), Some("a.zip".into()))
        );
        let local = PanelLocation::Local("/u".into());
        assert_eq!(
            local.clone().session_place(Some("x".into())),
            ("/u".into(), Some("x".into()))
        );
        assert_eq!(
            at("sftp://host/srv").session_place(Some("x".into())),
            ("/".into(), None)
        );
    }

    #[test]
    fn a_path_typed_over_a_shown_one_is_about_that_folder() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        let dir = PathBuf::from("/t")
            .join(OsStr::from_bytes(b"x\xffy"))
            .join("in");
        let here = PanelLocation::Local(dir.clone());
        let meant = |typed: &str| here.as_meant(PathBuf::from(typed));
        assert_eq!(meant(&here.path_text()), dir);
        assert_eq!(meant("/t/x\u{FFFD}y/other"), dir.with_file_name("other"));
        assert_eq!(meant("/t/x\u{FFFD}y"), dir.parent().unwrap());
        assert_eq!(meant("/elsewhere/in"), Path::new("/elsewhere/in"));
        let real = PathBuf::from("/t/x\u{FFFD}y");
        assert_eq!(
            PanelLocation::Local(real.clone()).as_meant(real.clone()),
            real
        );
    }
}
