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
            return Some((parent, self.file_name().map(Cow::into_owned)));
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
            Component::Normal(name) => name.to_string_lossy().into_owned(),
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
            Ok(archive) => local_segments(&archive)
                .into_iter()
                .map(|(label, target)| (escape_for_display(&label).into_owned(), target))
                .collect(),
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

/// `text` with every control character, line separator and bidirectional
/// formatting character written out (`\n`, `\u{202e}`), so that a hostile
/// name can neither break the line nor display as a different one.
///
/// Text without any, nearly all there is, comes back as it is.
pub(crate) fn escape_for_display(text: &str) -> Cow<'_, str> {
    // Every one of them is a control byte, DEL, or begins with a byte from
    // 0xC2 (U+0080..), 0xD8 (U+061C) or 0xE2 (U+2000..) on.
    let suspect = |b: u8| b < 0x20 || b == 0x7f || matches!(b, 0xc2 | 0xd8 | 0xe2);
    if !text.bytes().any(suspect) || !text.chars().any(is_hidden) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if is_hidden(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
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

/// A character that shows as nothing, or changes how others show.
fn is_hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{61c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// An action that needs a folder on disk, for the notice that refuses it
/// elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalAction {
    CopyFrom,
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
            Self::CopyFrom | Self::CopyFilesToClipboard => {
                "Copying out of archives isn\u{2019}t available yet."
            }
            Self::Open => "Opening files from archives isn\u{2019}t available yet. F3 views them.",
            Self::MoveFrom | Self::CutFilesToClipboard => {
                "Moving files out of archives isn\u{2019}t available yet."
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
            Self::Search => "Searching in archives isn\u{2019}t available yet.",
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
        let shown = "ev\\u{202e}gpj\\n\\u{2067}\\u{7f}caf\u{e9}";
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
            assert_eq!(matches!(shown, Cow::Owned(_)), is_hidden(c), "{c:?}");
            assert_eq!(shown == name, !is_hidden(c), "{c:?}");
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
            local.session_place(Some("x".into())),
            ("/u".into(), Some("x".into()))
        );
        assert_eq!(
            at("sftp://host/srv").session_place(Some("x".into())),
            ("/".into(), None)
        );
    }
}
