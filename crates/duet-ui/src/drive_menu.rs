// SPDX-License-Identifier: MIT
//! The drive menu (T-6.1.14, FR-NAV-11, FR-VFS-07): Total Commander's
//! `Alt+F1` / `Alt+F2` drive list, for the left or the right panel
//! whichever has the focus (`drive.change_left` / `drive.change_right`).
//!
//! What it lists, top to bottom: the root `/`, the home folder, every
//! volume [`duet_platform::mounts::Drives`] reports in its own order
//! (udisks2 volumes, mounted or not; GVFS mounts; NFS, CIFS and FUSE
//! mounts from the mount table), then the directory hotlist (FR-NAV-08)
//! under its own heading -- the "favourites". The cursor starts on the
//! entry the target panel is on, which keeps a mark.
//!
//! - Enter (or a click) opens the entry in the target panel. On a volume
//!   that is not mounted it is mounted first; the row says "Mounting…"
//!   until the answer comes. A right click selects a row without opening
//!   it, for the footer's Unmount / Eject.
//! - Delete unmounts, Shift+Delete ejects (or powers off) the selected
//!   volume, when the backend allows it; eject is never offered where it
//!   does not. A held key does not repeat them, and when the selected
//!   volume leaves the list the cursor goes back to Root and the two keys
//!   do nothing until the cursor is moved: a key meant for one drive never
//!   lands on the next one.
//! - Up/Down/Home/End/PgUp/PgDn move; a letter jumps to the next entry
//!   whose name starts with it; Esc closes and the focus goes back.
//! - The list follows the backend's change stream while open.
//!
//! The menu only asks: the actions themselves are run by `Workspace`
//! (`DriveMenuEvent::Request`), which checks its own operation queue
//! first, runs them on the core runtime and reports their outcome whether
//! or not the menu is still open; it hands the in-flight state back
//! through [`DriveMenu::set_pending`]. Nothing here touches the
//! filesystem or D-Bus on the UI thread.
//!
//! The backend is a trait ([`DriveBackend`]) so tests use an in-process
//! double; production uses [`Drives`] itself.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use duet_config::HotlistEntry;
use duet_ops::{Job, JobState, Step};
use duet_platform::mounts::{BackendState, DriveError, Drives, DrivesSnapshot, Volume, VolumeId};
use duet_widgets::layout::ClickOutside as _;
use duet_widgets::theme::TokenPalette;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use futures_util::{FutureExt as _, StreamExt as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement as _, IntoElement,
    KeyBinding, MouseButton, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, Window, actions, div, px,
};
use tokio::runtime::Handle;
use tokio::task::AbortHandle;

use crate::workspace::PanelSide;

/// The drives service as the menu sees it: the current list, its
/// changes, and the three actions. Implemented by [`Drives`]; tests use
/// an in-process double.
pub(crate) trait DriveBackend: Send + Sync + 'static {
    /// The latest list.
    fn snapshot(&self) -> Arc<DrivesSnapshot>;
    /// Every later list. Subscribed when this is called, so a change
    /// between this call and a following [`Self::snapshot`] is not lost.
    fn changes(&self) -> BoxStream<'static, Arc<DrivesSnapshot>>;
    /// Mount a volume; where it was mounted. Run on the core runtime.
    fn mount(&self, id: &VolumeId) -> BoxFuture<'static, Result<PathBuf, DriveError>>;
    /// Unmount a volume. Run on the core runtime.
    fn unmount(&self, id: &VolumeId) -> BoxFuture<'static, Result<(), DriveError>>;
    /// Eject (or power off) a volume's drive. Run on the core runtime.
    fn eject(&self, id: &VolumeId) -> BoxFuture<'static, Result<(), DriveError>>;
}

impl DriveBackend for Drives {
    fn snapshot(&self) -> Arc<DrivesSnapshot> {
        Drives::snapshot(self)
    }

    fn changes(&self) -> BoxStream<'static, Arc<DrivesSnapshot>> {
        futures_util::stream::unfold(self.subscribe(), |mut sub| async move {
            let snapshot = sub.changed().await?;
            Some((snapshot, sub))
        })
        .boxed()
    }

    fn mount(&self, id: &VolumeId) -> BoxFuture<'static, Result<PathBuf, DriveError>> {
        let (drives, id) = (self.clone(), id.clone());
        async move { Drives::mount(&drives, &id).await }.boxed()
    }

    fn unmount(&self, id: &VolumeId) -> BoxFuture<'static, Result<(), DriveError>> {
        let (drives, id) = (self.clone(), id.clone());
        async move { Drives::unmount(&drives, &id).await }.boxed()
    }

    fn eject(&self, id: &VolumeId) -> BoxFuture<'static, Result<(), DriveError>> {
        let (drives, id) = (self.clone(), id.clone());
        async move { Drives::eject(&drives, &id).await }.boxed()
    }
}

/// One of the backend's three actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriveAction {
    Mount,
    Unmount,
    Eject,
}

/// Runs `action` on `id` on the core runtime and hands the answer back
/// through the returned channel: `Some(mount point)` for a mount, `None`
/// for the other two.
pub(crate) fn spawn_drive_action(
    backend: &Arc<dyn DriveBackend>,
    tokio: &Handle,
    action: DriveAction,
    id: &VolumeId,
) -> tokio::sync::oneshot::Receiver<Result<Option<PathBuf>, DriveError>> {
    let future: BoxFuture<'static, Result<Option<PathBuf>, DriveError>> = match action {
        DriveAction::Mount => backend.mount(id).map(|r| r.map(Some)).boxed(),
        DriveAction::Unmount => backend.unmount(id).map(|r| r.map(|()| None)).boxed(),
        DriveAction::Eject => backend.eject(id).map(|r| r.map(|()| None)).boxed(),
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio.spawn(async move {
        let _ = tx.send(future.await);
    });
    rx
}

/// The notice for a failed action, or `None` when there is nothing to
/// say (the user dismissed the authentication prompt).
pub(crate) fn failure_notice(action: DriveAction, label: &str, err: &DriveError) -> Option<String> {
    if matches!(err, DriveError::Cancelled) {
        return None;
    }
    // udisks' own messages sometimes end in a full stop already.
    let reason = err.to_string();
    let reason = reason.trim_end_matches('.');
    let busy = matches!(err, DriveError::Busy { .. });
    Some(match (action, busy) {
        (DriveAction::Mount, _) => format!("Could not mount \u{201c}{label}\u{201d}: {reason}."),
        (DriveAction::Unmount, false) => {
            format!("Could not unmount \u{201c}{label}\u{201d}: {reason}.")
        }
        (DriveAction::Unmount, true) => {
            format!(
                "Could not unmount \u{201c}{label}\u{201d}: {reason}. Close what is using it and try again."
            )
        }
        (DriveAction::Eject, false) => {
            format!("Could not eject \u{201c}{label}\u{201d}: {reason}.")
        }
        (DriveAction::Eject, true) => {
            format!(
                "Could not eject \u{201c}{label}\u{201d}: {reason}. Close what is using it and try again."
            )
        }
    })
}

/// The notice after a finished unmount or eject.
pub(crate) fn success_notice(action: DriveAction, label: &str) -> Option<String> {
    match action {
        DriveAction::Mount => None,
        DriveAction::Unmount => Some(format!("\u{201c}{label}\u{201d} was unmounted.")),
        DriveAction::Eject => Some(format!("\u{201c}{label}\u{201d} can be removed now.")),
    }
}

/// The notice when an action starts with no menu to show it in.
pub(crate) fn started_notice(action: DriveAction, label: &str) -> String {
    match action {
        DriveAction::Mount => format!("Mounting \u{201c}{label}\u{201d}\u{2026}"),
        DriveAction::Unmount => format!("Unmounting \u{201c}{label}\u{201d}\u{2026}"),
        DriveAction::Eject => format!("Ejecting \u{201c}{label}\u{201d}\u{2026}"),
    }
}

/// The label a volume is shown and named by.
pub(crate) fn volume_label(v: &Volume) -> String {
    if !v.label.is_empty() {
        return v.label.clone();
    }
    v.device
        .as_deref()
        .or_else(|| v.mount_point())
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Volume".to_owned())
}

/// Which listed volume a folder is on, for the palette's `drive.unmount`
/// / `drive.eject`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resolution {
    Found(VolumeId),
    /// On no listed volume: a nested mount the backend does not list
    /// (a tmpfs or bind mount under a USB stick), or nothing at all.
    NotOnVolume,
    /// The folder could not be resolved or more than one volume fits.
    Ambiguous,
}

/// The filesystem questions [`resolve_volume`] asks; [`RealFs`] asks the
/// kernel (blocking), tests answer from a table.
pub(crate) trait ResolveFs {
    /// The path with every symlink resolved.
    fn canonicalize(&self, path: &Path) -> Option<PathBuf>;
    /// `st_dev` of the path (followed).
    fn dev(&self, path: &Path) -> Option<u64>;
}

/// [`ResolveFs`] on the real filesystem. Blocking: call it off the UI
/// thread.
pub(crate) struct RealFs;

impl ResolveFs for RealFs {
    fn canonicalize(&self, path: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(path).ok()
    }

    fn dev(&self, path: &Path) -> Option<u64> {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).ok().map(|m| m.dev())
    }
}

/// The volume `dir` is on. `dir` is resolved first (a panel entered
/// through a symlink shows the link's path, not where it leads), then a
/// volume fits when one of its mount points is a component prefix of the
/// resolved path *and* is the same filesystem (`st_dev`): a folder on a
/// mount nested inside a volume but not listed itself fits none.
pub(crate) fn resolve_volume(
    snapshot: &DrivesSnapshot,
    dir: &Path,
    fs: &impl ResolveFs,
) -> Resolution {
    let Some(real) = fs.canonicalize(dir) else {
        return Resolution::Ambiguous;
    };
    let Some(dev) = fs.dev(&real) else {
        return Resolution::Ambiguous;
    };
    let mut found: Option<&VolumeId> = None;
    for v in &snapshot.volumes {
        let fits = v
            .mount_points
            .iter()
            .any(|mp| real.starts_with(mp) && fs.dev(mp) == Some(dev));
        if !fits {
            continue;
        }
        match found {
            Some(other) if other != &v.id => return Resolution::Ambiguous,
            _ => found = Some(&v.id),
        }
    }
    found.map_or(Resolution::NotOnVolume, |id| Resolution::Found(id.clone()))
}

/// [`resolve_volume`] on the core runtime's blocking pool, given up after
/// 3 s (a hung network mount) as [`Resolution::Ambiguous`].
pub(crate) async fn resolve_volume_off_thread(
    tokio: Handle,
    snapshot: Arc<DrivesSnapshot>,
    dir: PathBuf,
) -> Resolution {
    let task = tokio.spawn_blocking(move || resolve_volume(&snapshot, &dir, &RealFs));
    let timed = tokio
        .spawn(async move { tokio::time::timeout(Duration::from_secs(3), task).await })
        .await;
    match timed {
        Ok(Ok(Ok(resolution))) => resolution,
        _ => Resolution::Ambiguous,
    }
}

/// Every mount point an action on `id` takes away: the volume's own, and
/// for an eject those of every volume on the same drive.
pub(crate) fn affected_mount_points(
    snapshot: &DrivesSnapshot,
    id: &VolumeId,
    action: DriveAction,
) -> Vec<PathBuf> {
    let Some(vol) = snapshot.volume(id) else {
        return Vec::new();
    };
    let mut out = vol.mount_points.clone();
    if action == DriveAction::Eject
        && let Some(drive) = &vol.drive
    {
        for v in &snapshot.volumes {
            if v.id != vol.id && v.drive.as_ref().map(|d| &d.id) == Some(&drive.id) {
                out.extend(v.mount_points.iter().cloned());
            }
        }
    }
    out
}

/// Every path a step reads or writes.
fn step_paths(step: &Step) -> Vec<&duet_types::VPath> {
    match step {
        Step::CreateDir { dest, .. } => vec![dest],
        Step::CopyFile { source, dest, .. }
        | Step::Reflink { source, dest, .. }
        | Step::Rename { source, dest, .. }
        | Step::Verify { source, dest, .. } => vec![source, dest],
        Step::Link {
            source,
            dest,
            original,
            ..
        } => [source, dest].into_iter().chain(original).collect(),
        Step::Symlink { link_path, .. } => vec![link_path],
        Step::SetMeta { target, .. } | Step::Remove { target, .. } => vec![target],
        Step::WriteTrashInfo { info_path, .. } => vec![info_path],
        Step::Skip { path, .. } => vec![path],
    }
}

/// The first of Duet's own jobs that is not finished (queued, planning,
/// running, waiting on a prompt, paused) and has a step reading or
/// writing under one of `mounts`: unmounting under it would let it carry
/// on against the folder the mount covered. Plain memory, but a plan can
/// have a step per file: run it off the UI thread.
pub(crate) fn job_on_mounts(jobs: &[Job], mounts: &[PathBuf]) -> Option<Job> {
    if mounts.is_empty() {
        return None;
    }
    jobs.iter()
        // (A held one waits for the drive to be checked, which needs it unmounted.)
        .filter(|job| !matches!(job.state, JobState::Terminal { .. } | JobState::Held { .. }))
        .find(|job| {
            job.plan.steps.iter().any(|step| {
                step_paths(step).into_iter().any(|p| {
                    duet_vfs::local::local_path(p)
                        .is_ok_and(|p| mounts.iter().any(|mp| p.starts_with(mp)))
                })
            })
        })
        .cloned()
}

/// Those of `files` that are under one of `mounts`, whatever symlinks their
/// paths go through. A file may be a typed path that goes on inside an
/// archive: what of it is on disk decides. Blocking.
pub(crate) fn files_on_mounts(files: Vec<PathBuf>, mounts: &[PathBuf]) -> Vec<PathBuf> {
    let on = |path: &Path| mounts.iter().any(|mount| path.starts_with(mount));
    files
        .into_iter()
        .filter(|file| {
            let mut on_disk = file
                .ancestors()
                .filter_map(|p| std::fs::canonicalize(p).ok());
            on(file) || on_disk.next().is_some_and(|real| on(&real))
        })
        .collect()
}

/// The refusal when the queue check itself failed: refused, not waved
/// through.
pub(crate) fn queue_check_failed(action: DriveAction, label: &str) -> String {
    match action {
        DriveAction::Eject => format!(
            "\u{201c}{label}\u{201d} was not ejected: Duet could not check whether its own \
             operations use it."
        ),
        _ => format!(
            "\u{201c}{label}\u{201d} was not unmounted: Duet could not check whether its own \
             operations use it."
        ),
    }
}

/// Whether the palette's `drive.unmount` / `drive.eject` may offer to
/// act on `v`. Never the system volume: the one mounted at `/` (which the
/// menu folds into Root) or one udisks flags as a system volume, even
/// where the backend would allow it (a live USB system can be ejectable).
pub(crate) fn palette_may_act(v: &Volume, action: DriveAction) -> bool {
    if v.system || v.mount_points.iter().any(|mp| mp == Path::new("/")) {
        return false;
    }
    match action {
        DriveAction::Unmount => v.actions.unmount && !v.mount_points.is_empty(),
        DriveAction::Eject => v.actions.eject,
        DriveAction::Mount => false,
    }
}

/// The refusal when [`job_on_mounts`] found `job`.
pub(crate) fn job_refusal(action: DriveAction, label: &str, job: &Job) -> String {
    let kind = crate::operation_manager::describe_kind(job.kind);
    let id = job.id.0;
    match action {
        DriveAction::Eject => format!(
            "\u{201c}{label}\u{201d} is not ejected: Duet's {kind} operation #{id} uses it. \
             Let it finish or cancel it (Ctrl+O), then try again."
        ),
        _ => format!(
            "\u{201c}{label}\u{201d} is not unmounted: Duet's {kind} operation #{id} uses it. \
             Let it finish or cancel it (Ctrl+O), then try again."
        ),
    }
}

// The menu's own keys, in its `"DriveMenu"` context (inside a
// `"PopupMenu"` one, which turns the workspace's, panel's and table's
// `!PopupMenu` keys off while it is open, as for the row menu). Delete
// and Shift+Delete are read as raw key-downs instead
// (`DriveMenu::on_key_down`): an action does not say whether the key is
// auto-repeating, and a held key must not unmount one drive after the
// other.
actions!(
    duet_drive_menu,
    [
        DriveMenuUp,
        DriveMenuDown,
        DriveMenuFirst,
        DriveMenuLast,
        DriveMenuPageUp,
        DriveMenuPageDown,
        DriveMenuConfirm,
        DriveMenuCancel
    ]
);

const CONTEXT: &str = "DriveMenu";

/// How far PgUp/PgDn move.
const PAGE: usize = 8;

/// Registers the menu's keys. Called once from `run` (and the tests).
pub(crate) fn bind_drive_menu_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", DriveMenuUp, Some(CONTEXT)),
        KeyBinding::new("down", DriveMenuDown, Some(CONTEXT)),
        KeyBinding::new("home", DriveMenuFirst, Some(CONTEXT)),
        KeyBinding::new("end", DriveMenuLast, Some(CONTEXT)),
        KeyBinding::new("pageup", DriveMenuPageUp, Some(CONTEXT)),
        KeyBinding::new("pagedown", DriveMenuPageDown, Some(CONTEXT)),
        KeyBinding::new("enter", DriveMenuConfirm, Some(CONTEXT)),
        KeyBinding::new("escape", DriveMenuCancel, Some(CONTEXT)),
    ]);
}

/// Which part of the list an entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    /// Root, home and the volumes.
    Drives,
    /// The directory hotlist.
    Hotlist,
}

/// What an entry stands for; also how the cursor keeps its place when
/// the list changes under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ItemKey {
    Root,
    Home,
    Volume(VolumeId),
    Hotlist(String),
}

/// One row of the menu, everything it shows computed when the list is
/// built, not per frame.
#[derive(Debug, Clone)]
pub(crate) struct DriveItem {
    pub(crate) key: ItemKey,
    pub(crate) section: Section,
    pub(crate) label: SharedString,
    pub(crate) size: SharedString,
    /// Mount point, path, or "not mounted".
    pub(crate) location: SharedString,
    pub(crate) read_only: bool,
    /// Where Enter goes; `None` for a volume that is not mounted.
    pub(crate) path: Option<PathBuf>,
    pub(crate) can_mount: bool,
    pub(crate) can_unmount: bool,
    pub(crate) can_eject: bool,
    /// Lower-cased first character of the label, for type-ahead.
    initial: Option<char>,
}

impl DriveItem {
    fn place(key: ItemKey, section: Section, label: String, path: PathBuf) -> Self {
        let initial = initial_of(&label);
        Self {
            key,
            section,
            label: label.into(),
            size: SharedString::default(),
            location: path.display().to_string().into(),
            read_only: false,
            path: Some(path),
            can_mount: false,
            can_unmount: false,
            can_eject: false,
            initial,
        }
    }
}

fn initial_of(label: &str) -> Option<char> {
    label
        .chars()
        .find(|c| c.is_alphanumeric())
        .and_then(|c| c.to_lowercase().next())
}

/// The menu's rows for `snapshot` and `hotlist`. Pure, so the list's
/// shape is tested without a window. A volume mounted at `/` is left out:
/// the Root row is that entry.
pub(crate) fn build_items(
    snapshot: &DrivesSnapshot,
    hotlist: &[HotlistEntry],
    home: Option<&Path>,
) -> Vec<DriveItem> {
    let mut items = vec![DriveItem::place(
        ItemKey::Root,
        Section::Drives,
        "Root".to_owned(),
        PathBuf::from("/"),
    )];
    if let Some(home) = home {
        items.push(DriveItem::place(
            ItemKey::Home,
            Section::Drives,
            "Home".to_owned(),
            home.to_path_buf(),
        ));
    }
    for v in &snapshot.volumes {
        if v.mount_point() == Some(Path::new("/")) {
            continue;
        }
        let label = volume_label(v);
        let location = match v.mount_point() {
            Some(mp) => mp.display().to_string(),
            None => "not mounted".to_owned(),
        };
        items.push(DriveItem {
            key: ItemKey::Volume(v.id.clone()),
            section: Section::Drives,
            initial: initial_of(&label),
            label: label.into(),
            size: v
                .size
                .filter(|s| *s > 0)
                .map(crate::viewer::human_size)
                .unwrap_or_default()
                .into(),
            location: location.into(),
            read_only: v.read_only && v.mount_point().is_some(),
            path: v.mount_point().map(Path::to_path_buf),
            can_mount: v.mount_point().is_none() && v.actions.mount,
            can_unmount: v.mount_point().is_some() && v.actions.unmount,
            can_eject: v.actions.eject,
        });
    }
    for entry in hotlist {
        let path = PathBuf::from(&entry.path);
        let label = entry.label.clone().unwrap_or_else(|| {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry.path.clone())
        });
        items.push(DriveItem::place(
            ItemKey::Hotlist(entry.path.clone()),
            Section::Hotlist,
            label,
            path,
        ));
    }
    items
}

/// The drives-section entry a panel showing `dir` is on: the one whose
/// path is the longest component prefix of it (Home beats Root, a stick
/// beats both). Lexical, for the mark only -- nothing acts on it.
pub(crate) fn current_item(items: &[DriveItem], dir: &Path) -> Option<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, i)| i.section == Section::Drives)
        .filter_map(|(ix, i)| {
            let path = i.path.as_deref()?;
            dir.starts_with(path)
                .then(|| (path.components().count(), ix))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, ix)| ix)
}

/// The next entry after `from` (wrapping) whose label starts with `c`.
pub(crate) fn type_ahead(items: &[DriveItem], from: usize, c: char) -> Option<usize> {
    let c = c.to_lowercase().next()?;
    let n = items.len();
    (1..=n)
        .map(|step| (from + step) % n)
        .find(|&ix| items[ix].initial == Some(c))
}

/// What the menu asks the workspace to do.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DriveMenuEvent {
    /// Show this folder in the target panel and close.
    Open(PathBuf),
    /// Run an action on a volume (the workspace checks, runs and reports).
    Request {
        action: DriveAction,
        id: VolumeId,
        label: String,
    },
    /// Close (Esc, a click outside).
    Dismiss,
}

/// A question the menu is asking before an action (the palette's
/// `drive.unmount` / `drive.eject`, which name the drive they found).
#[derive(Debug, Clone, PartialEq)]
struct Question {
    action: DriveAction,
    id: VolumeId,
    label: String,
}

/// The drive menu's state. Lives in `Workspace::drive_menu` while open.
pub(crate) struct DriveMenu {
    target: PanelSide,
    focus_handle: FocusHandle,
    snapshot: Arc<DrivesSnapshot>,
    hotlist: Vec<HotlistEntry>,
    home: Option<PathBuf>,
    /// The target panel's folder, for the "current" mark.
    panel_dir: PathBuf,
    items: Vec<DriveItem>,
    cursor: usize,
    /// The entry the target panel is on.
    current: Option<ItemKey>,
    /// Delete / Shift+Delete act only while this is set: cleared when the
    /// selected volume left the list, set again by any cursor move.
    armed: bool,
    /// Actions in flight, from the workspace.
    pending: HashMap<VolumeId, DriveAction>,
    question: Option<Question>,
    /// One line under the list: why the last key did nothing.
    status: Option<SharedString>,
    scroll: ScrollHandle,
    /// Receives the backend's changes; dropped with the menu.
    _watch: Task<()>,
    /// The forwarder on the core runtime, stopped on drop (it may be
    /// parked waiting for a change that never comes).
    watch_forwarder: AbortHandle,
}

impl Drop for DriveMenu {
    fn drop(&mut self) {
        self.watch_forwarder.abort();
    }
}

impl EventEmitter<DriveMenuEvent> for DriveMenu {}

impl Focusable for DriveMenu {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

const WAIT_TEXT: &str = "Esc closes the menu; the operation continues.";

impl DriveMenu {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        target: PanelSide,
        backend: Arc<dyn DriveBackend>,
        tokio: Handle,
        hotlist: Vec<HotlistEntry>,
        home: Option<PathBuf>,
        panel_dir: PathBuf,
        pending: HashMap<VolumeId, DriveAction>,
        cx: &mut Context<Self>,
    ) -> Self {
        // Subscribe first, then read: a change in between is in the
        // stream rather than lost.
        let mut changes = backend.changes();
        let snapshot = backend.snapshot();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watch_forwarder = tokio
            .spawn(async move {
                while let Some(snapshot) = changes.next().await {
                    if tx.send(snapshot).is_err() {
                        break;
                    }
                }
            })
            .abort_handle();
        let watch = cx.spawn(async move |this, cx| {
            while let Some(mut snapshot) = rx.recv().await {
                // A burst costs one rebuild.
                while let Ok(newer) = rx.try_recv() {
                    snapshot = newer;
                }
                if this
                    .update(cx, |menu, cx| menu.apply_snapshot(snapshot, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let items = build_items(&snapshot, &hotlist, home.as_deref());
        let cursor = current_item(&items, &panel_dir).unwrap_or(0);
        let current = current_item(&items, &panel_dir).map(|ix| items[ix].key.clone());
        Self {
            target,
            focus_handle: cx.focus_handle(),
            snapshot,
            hotlist,
            home,
            panel_dir,
            items,
            cursor,
            current,
            armed: true,
            pending,
            question: None,
            status: None,
            scroll: ScrollHandle::new(),
            _watch: watch,
            watch_forwarder,
        }
    }

    pub(crate) fn target(&self) -> PanelSide {
        self.target
    }

    #[cfg(test)]
    pub(crate) fn items(&self) -> &[DriveItem] {
        &self.items
    }

    #[cfg(test)]
    pub(crate) fn status(&self) -> Option<&str> {
        self.status.as_ref().map(SharedString::as_ref)
    }

    #[cfg(test)]
    pub(crate) fn is_pending(&self, id: &VolumeId) -> bool {
        self.pending.contains_key(id)
    }

    #[cfg(test)]
    pub(crate) fn is_asking(&self) -> bool {
        self.question.is_some()
    }

    #[cfg(test)]
    pub(crate) fn current_label(&self) -> Option<String> {
        let key = self.current.as_ref()?;
        self.items
            .iter()
            .find(|i| &i.key == key)
            .map(|i| i.label.to_string())
    }

    pub(crate) fn selected(&self) -> Option<&DriveItem> {
        self.items.get(self.cursor)
    }

    /// The actions in flight, from the workspace.
    pub(crate) fn set_pending(
        &mut self,
        pending: HashMap<VolumeId, DriveAction>,
        cx: &mut Context<Self>,
    ) {
        self.pending = pending;
        cx.notify();
    }

    /// The palette's `drive.unmount` / `drive.eject`: put the cursor on
    /// `id` and ask before doing anything.
    pub(crate) fn ask(
        &mut self,
        action: DriveAction,
        id: VolumeId,
        label: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = self
            .items
            .iter()
            .position(|i| i.key == ItemKey::Volume(id.clone()))
        {
            self.set_cursor(ix, cx);
        }
        self.question = Some(Question { action, id, label });
        cx.notify();
    }

    /// Puts the cursor on `ix` (clamped). Any move re-arms Delete.
    pub(crate) fn set_cursor(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            return;
        }
        self.cursor = ix.min(self.items.len() - 1);
        self.status = None;
        self.question = None;
        self.armed = true;
        self.scroll.scroll_to_item(self.child_index(self.cursor));
        cx.notify();
    }

    /// The child of the scrolled list that shows item `ix`: the Hotlist
    /// heading is a child too, before the first hotlist entry (there is
    /// always a Root row before it).
    fn child_index(&self, ix: usize) -> usize {
        ix + usize::from(self.items[ix].section == Section::Hotlist)
    }

    fn move_by(&mut self, delta: isize, cx: &mut Context<Self>) {
        let last = self.items.len().saturating_sub(1) as isize;
        let ix = (self.cursor as isize + delta).clamp(0, last);
        self.set_cursor(ix as usize, cx);
    }

    /// A new list from the backend: rebuilt, the cursor kept on the same
    /// entry if it is still there. If it is gone the cursor goes to Root
    /// and Delete / Shift+Delete wait for a cursor move, so a key meant
    /// for the drive that went away cannot act on another one.
    fn apply_snapshot(&mut self, snapshot: Arc<DrivesSnapshot>, cx: &mut Context<Self>) {
        let key = self.selected().map(|i| i.key.clone());
        self.snapshot = snapshot;
        self.items = build_items(&self.snapshot, &self.hotlist, self.home.as_deref());
        self.current =
            current_item(&self.items, &self.panel_dir).map(|ix| self.items[ix].key.clone());
        match key.and_then(|k| self.items.iter().position(|i| i.key == k)) {
            Some(ix) => self.cursor = ix,
            None => {
                self.cursor = 0;
                self.armed = false;
                self.question = None;
            }
        }
        if let Some(q) = &self.question
            && self.snapshot.volume(&q.id).is_none()
        {
            self.question = None;
        }
        cx.notify();
    }

    fn pending_for(&self, item: &DriveItem) -> Option<DriveAction> {
        match &item.key {
            ItemKey::Volume(id) => self.pending.get(id).copied(),
            _ => None,
        }
    }

    /// Enter: answer the question, or open the entry (mounting it first
    /// if need be).
    pub(crate) fn confirm(&mut self, cx: &mut Context<Self>) {
        if let Some(q) = self.question.take() {
            cx.emit(DriveMenuEvent::Request {
                action: q.action,
                id: q.id,
                label: q.label,
            });
            cx.notify();
            return;
        }
        let Some(item) = self.selected().cloned() else {
            return;
        };
        if self.pending_for(&item).is_some() {
            self.status = Some(WAIT_TEXT.into());
            cx.notify();
            return;
        }
        if let Some(path) = item.path {
            cx.emit(DriveMenuEvent::Open(path));
        } else if let (true, ItemKey::Volume(id)) = (item.can_mount, &item.key) {
            cx.emit(DriveMenuEvent::Request {
                action: DriveAction::Mount,
                id: id.clone(),
                label: item.label.to_string(),
            });
        } else {
            self.status = Some(
                format!(
                    "\u{201c}{}\u{201d} cannot be mounted from Duet.",
                    item.label
                )
                .into(),
            );
            cx.notify();
        }
    }

    /// Delete / Shift+Delete (and the footer buttons) on the selected
    /// entry.
    pub(crate) fn request(&mut self, action: DriveAction, cx: &mut Context<Self>) {
        let Some(item) = self.selected().cloned() else {
            return;
        };
        if !self.armed {
            self.status = Some("The drive you chose is gone. Choose one first.".into());
            cx.notify();
            return;
        }
        if self.pending_for(&item).is_some() {
            self.status = Some(WAIT_TEXT.into());
            cx.notify();
            return;
        }
        let allowed = match action {
            DriveAction::Mount => item.can_mount,
            DriveAction::Unmount => item.can_unmount,
            DriveAction::Eject => item.can_eject,
        };
        let ItemKey::Volume(id) = item.key.clone() else {
            self.status = Some(match item.section {
                Section::Hotlist => "Remove hotlist entries with Ctrl+D.".into(),
                Section::Drives => format!("\u{201c}{}\u{201d} is not a drive.", item.label).into(),
            });
            cx.notify();
            return;
        };
        if !allowed {
            let label = &item.label;
            self.status = Some(
                match action {
                    DriveAction::Mount => format!("\u{201c}{label}\u{201d} cannot be mounted."),
                    DriveAction::Unmount => {
                        format!("\u{201c}{label}\u{201d} cannot be unmounted from Duet.")
                    }
                    DriveAction::Eject => format!("\u{201c}{label}\u{201d} cannot be ejected."),
                }
                .into(),
            );
            cx.notify();
            return;
        }
        self.status = None;
        cx.emit(DriveMenuEvent::Request {
            action,
            id,
            label: item.label.to_string(),
        });
        cx.notify();
    }

    /// A typed letter: the next entry starting with it.
    fn type_char(&mut self, c: char, cx: &mut Context<Self>) -> bool {
        match type_ahead(&self.items, self.cursor, c) {
            Some(ix) => {
                self.set_cursor(ix, cx);
                true
            }
            None => false,
        }
    }

    /// Raw key-downs: Delete / Shift+Delete (never on auto-repeat) and
    /// type-ahead letters.
    fn on_key_down(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        let m = &event.keystroke.modifiers;
        if m.control || m.alt || m.platform || m.function {
            return;
        }
        if event.keystroke.key == "enter" && self.question.is_some() {
            cx.stop_propagation();
            if !event.is_held && !m.shift {
                self.confirm(cx);
            }
            return;
        }
        if event.keystroke.key == "delete" {
            cx.stop_propagation();
            if event.is_held {
                return;
            }
            let action = if m.shift {
                DriveAction::Eject
            } else {
                DriveAction::Unmount
            };
            self.request(action, cx);
            return;
        }
        let Some(text) = event.keystroke.key_char.as_deref() else {
            return;
        };
        let mut chars = text.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else {
            return;
        };
        if c.is_alphanumeric() && self.type_char(c, cx) {
            cx.stop_propagation();
        }
    }

    /// The hint under the list for the selected entry.
    fn hint(&self) -> SharedString {
        if let Some(q) = &self.question {
            let label = &q.label;
            return match q.action {
                DriveAction::Eject => format!(
                    "Eject \u{201c}{label}\u{201d}? Every volume on that drive is unmounted. \
                     Enter ejects, Esc cancels."
                ),
                _ => format!("Unmount \u{201c}{label}\u{201d}? Enter unmounts, Esc cancels."),
            }
            .into();
        }
        let Some(item) = self.selected() else {
            return "Esc closes".into();
        };
        if self.pending_for(item).is_some() {
            return WAIT_TEXT.into();
        }
        let open = if item.path.is_some() {
            "Enter opens"
        } else if item.can_mount {
            "Enter mounts and opens"
        } else {
            ""
        };
        let parts: Vec<&str> = [
            open,
            if item.can_unmount { "Del unmounts" } else { "" },
            if item.can_eject {
                "Shift+Del ejects"
            } else {
                ""
            },
            "a letter jumps",
            "Esc closes",
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
        parts.join(" \u{b7} ").into()
    }

    /// A line about the backend itself, when it is not simply working.
    fn backend_line(&self) -> Option<SharedString> {
        match &self.snapshot.udisks {
            BackendState::Unavailable(reason) => Some(
                format!(
                    "The disk service (udisks2) is not available: {reason}. Drives cannot be \
                     mounted, unmounted or ejected."
                )
                .into(),
            ),
            BackendState::Starting if self.snapshot.volumes.is_empty() => {
                Some("Looking for drives\u{2026}".into())
            }
            _ => None,
        }
    }

    fn pending_text(action: DriveAction) -> &'static str {
        match action {
            DriveAction::Mount => "Mounting\u{2026}",
            DriveAction::Unmount => "Unmounting\u{2026}",
            DriveAction::Eject => "Ejecting\u{2026}",
        }
    }
}

impl Render for DriveMenu {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = TokenPalette::current(cx);
        let mut rows = div()
            .id("drive-menu-rows")
            .flex()
            .flex_col()
            .flex_shrink()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll);
        let mut previous: Option<Section> = None;
        for (ix, item) in self.items.iter().enumerate() {
            if item.section == Section::Hotlist && previous != Some(Section::Hotlist) {
                rows = rows.child(
                    div()
                        .px_2()
                        .py_0p5()
                        .mt_1()
                        .bg(tokens.color.header_bg)
                        .text_color(tokens.color.header_fg)
                        .text_size(px(11.))
                        .child("Hotlist"),
                );
            }
            previous = Some(item.section);
            let selected = ix == self.cursor;
            let is_current = self.current.as_ref() == Some(&item.key);
            // Secondary text one step dimmer than the label, still AA
            // (`panel_fg_inactive` on `panel_bg_active`); on the cursor
            // row everything is `cursor_fg`.
            let (bg, fg, dim) = if selected {
                (
                    tokens.color.cursor_bg,
                    tokens.color.cursor_fg,
                    tokens.color.cursor_fg,
                )
            } else {
                (
                    tokens.color.panel_bg_active,
                    tokens.color.panel_fg_active,
                    tokens.color.panel_fg_inactive,
                )
            };
            let pending = self.pending_for(item).map(Self::pending_text);
            let location: SharedString = match pending {
                Some(text) => text.into(),
                None => item.location.clone(),
            };
            let location_fg = if pending.is_some() && !selected {
                tokens.color.warning_fg
            } else {
                dim
            };
            rows = rows.child(
                div()
                    .id(("drive-menu-row", ix))
                    .debug_selector(|| format!("drive-menu-row-{ix}"))
                    .flex()
                    .flex_row()
                    .gap_2()
                    .px_2()
                    .py_0p5()
                    .bg(bg)
                    .text_color(fg)
                    .cursor_pointer()
                    // The panel's own entry keeps a mark after the cursor
                    // moves off it.
                    .child(
                        div()
                            .w(px(10.))
                            .flex_shrink_0()
                            .when(is_current, |d| d.child("\u{25b8}")),
                    )
                    .child(
                        div()
                            .w(px(140.))
                            .flex_shrink_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(item.label.clone()),
                    )
                    .child(
                        div()
                            .w(px(64.))
                            .flex_shrink_0()
                            .text_color(dim)
                            .whitespace_nowrap()
                            .child(item.size.clone()),
                    )
                    .when(item.read_only && pending.is_none(), |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_color(dim)
                                .whitespace_nowrap()
                                .child("read-only"),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(location_fg)
                            .child(location),
                    )
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.set_cursor(ix, cx);
                        this.confirm(cx);
                    }))
                    // A right click only selects, for the footer buttons.
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _event, _window, cx| {
                            this.set_cursor(ix, cx);
                            cx.stop_propagation();
                        }),
                    ),
            );
        }

        let selected = self.selected();
        let can_unmount = selected.is_some_and(|i| i.can_unmount);
        let can_eject = selected.is_some_and(|i| i.can_eject);
        let asking = self.question.is_some() && self.status.is_none();
        let footer_line = self.status.clone().unwrap_or_else(|| self.hint());
        let backend_line = self.backend_line();
        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .px_1()
                .rounded_sm()
                .border_1()
                // A control's outline is a non-text indicator: 3:1 or
                // better against the card in both built-in themes.
                .border_color(tokens.color.panel_fg_inactive)
                .text_color(tokens.color.panel_fg_active)
                .cursor_pointer()
                .child(label)
        };

        div().key_context("PopupMenu").child(
            div()
                .id("drive-menu")
                .key_context(CONTEXT)
                .track_focus(&self.focus_handle)
                .occlude()
                .w(px(480.))
                .max_h(gpui::relative(0.9))
                .flex()
                .flex_col()
                .bg(tokens.color.panel_bg_active)
                .text_color(tokens.color.panel_fg_active)
                .border_1()
                .border_color(tokens.color.border_focus)
                .rounded_md()
                .shadow_lg()
                .on_action(cx.listener(|this, _: &DriveMenuUp, _, cx| this.move_by(-1, cx)))
                .on_action(cx.listener(|this, _: &DriveMenuDown, _, cx| this.move_by(1, cx)))
                .on_action(cx.listener(|this, _: &DriveMenuFirst, _, cx| this.set_cursor(0, cx)))
                .on_action(
                    cx.listener(|this, _: &DriveMenuLast, _, cx| this.set_cursor(usize::MAX, cx)),
                )
                .on_action(cx.listener(|this, _: &DriveMenuPageUp, _, cx| {
                    this.move_by(-(PAGE as isize), cx)
                }))
                .on_action(
                    cx.listener(|this, _: &DriveMenuPageDown, _, cx| {
                        this.move_by(PAGE as isize, cx)
                    }),
                )
                .on_action(cx.listener(|this, _: &DriveMenuConfirm, _, cx| {
                    // An answer to a question is read as a raw key-down
                    // (`on_key_down`), where auto-repeat can be told apart.
                    if this.question.is_some() {
                        cx.propagate();
                    } else {
                        this.confirm(cx);
                    }
                }))
                .on_action(
                    cx.listener(|_, _: &DriveMenuCancel, _, cx| cx.emit(DriveMenuEvent::Dismiss)),
                )
                .on_key_down(
                    cx.listener(|this, event: &gpui::KeyDownEvent, _window, cx| {
                        this.on_key_down(event, cx)
                    }),
                )
                .on_click_outside(
                    cx.listener(|_, _event, _window, cx| cx.emit(DriveMenuEvent::Dismiss)),
                )
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .bg(tokens.color.header_bg)
                        .text_color(tokens.color.header_fg)
                        .rounded_t_md()
                        .child(match self.target {
                            PanelSide::Left => "Drive for the left panel",
                            PanelSide::Right => "Drive for the right panel",
                        }),
                )
                .child(rows)
                .when_some(backend_line, |card, line| {
                    card.child(
                        div()
                            .px_2()
                            .py_0p5()
                            .text_size(px(11.))
                            .text_color(tokens.color.warning_fg)
                            .child(line),
                    )
                })
                // A question is not a hint: its own line at the card's text
                // size, in the main text colour.
                .when(asking, |card| {
                    card.child(
                        div()
                            .px_2()
                            .py_1()
                            .border_t_1()
                            .border_color(tokens.color.border_default)
                            .text_color(tokens.color.panel_fg_active)
                            .child(footer_line.clone()),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .border_t_1()
                        .border_color(tokens.color.border_default)
                        .text_size(px(11.))
                        .text_color(tokens.color.panel_fg_inactive)
                        .when(!asking, |bar| {
                            bar.child(div().flex_1().min_w_0().child(footer_line.clone()))
                        })
                        .when(asking, |bar| bar.child(div().flex_1()))
                        .when(can_unmount, |bar| {
                            bar.child(button("drive-menu-unmount", "Unmount").on_click(
                                cx.listener(|this, _event, _window, cx| {
                                    this.request(DriveAction::Unmount, cx)
                                }),
                            ))
                        })
                        .when(can_eject, |bar| {
                            bar.child(button("drive-menu-eject", "Eject").on_click(cx.listener(
                                |this, _event, _window, cx| this.request(DriveAction::Eject, cx),
                            )))
                        }),
                ),
        )
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use duet_platform::mounts::{VolumeActions, VolumeKind, VolumeOrigin};
    use tokio::sync::{oneshot, watch};

    use super::*;

    type Reply = oneshot::Receiver<Result<Option<PathBuf>, DriveError>>;

    pub(crate) struct FakeDrives {
        tx: watch::Sender<Arc<DrivesSnapshot>>,
        /// Answers for the next actions, in order; with none queued an
        /// action answers at once (mount: `/run/media/test/<id>`).
        replies: Mutex<VecDeque<Reply>>,
        /// Every action asked for: `"mount <id>"` and so on.
        pub(crate) calls: Mutex<Vec<String>>,
    }

    impl FakeDrives {
        pub(crate) fn new(volumes: Vec<Volume>) -> Arc<Self> {
            let (tx, _) = watch::channel(Arc::new(snapshot(volumes)));
            Arc::new(Self {
                tx,
                replies: Mutex::new(VecDeque::new()),
                calls: Mutex::new(Vec::new()),
            })
        }

        /// Replace the list, as a plug-in or removal would.
        pub(crate) fn publish(&self, volumes: Vec<Volume>) {
            self.tx.send_replace(Arc::new(snapshot(volumes)));
        }

        /// The next action waits until the returned sender answers.
        pub(crate) fn hold_next(&self) -> oneshot::Sender<Result<Option<PathBuf>, DriveError>> {
            let (tx, rx) = oneshot::channel();
            self.replies.lock().unwrap().push_back(rx);
            tx
        }

        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn reply(
            &self,
            what: &str,
            id: &VolumeId,
        ) -> BoxFuture<'static, Result<Option<PathBuf>, DriveError>> {
            self.calls.lock().unwrap().push(format!("{what} {id}"));
            let held = self.replies.lock().unwrap().pop_front();
            let default = if what == "mount" {
                Some(PathBuf::from(format!("/run/media/test/{id}")))
            } else {
                None
            };
            async move {
                match held {
                    Some(rx) => rx.await.unwrap_or(Err(DriveError::Cancelled)),
                    None => Ok(default),
                }
            }
            .boxed()
        }
    }

    impl DriveBackend for FakeDrives {
        fn snapshot(&self) -> Arc<DrivesSnapshot> {
            self.tx.borrow().clone()
        }

        fn changes(&self) -> BoxStream<'static, Arc<DrivesSnapshot>> {
            futures_util::stream::unfold(self.tx.subscribe(), |mut rx| async move {
                rx.changed().await.ok()?;
                let snapshot = rx.borrow_and_update().clone();
                Some((snapshot, rx))
            })
            .boxed()
        }

        fn mount(&self, id: &VolumeId) -> BoxFuture<'static, Result<PathBuf, DriveError>> {
            self.reply("mount", id)
                .map(|r| r.map(|p| p.unwrap_or_default()))
                .boxed()
        }

        fn unmount(&self, id: &VolumeId) -> BoxFuture<'static, Result<(), DriveError>> {
            self.reply("unmount", id).map(|r| r.map(|_| ())).boxed()
        }

        fn eject(&self, id: &VolumeId) -> BoxFuture<'static, Result<(), DriveError>> {
            self.reply("eject", id).map(|r| r.map(|_| ())).boxed()
        }
    }

    pub(crate) fn snapshot(volumes: Vec<Volume>) -> DrivesSnapshot {
        DrivesSnapshot {
            volumes,
            udisks: BackendState::Ready,
            mounts: BackendState::Ready,
        }
    }

    /// A removable udisks volume, mounted at `mount` if given.
    pub(crate) fn stick(id: &str, label: &str, mount: Option<&str>) -> Volume {
        let mounted = mount.is_some();
        Volume {
            id: VolumeId::new(id),
            label: label.to_owned(),
            kind: VolumeKind::Removable,
            origin: VolumeOrigin::Udisks,
            device: Some(PathBuf::from(format!("/dev/{id}"))),
            source: None,
            fs_type: Some("vfat".to_owned()),
            uuid: None,
            size: Some(16 * 1024 * 1024 * 1024),
            mount_points: mount.map(PathBuf::from).into_iter().collect(),
            read_only: false,
            system: false,
            drive: None,
            actions: VolumeActions {
                mount: !mounted,
                unmount: mounted,
                eject: true,
            },
        }
    }

    /// A mount the backend lists but does not manage (NFS, sshfs, ...).
    pub(crate) fn listed(id: &str, label: &str, mount: &str) -> Volume {
        Volume {
            kind: VolumeKind::Network,
            origin: VolumeOrigin::Mountinfo,
            device: None,
            actions: VolumeActions::default(),
            ..stick(id, label, Some(mount))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use duet_ops::{JobId, JobKind, Plan, PlanOptions};
    use duet_platform::mounts::{BusyHolder, BusyReport, HoldKind};
    use duet_types::{UnixPathBuf, VPath};
    use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};

    use super::fake::{FakeDrives, listed, snapshot, stick};
    use super::*;

    fn hot(path: &str) -> HotlistEntry {
        HotlistEntry {
            path: path.to_owned(),
            label: None,
        }
    }

    fn labels(items: &[DriveItem]) -> Vec<String> {
        items.iter().map(|i| i.label.to_string()).collect()
    }

    #[test]
    fn the_list_is_root_home_volumes_then_the_hotlist() {
        let mut root = listed("root", "System", "/");
        root.origin = duet_platform::mounts::VolumeOrigin::Udisks;
        let mut nas = listed("nas", "nas:/export", "/mnt/nas");
        nas.read_only = true;
        let snap = snapshot(vec![root, stick("sdb1", "STICK", None), nas]);
        let items = build_items(&snap, &[hot("/srv/projects")], Some(Path::new("/home/me")));
        assert_eq!(
            labels(&items),
            ["Root", "Home", "STICK", "nas:/export", "projects"],
            "the volume mounted at / is the Root row"
        );
        assert_eq!(items[2].location.as_ref(), "not mounted");
        assert_eq!(items[2].path, None);
        assert!(items[2].can_mount && !items[2].can_unmount && items[2].can_eject);
        assert_eq!(items[2].size.as_ref(), "16.0 GiB");
        assert_eq!(items[3].path.as_deref(), Some(Path::new("/mnt/nas")));
        assert!(items[3].read_only, "read-only has its own slot");
        assert_eq!(items[3].location.as_ref(), "/mnt/nas");
        assert!(
            !items[3].can_unmount && !items[3].can_eject,
            "a mount the backend does not manage offers no action"
        );
        assert_eq!(items[4].section, Section::Hotlist);
        assert_eq!(items[4].location.as_ref(), "/srv/projects");
    }

    #[test]
    fn eject_is_offered_only_where_the_backend_allows_it() {
        let mut v = stick("sda2", "Data", Some("/run/media/me/Data"));
        v.actions.eject = false;
        let items = build_items(&snapshot(vec![v]), &[], None);
        assert!(items[1].can_unmount);
        assert!(!items[1].can_eject);
    }

    #[test]
    fn type_ahead_cycles_through_entries_with_that_initial() {
        let snap = snapshot(vec![
            stick("a", "Backup", Some("/b1")),
            stick("b", "boot stick", Some("/b2")),
        ]);
        let items = build_items(&snap, &[], Some(Path::new("/home/me")));
        // Root, Home, Backup, boot stick
        assert_eq!(type_ahead(&items, 0, 'b'), Some(2));
        assert_eq!(type_ahead(&items, 2, 'B'), Some(3));
        assert_eq!(type_ahead(&items, 3, 'b'), Some(2), "wraps");
        assert_eq!(type_ahead(&items, 0, 'h'), Some(1));
        assert_eq!(type_ahead(&items, 0, 'z'), None);
    }

    #[test]
    fn the_current_entry_is_the_deepest_one_above_the_panel_folder() {
        let snap = snapshot(vec![stick("sdb1", "STICK", Some("/run/media/me/STICK"))]);
        let items = build_items(&snap, &[hot("/home/me/work")], Some(Path::new("/home/me")));
        let label =
            |dir: &str| current_item(&items, Path::new(dir)).map(|ix| items[ix].label.to_string());
        assert_eq!(label("/run/media/me/STICK/a").as_deref(), Some("STICK"));
        assert_eq!(
            label("/home/me/work/x").as_deref(),
            Some("Home"),
            "not a hotlist row"
        );
        assert_eq!(label("/etc").as_deref(), Some("Root"));
        assert_eq!(label("/run/media/me/STICKS").as_deref(), Some("Root"));
    }

    /// A table standing in for the filesystem: symlinks to resolve and
    /// the device of each path prefix.
    struct TableFs {
        links: Vec<(&'static str, &'static str)>,
        devs: Vec<(&'static str, u64)>,
    }

    impl ResolveFs for TableFs {
        fn canonicalize(&self, path: &Path) -> Option<PathBuf> {
            for (from, to) in &self.links {
                if let Ok(rest) = path.strip_prefix(from) {
                    return Some(Path::new(to).join(rest));
                }
            }
            Some(path.to_path_buf())
        }

        fn dev(&self, path: &Path) -> Option<u64> {
            self.devs
                .iter()
                .filter(|(p, _)| path.starts_with(p))
                .max_by_key(|(p, _)| p.len())
                .map(|(_, d)| *d)
        }
    }

    #[test]
    fn a_folder_reached_through_a_symlink_resolves_to_the_drive_it_is_on() {
        let snap = snapshot(vec![
            listed("root", "System", "/"),
            stick("sdb1", "STICK", Some("/run/media/me/STICK")),
            stick("sdc1", "OTHER", Some("/run/media/me/OTHER")),
        ]);
        let fs = TableFs {
            // A link on the stick that leads onto the other drive, and a
            // link in home that leads onto the stick.
            links: vec![
                ("/run/media/me/STICK/to-other", "/run/media/me/OTHER/x"),
                ("/home/me/photos", "/run/media/me/STICK/photos"),
            ],
            devs: vec![
                ("/", 1),
                ("/run/media/me/STICK", 2),
                ("/run/media/me/OTHER", 3),
            ],
        };
        let found = |dir: &str| resolve_volume(&snap, Path::new(dir), &fs);
        assert_eq!(
            found("/run/media/me/STICK/to-other/deeper"),
            Resolution::Found(VolumeId::new("sdc1")),
            "the link's own path says STICK; the folder is on OTHER"
        );
        assert_eq!(
            found("/home/me/photos/2026"),
            Resolution::Found(VolumeId::new("sdb1"))
        );
        assert_eq!(found("/etc"), Resolution::Found(VolumeId::new("root")));
    }

    #[test]
    fn a_folder_on_an_unlisted_nested_mount_is_on_no_volume() {
        let snap = snapshot(vec![stick("sdb1", "STICK", Some("/run/media/me/STICK"))]);
        let fs = TableFs {
            links: vec![],
            devs: vec![
                ("/", 1),
                ("/run/media/me/STICK", 2),
                // A tmpfs mounted inside the stick, not in the list.
                ("/run/media/me/STICK/tmp", 9),
            ],
        };
        assert_eq!(
            resolve_volume(&snap, Path::new("/run/media/me/STICK/tmp/x"), &fs),
            Resolution::NotOnVolume
        );
    }

    #[test]
    fn two_volumes_on_one_filesystem_are_ambiguous() {
        // A bind mount listed as a second volume of the same filesystem.
        let snap = snapshot(vec![
            stick("sdb1", "STICK", Some("/run/media/me/STICK")),
            listed("bind", "bound", "/run/media/me/STICK/sub"),
        ]);
        let fs = TableFs {
            links: vec![],
            devs: vec![("/", 1), ("/run/media/me/STICK", 2)],
        };
        assert_eq!(
            resolve_volume(&snap, Path::new("/run/media/me/STICK/sub/x"), &fs),
            Resolution::Ambiguous
        );
    }

    #[test]
    fn the_real_resolver_follows_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real = std::fs::canonicalize(&real).unwrap();
        let snap = snapshot(vec![stick("here", "HERE", Some(real.to_str().unwrap()))]);
        assert_eq!(
            resolve_volume(&snap, &link, &RealFs),
            Resolution::Found(VolumeId::new("here"))
        );
    }

    #[test]
    fn a_busy_unmount_names_the_holders_and_a_dismissed_prompt_says_nothing() {
        let err = DriveError::Busy {
            mount_point: PathBuf::from("/run/media/me/STICK"),
            report: BusyReport {
                holders: vec![BusyHolder {
                    pid: 42,
                    name: "vim".to_owned(),
                    kinds: BTreeSet::from([HoldKind::WorkingDirectory]),
                    is_self: false,
                }],
                truncated: false,
                incomplete: true,
            },
        };
        assert_eq!(
            failure_notice(DriveAction::Unmount, "STICK", &err).unwrap(),
            "Could not unmount \u{201c}STICK\u{201d}: /run/media/me/STICK is in use by vim \
             (PID 42), and possibly processes of other users. Close what is using it and try again."
        );
        assert_eq!(
            failure_notice(DriveAction::Mount, "STICK", &DriveError::Cancelled),
            None
        );
        assert_eq!(
            failure_notice(
                DriveAction::Eject,
                "STICK",
                &DriveError::Failed("nope.".into())
            )
            .unwrap(),
            "Could not eject \u{201c}STICK\u{201d}: nope."
        );
    }

    #[test]
    fn the_palette_never_offers_the_system_volume() {
        let mut root = stick("live", "Live USB", Some("/"));
        root.actions.unmount = true;
        root.actions.eject = true;
        assert!(!palette_may_act(&root, DriveAction::Eject));
        assert!(!palette_may_act(&root, DriveAction::Unmount));
        let mut boot = stick("efi", "EFI", Some("/boot/efi"));
        boot.system = true;
        assert!(!palette_may_act(&boot, DriveAction::Unmount));
        let usb = stick("sdb1", "STICK", Some("/run/media/me/STICK"));
        assert!(palette_may_act(&usb, DriveAction::Unmount));
        assert!(palette_may_act(&usb, DriveAction::Eject));
        assert_eq!(
            queue_check_failed(DriveAction::Unmount, "STICK"),
            "\u{201c}STICK\u{201d} was not unmounted: Duet could not check whether its own \
             operations use it."
        );
    }

    fn job(id: u64, state: JobState, source: &str, dest: &str) -> Job {
        let p = |s: &str| VPath::local(UnixPathBuf::new(s).unwrap());
        Job {
            id: JobId(id),
            kind: JobKind::Copy,
            plan: Arc::new(Plan::new(
                vec![Step::CopyFile {
                    source: p(source),
                    dest: p(dest),
                    size: 1,
                    conflict: None,
                }],
                PlanOptions::default(),
            )),
            state,
            priority: 0,
        }
    }

    #[test]
    fn an_unfinished_job_on_the_drive_stops_the_unmount() {
        let stick = vec![PathBuf::from("/run/media/me/STICK")];
        let paused = job(
            7,
            JobState::Paused { current_step: 0 },
            "/home/me/a",
            "/run/media/me/STICK/a",
        );
        let found = job_on_mounts(std::slice::from_ref(&paused), &stick).unwrap();
        assert_eq!(found.id, JobId(7));
        // The check it waits for needs the drive unmounted.
        let why = duet_ops::HeldFor::Check(Vec::new());
        let held = Job {
            state: JobState::Held { why },
            ..paused.clone()
        };
        assert_eq!(job_on_mounts(&[held], &stick), None);
        assert_eq!(
            job_refusal(DriveAction::Unmount, "STICK", &found),
            "\u{201c}STICK\u{201d} is not unmounted: Duet's Copy operation #7 uses it. Let it \
             finish or cancel it (Ctrl+O), then try again."
        );
        let elsewhere = job(8, JobState::Queued, "/home/me/a", "/home/me/b");
        assert!(job_on_mounts(&[elsewhere], &stick).is_none());
        let done = job(
            9,
            JobState::Terminal {
                outcome: duet_ops::JobOutcome::Completed,
                report: Default::default(),
            },
            "/run/media/me/STICK/a",
            "/home/me/a",
        );
        assert!(
            job_on_mounts(&[done], &stick).is_none(),
            "a finished job does not count"
        );
        let prefix = job(10, JobState::Queued, "/run/media/me/STICKS/a", "/home/me/a");
        assert!(
            job_on_mounts(&[prefix], &stick).is_none(),
            "component prefix only"
        );
    }

    #[test]
    fn an_eject_covers_every_mount_of_the_drive() {
        let drive = duet_platform::mounts::DriveInfo {
            id: duet_platform::mounts::DriveId::new("d"),
            vendor: String::new(),
            model: String::new(),
            connection_bus: "usb".into(),
            removable: true,
            ejectable: false,
            can_power_off: true,
        };
        let mut a = stick("sdb1", "A", Some("/run/media/me/A"));
        a.drive = Some(drive.clone());
        let mut b = stick("sdb2", "B", Some("/run/media/me/B"));
        b.drive = Some(drive);
        let snap = snapshot(vec![a, b]);
        assert_eq!(
            affected_mount_points(&snap, &VolumeId::new("sdb1"), DriveAction::Eject),
            [
                PathBuf::from("/run/media/me/A"),
                PathBuf::from("/run/media/me/B")
            ]
        );
        assert_eq!(
            affected_mount_points(&snap, &VolumeId::new("sdb1"), DriveAction::Unmount),
            [PathBuf::from("/run/media/me/A")]
        );
    }

    // ---- GPUI tests ----------------------------------------------------

    struct Harness {
        runtime: Option<tokio::runtime::Runtime>,
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            if let Some(rt) = self.runtime.take() {
                rt.shutdown_timeout(Duration::from_secs(1));
            }
        }
    }

    type Events = std::rc::Rc<std::cell::RefCell<Vec<DriveMenuEvent>>>;

    /// The window's root: holds the menu the way `Workspace` does.
    struct Host {
        menu: Option<Entity<DriveMenu>>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().children(self.menu.clone())
        }
    }

    fn open_at<'a>(
        cx: &'a mut TestAppContext,
        fake: Arc<FakeDrives>,
        hotlist: Vec<HotlistEntry>,
        panel_dir: &str,
    ) -> (
        Harness,
        Entity<DriveMenu>,
        &'a mut VisualTestContext,
        Events,
    ) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        cx.update(|cx| {
            duet_widgets::init(cx);
            duet_widgets::theme::TokenPalette::built_in(duet_widgets::theme::ThemeMode::Dark)
                .install(cx);
            bind_drive_menu_keys(cx);
        });
        let backend: Arc<dyn DriveBackend> = fake;
        let panel_dir = PathBuf::from(panel_dir);
        let (host, vcx) = cx.add_window_view(|_window, cx| {
            let menu = cx.new(|cx| {
                DriveMenu::new(
                    PanelSide::Right,
                    backend,
                    handle,
                    hotlist,
                    Some(PathBuf::from("/home/me")),
                    panel_dir,
                    HashMap::new(),
                    cx,
                )
            });
            Host { menu: Some(menu) }
        });
        let menu = host.read_with(vcx, |h, _| h.menu.clone().unwrap());
        let events: Events = Default::default();
        let sink = events.clone();
        vcx.update(|window, cx| {
            cx.subscribe(&menu, move |_, e: &DriveMenuEvent, _| {
                sink.borrow_mut().push(e.clone())
            })
            .detach();
            let focus = menu.read(cx).focus_handle.clone();
            window.focus(&focus);
        });
        let _ = vcx.update(|window, cx| window.draw(cx));
        (
            Harness {
                runtime: Some(runtime),
            },
            menu,
            vcx,
            events,
        )
    }

    fn open(
        cx: &mut TestAppContext,
        fake: Arc<FakeDrives>,
        hotlist: Vec<HotlistEntry>,
    ) -> (Harness, Entity<DriveMenu>, &mut VisualTestContext, Events) {
        open_at(cx, fake, hotlist, "/")
    }

    #[track_caller]
    fn wait(vcx: &mut VisualTestContext, mut cond: impl FnMut(&mut VisualTestContext) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            vcx.run_until_parked();
            let _ = vcx.update(|window, cx| window.draw(cx));
            if cond(vcx) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "condition not met in time"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn selected_label(menu: &Entity<DriveMenu>, vcx: &mut VisualTestContext) -> String {
        menu.read_with(vcx, |m, _| m.selected().unwrap().label.to_string())
    }

    fn request(action: DriveAction, id: &str, label: &str) -> DriveMenuEvent {
        DriveMenuEvent::Request {
            action,
            id: VolumeId::new(id),
            label: label.to_owned(),
        }
    }

    #[gpui::test]
    fn arrows_home_end_and_letters_move_the_cursor(cx: &mut TestAppContext) {
        let fake = FakeDrives::new(vec![
            stick("sdb1", "STICK", Some("/run/media/me/STICK")),
            stick("sdc1", "Camera", None),
        ]);
        let (_h, menu, vcx, _events) = open(cx, fake, vec![hot("/srv/work")]);
        assert_eq!(selected_label(&menu, vcx), "Root");
        vcx.simulate_keystrokes("down");
        assert_eq!(selected_label(&menu, vcx), "Home");
        vcx.simulate_keystrokes("end");
        assert_eq!(selected_label(&menu, vcx), "work");
        vcx.simulate_keystrokes("up");
        assert_eq!(selected_label(&menu, vcx), "Camera");
        vcx.simulate_keystrokes("home");
        assert_eq!(selected_label(&menu, vcx), "Root");
        vcx.simulate_keystrokes("up");
        assert_eq!(selected_label(&menu, vcx), "Root", "no wrap at the top");
        vcx.simulate_keystrokes("s");
        assert_eq!(selected_label(&menu, vcx), "STICK");
        vcx.simulate_keystrokes("c");
        assert_eq!(selected_label(&menu, vcx), "Camera");
        vcx.simulate_keystrokes("pagedown");
        assert_eq!(selected_label(&menu, vcx), "work");
    }

    #[gpui::test]
    fn the_cursor_starts_on_the_panel_drive_which_keeps_its_mark(cx: &mut TestAppContext) {
        let fake = FakeDrives::new(vec![stick("sdb1", "STICK", Some("/run/media/me/STICK"))]);
        let (_h, menu, vcx, _events) = open_at(cx, fake, vec![], "/run/media/me/STICK/photos");
        assert_eq!(selected_label(&menu, vcx), "STICK");
        vcx.simulate_keystrokes("home");
        assert_eq!(
            menu.read_with(vcx, |m, _| m.current_label()).as_deref(),
            Some("STICK")
        );
    }

    #[gpui::test]
    fn enter_opens_a_mounted_entry_or_asks_to_mount_and_esc_dismisses(cx: &mut TestAppContext) {
        let fake = FakeDrives::new(vec![
            stick("sdb1", "STICK", Some("/run/media/me/STICK")),
            stick("sdc1", "Camera", None),
        ]);
        let (_h, _menu, vcx, events) = open(cx, fake.clone(), vec![]);
        vcx.simulate_keystrokes("s enter");
        assert_eq!(
            events.borrow().last(),
            Some(&DriveMenuEvent::Open(PathBuf::from("/run/media/me/STICK")))
        );
        vcx.simulate_keystrokes("c enter");
        assert_eq!(
            events.borrow().last(),
            Some(&request(DriveAction::Mount, "sdc1", "Camera"))
        );
        assert!(fake.calls().is_empty(), "the menu itself runs nothing");
        vcx.simulate_keystrokes("escape");
        assert_eq!(events.borrow().last(), Some(&DriveMenuEvent::Dismiss));
    }

    #[gpui::test]
    fn a_pending_volume_shows_its_state_and_takes_no_second_request(cx: &mut TestAppContext) {
        let fake = FakeDrives::new(vec![stick("sdc1", "Camera", None)]);
        let (_h, menu, vcx, events) = open(cx, fake, vec![]);
        vcx.simulate_keystrokes("c");
        menu.update(vcx, |m, cx| {
            m.set_pending(
                HashMap::from([(VolumeId::new("sdc1"), DriveAction::Mount)]),
                cx,
            )
        });
        vcx.simulate_keystrokes("enter shift-delete");
        assert!(events.borrow().is_empty());
        assert_eq!(
            menu.read_with(vcx, |m, _| m.status().map(str::to_owned))
                .as_deref(),
            Some(WAIT_TEXT)
        );
    }

    #[gpui::test]
    fn the_list_follows_the_backend_and_keeps_the_cursor(cx: &mut TestAppContext) {
        let fake = FakeDrives::new(vec![stick("sdb1", "STICK", Some("/run/media/me/STICK"))]);
        let (_h, menu, vcx, _events) = open(cx, fake.clone(), vec![]);
        vcx.simulate_keystrokes("s");
        fake.publish(vec![
            stick("mmc0", "Card", None),
            stick("sdb1", "STICK", Some("/run/media/me/STICK")),
        ]);
        wait(vcx, |vcx| menu.read_with(vcx, |m, _| m.items().len() == 4));
        assert_eq!(
            selected_label(&menu, vcx),
            "STICK",
            "the cursor stays on its entry"
        );
    }

    #[gpui::test]
    fn when_the_selected_drive_goes_the_delete_keys_wait_for_a_new_choice(cx: &mut TestAppContext) {
        let fake = FakeDrives::new(vec![
            stick("sdb1", "STICK", Some("/run/media/me/STICK")),
            stick("sdc1", "TWO", Some("/run/media/me/TWO")),
        ]);
        let (_h, menu, vcx, events) = open(cx, fake.clone(), vec![]);
        vcx.simulate_keystrokes("s");
        // STICK powered off: gone from the list.
        fake.publish(vec![stick("sdc1", "TWO", Some("/run/media/me/TWO"))]);
        wait(vcx, |vcx| menu.read_with(vcx, |m, _| m.items().len() == 3));
        assert_eq!(selected_label(&menu, vcx), "Root");
        vcx.simulate_keystrokes("shift-delete delete");
        assert!(events.borrow().is_empty(), "nothing acts on another drive");
        assert!(menu.read_with(vcx, |m, _| m.status().is_some()));
        // Choosing again arms the keys.
        vcx.simulate_keystrokes("t delete");
        assert_eq!(
            events.borrow().as_slice(),
            [request(DriveAction::Unmount, "sdc1", "TWO")]
        );
    }

    #[gpui::test]
    fn a_held_delete_key_does_not_repeat(cx: &mut TestAppContext) {
        let fake = FakeDrives::new(vec![stick("sdb1", "STICK", Some("/run/media/me/STICK"))]);
        let (_h, _menu, vcx, events) = open(cx, fake, vec![]);
        vcx.simulate_keystrokes("s");
        let held = gpui::KeyDownEvent {
            keystroke: gpui::Keystroke::parse("delete").unwrap(),
            is_held: true,
        };
        vcx.simulate_event(held);
        assert!(events.borrow().is_empty());
    }

    #[gpui::test]
    fn delete_and_shift_delete_ask_only_for_what_the_backend_allows(cx: &mut TestAppContext) {
        let mut fixed = stick("sda2", "Data", Some("/run/media/me/Data"));
        fixed.actions.eject = false;
        let fake = FakeDrives::new(vec![
            stick("sdb1", "STICK", Some("/run/media/me/STICK")),
            fixed,
            listed("nas", "nas", "/mnt/nas"),
        ]);
        let (_h, menu, vcx, events) = open(cx, fake, vec![hot("/srv/work")]);
        let status = |menu: &Entity<DriveMenu>, vcx: &mut VisualTestContext| {
            menu.read_with(vcx, |m, _| m.status().map(str::to_owned))
        };

        vcx.simulate_keystrokes("n delete");
        assert_eq!(
            status(&menu, vcx).as_deref(),
            Some("\u{201c}nas\u{201d} cannot be unmounted from Duet.")
        );
        vcx.simulate_keystrokes("w delete");
        assert_eq!(
            status(&menu, vcx).as_deref(),
            Some("Remove hotlist entries with Ctrl+D.")
        );
        vcx.simulate_keystrokes("d shift-delete");
        assert!(
            events.borrow().is_empty(),
            "eject is never asked where it is not allowed"
        );
        vcx.simulate_keystrokes("delete s shift-delete");
        assert_eq!(
            events.borrow().as_slice(),
            [
                request(DriveAction::Unmount, "sda2", "Data"),
                request(DriveAction::Eject, "sdb1", "STICK"),
            ]
        );
    }

    #[gpui::test]
    fn a_right_click_selects_a_row_without_opening_it(cx: &mut TestAppContext) {
        let fake = FakeDrives::new(vec![stick("sdb1", "STICK", Some("/run/media/me/STICK"))]);
        let (_h, menu, vcx, events) = open(cx, fake, vec![]);
        let bounds = vcx
            .debug_bounds("drive-menu-row-2")
            .expect("the STICK row is drawn");
        vcx.simulate_mouse_down(bounds.center(), MouseButton::Right, Default::default());
        vcx.simulate_mouse_up(bounds.center(), MouseButton::Right, Default::default());
        assert_eq!(selected_label(&menu, vcx), "STICK");
        assert!(events.borrow().is_empty());
    }

    #[gpui::test]
    fn a_question_is_answered_with_enter_or_dismissed_with_esc(cx: &mut TestAppContext) {
        let fake = FakeDrives::new(vec![stick("sdb1", "STICK", Some("/run/media/me/STICK"))]);
        let (_h, menu, vcx, events) = open(cx, fake, vec![]);
        menu.update(vcx, |m, cx| {
            m.ask(
                DriveAction::Eject,
                VolumeId::new("sdb1"),
                "STICK".into(),
                cx,
            )
        });
        assert_eq!(selected_label(&menu, vcx), "STICK");
        assert!(menu.read_with(vcx, |m, _| m.is_asking()));
        vcx.simulate_keystrokes("enter");
        assert_eq!(
            events.borrow().as_slice(),
            [request(DriveAction::Eject, "sdb1", "STICK")]
        );
        menu.update(vcx, |m, cx| {
            m.ask(
                DriveAction::Unmount,
                VolumeId::new("sdb1"),
                "STICK".into(),
                cx,
            )
        });
        vcx.simulate_keystrokes("escape");
        assert_eq!(events.borrow().last(), Some(&DriveMenuEvent::Dismiss));
    }
}
