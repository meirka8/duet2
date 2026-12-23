// SPDX-License-Identifier: MIT
//! Volumes and mounts for the drive bar (T-6.1.14, FR-NAV-11, FR-VFS-07).
//!
//! [`Drives`] merges three sources into one list of [`Volume`]s and
//! publishes a new [`DrivesSnapshot`] whenever that list changes:
//!
//! - **udisks2** over D-Bus ([`udisks`]): block devices with a filesystem,
//!   their drives, and the mount / unmount / eject / power-off actions.
//!   ADR-005: Duet talks to udisks directly, not through GIO.
//! - **`/proc/self/mountinfo`** ([`mountinfo`]): the live mount table,
//!   watched with `POLLPRI` (no polling loop). Mounts udisks does not know
//!   (NFS, CIFS, sshfs and other FUSE mounts, everything when udisks is
//!   absent) come from here, with kernel plumbing filtered out.
//! - **GVFS** ([`gvfs`]): the per-mount directories `gvfsd-fuse` exposes
//!   under `$XDG_RUNTIME_DIR/gvfs`, re-read when the mount table changes or
//!   GVFS's mount tracker signals on the session bus.
//!
//! Everything runs as tasks on the Tokio runtime handed to
//! [`Drives::start`] (the core runtime); [`Drives::start`] itself does no
//! I/O, so the UI thread may call it. Blocking reads (`/proc`, the GVFS
//! FUSE directory) go through `spawn_blocking`. No zbus type appears in
//! this module's public API.

pub mod busy;
pub mod gvfs;
pub mod mountinfo;
mod udisks;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{FutureExt, StreamExt};
use tokio::runtime::Handle;
use tokio::sync::{Notify, OnceCell, mpsc, watch};
use tokio::task::{AbortHandle, JoinHandle};

pub use busy::{BusyHolder, BusyReport, HoldKind};
use gvfs::{GvfsKind, GvfsMount};
use mountinfo::{MountEntry, MountinfoWatcher};
use udisks::{CallFailure, UdisksVolume};

/// Longest display string produced by [`display_text`], in characters.
const MAX_DISPLAY_CHARS: usize = 256;
/// A GVFS directory listing that takes longer than this is abandoned (the
/// FUSE daemon is hung); the previous list stays.
const GVFS_LIST_TIMEOUT: Duration = Duration::from_secs(3);
/// After a change notification, wait this long before re-reading, so a
/// burst of notifications costs one re-read (well inside the 1 s AC).
const SETTLE: Duration = Duration::from_millis(75);

/// Make an untrusted string safe to show: control characters and Unicode
/// bidi overrides/isolates (which can disguise text, e.g. a label that
/// renders as `txt.exe`) are dropped, and the length is capped. Filesystem
/// labels, drive models and process names all pass through here.
pub fn display_text(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    // Bidi marks, embeddings, overrides and isolates.
                    '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        // Zero-width space/joiners and the BOM: invisible
                        // padding that makes two labels look identical.
                        | '\u{200B}'..='\u{200D}' | '\u{FEFF}'
                        // Line and paragraph separators.
                        | '\u{2028}' | '\u{2029}'
                        // Tag characters (invisible, used to smuggle text).
                        | '\u{E0000}'..='\u{E007F}'
                )
        })
        .take(MAX_DISPLAY_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Stable identity of a volume while it exists. Opaque: compare and pass
/// back to [`Drives`], do not parse.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VolumeId(String);

impl VolumeId {
    /// An id from a string: for test doubles of [`Drives`] (the drive
    /// menu's tests), or one read back from a persisted [`Self::as_str`].
    /// An id that names no volume in the current list is answered with
    /// [`DriveError::UnknownVolume`].
    #[doc(hidden)]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The id as a string (for logs and persisted UI state).
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for VolumeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

const UDISKS_ID_PREFIX: &str = "udisks2:";

/// Stable identity of a physical drive (several volumes can share one).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DriveId(String);

impl DriveId {
    /// An id from a string, for test doubles of [`Drives`]; names no real
    /// drive.
    #[doc(hidden)]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The id as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What kind of volume, for the icon and the grouping in the drive bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum VolumeKind {
    /// An internal disk partition (or any local mount udisks does not
    /// describe).
    Fixed,
    /// USB stick, SD card, external disk.
    Removable,
    /// CD/DVD/BD.
    Optical,
    /// Phone or camera (MTP/PTP through GVFS).
    MediaDevice,
    /// NFS, CIFS/SMB, sshfs, GVFS network mounts.
    Network,
    /// Other FUSE mounts.
    Fuse,
    /// A loop device (a mounted image file).
    Loop,
    /// Anything else.
    Other,
}

/// Where a volume was learnt from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VolumeOrigin {
    /// udisks2: actions are available.
    Udisks,
    /// The mount table only: listed, not managed.
    Mountinfo,
    /// A GVFS mount, reached through `gvfsd-fuse`.
    Gvfs,
}

/// The drive a volume lives on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    /// Identity, shared by every volume on the drive.
    pub id: DriveId,
    /// Vendor, display-safe.
    pub vendor: String,
    /// Model, display-safe.
    pub model: String,
    /// Connection bus as udisks names it (`usb`, `sdio`, `ata`, ...).
    pub connection_bus: String,
    /// Removable hardware or media.
    pub removable: bool,
    /// The drive takes ejectable media (optical, some card readers).
    pub ejectable: bool,
    /// The drive can be powered off (USB disks and sticks).
    pub can_power_off: bool,
}

/// What can be done with a volume right now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VolumeActions {
    /// [`Drives::mount`] applies.
    pub mount: bool,
    /// [`Drives::unmount`] applies.
    pub unmount: bool,
    /// [`Drives::eject`] applies (eject media or power the drive off).
    pub eject: bool,
}

/// One entry of the drive list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Identity.
    pub id: VolumeId,
    /// Display label (filesystem label, GVFS host, mount point name...).
    pub label: String,
    /// Classification.
    pub kind: VolumeKind,
    /// Source.
    pub origin: VolumeOrigin,
    /// Block device node (`/dev/sdb1`), when there is one.
    pub device: Option<PathBuf>,
    /// The mount source for non-block mounts (`nas:/export`,
    /// `me@host:/srv`), display-safe.
    pub source: Option<String>,
    /// Filesystem type (`ext4`, `vfat`, `nfs4`, `fuse.sshfs`).
    pub fs_type: Option<String>,
    /// Filesystem UUID.
    pub uuid: Option<String>,
    /// Size in bytes, when known.
    pub size: Option<u64>,
    /// Where it is mounted; empty when not mounted. The first entry is the
    /// one to navigate to.
    pub mount_points: Vec<PathBuf>,
    /// Mounted read-only, or a read-only device.
    pub read_only: bool,
    /// udisks flags it as a system volume (`/boot/efi`, the root disk).
    pub system: bool,
    /// The drive, for udisks volumes.
    pub drive: Option<DriveInfo>,
    /// Available actions.
    pub actions: VolumeActions,
}

impl Volume {
    /// The mount point to navigate to, if mounted.
    pub fn mount_point(&self) -> Option<&Path> {
        self.mount_points.first().map(PathBuf::as_path)
    }
}

/// State of one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendState {
    /// Not read yet.
    Starting,
    /// Read and being watched.
    Ready,
    /// Turned off by configuration.
    Disabled,
    /// Could not be used; the reason, display-safe.
    Unavailable(String),
}

/// Everything the drive bar needs at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrivesSnapshot {
    /// The volumes, in display order.
    pub volumes: Vec<Volume>,
    /// udisks2 availability (without it, nothing can be mounted).
    pub udisks: BackendState,
    /// The mount table.
    pub mounts: BackendState,
}

impl DrivesSnapshot {
    /// Find a volume by id.
    pub fn volume(&self, id: &VolumeId) -> Option<&Volume> {
        self.volumes.iter().find(|v| &v.id == id)
    }
}

/// A failed drive action.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DriveError {
    /// The id is not in the current list (it went away).
    #[error("the volume is no longer present")]
    UnknownVolume,
    /// The action does not apply to this volume.
    #[error("this volume cannot be {0}")]
    NotSupported(&'static str),
    /// udisks2 cannot be reached.
    #[error("the disk service (udisks2) is not available: {0}")]
    Unavailable(String),
    /// The mount is in use. `report` lists who holds it.
    #[error("{}", busy_message(mount_point, report))]
    Busy {
        /// The mount point that could not be unmounted.
        mount_point: PathBuf,
        /// Processes found holding it.
        report: BusyReport,
    },
    /// Ejecting or powering off failed because the drive is still in use
    /// after its listed filesystems were unmounted: an open encrypted
    /// container, active swap, or a mount Duet does not list.
    #[error("the drive is still in use (encrypted container, swap, or another mount)")]
    DriveBusy,
    /// Authorization (polkit) was refused or dismissed.
    #[error("not authorized")]
    NotAuthorized,
    /// Already mounted.
    #[error("the volume is already mounted")]
    AlreadyMounted,
    /// Not mounted.
    #[error("the volume is not mounted")]
    NotMounted,
    /// The user cancelled (e.g. the authentication dialog).
    #[error("cancelled")]
    Cancelled,
    /// udisks did not answer in time.
    #[error("the disk service did not answer in time")]
    TimedOut,
    /// Any other failure, with udisks' message (display-safe).
    #[error("{0}")]
    Failed(String),
}

fn busy_message(mount_point: &Path, report: &BusyReport) -> String {
    let mut msg = format!("{} is in use", mount_point.display());
    if report.holders.is_empty() {
        msg.push_str(if report.incomplete {
            " (by a process Duet is not allowed to inspect)"
        } else {
            ""
        });
        return msg;
    }
    let names: Vec<String> = report
        .holders
        .iter()
        .map(|h| {
            let name = if h.is_self {
                "Duet".to_owned()
            } else if h.name.is_empty() {
                "process".to_owned()
            } else {
                h.name.clone()
            };
            format!("{name} (PID {})", h.pid)
        })
        .collect();
    msg.push_str(" by ");
    msg.push_str(&names.join(", "));
    if report.truncated {
        msg.push_str(" and others");
    } else if report.incomplete {
        msg.push_str(", and possibly processes of other users");
    }
    msg
}

/// Where udisks2 is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UdisksSource {
    /// The system bus (production).
    System,
    /// A specific bus address (tests: a private `dbus-daemon`).
    Address(String),
    /// Do not use udisks.
    Disabled,
}

/// Where to listen for GVFS mount-tracker signals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GvfsSignalSource {
    /// The session bus.
    Session,
    /// A specific bus address.
    Address(String),
    /// Do not listen (the GVFS list is still re-read on mount changes).
    Disabled,
}

/// Configuration of [`Drives`]. `Default` is the production setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrivesConfig {
    /// The mount table to read and watch.
    pub mountinfo_path: PathBuf,
    /// udisks2.
    pub udisks: UdisksSource,
    /// The GVFS FUSE directory; `None` disables GVFS discovery.
    pub gvfs_dir: Option<PathBuf>,
    /// GVFS change signals.
    pub gvfs_signals: GvfsSignalSource,
}

impl Default for DrivesConfig {
    fn default() -> Self {
        Self {
            mountinfo_path: PathBuf::from("/proc/self/mountinfo"),
            udisks: UdisksSource::System,
            gvfs_dir: gvfs::default_gvfs_dir(),
            gvfs_signals: GvfsSignalSource::Session,
        }
    }
}

/// A stream of snapshots.
#[derive(Debug, Clone)]
pub struct DrivesSubscription {
    rx: watch::Receiver<Arc<DrivesSnapshot>>,
}

impl DrivesSubscription {
    /// The latest snapshot.
    pub fn current(&self) -> Arc<DrivesSnapshot> {
        self.rx.borrow().clone()
    }

    /// Wait for the next change; `None` once the service has stopped.
    pub async fn changed(&mut self) -> Option<Arc<DrivesSnapshot>> {
        self.rx.changed().await.ok()?;
        Some(self.rx.borrow_and_update().clone())
    }
}

/// The drives service. Cheap to clone; the background tasks stop when the
/// last clone is dropped.
#[derive(Debug, Clone)]
pub struct Drives {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    rx: watch::Receiver<Arc<DrivesSnapshot>>,
    udisks: Option<udisks::Bus>,
    conn: Arc<OnceCell<zbus::Connection>>,
    tasks: Vec<AbortHandle>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

enum Update {
    Mounts(Result<Vec<MountEntry>, String>),
    Udisks(Result<Vec<UdisksVolume>, String>),
    Gvfs(Vec<GvfsMount>),
}

impl Drives {
    /// Start the service on `runtime`. Returns at once; the first snapshot
    /// has every source in [`BackendState::Starting`] (or `Disabled`).
    pub fn start(runtime: &Handle, config: DrivesConfig) -> Self {
        let udisks_bus = match &config.udisks {
            UdisksSource::System => Some(udisks::Bus::System),
            UdisksSource::Address(a) => Some(udisks::Bus::Address(a.clone())),
            UdisksSource::Disabled => None,
        };
        let state = State {
            mounts: Vec::new(),
            mounts_state: BackendState::Starting,
            udisks: Vec::new(),
            udisks_state: if udisks_bus.is_some() {
                BackendState::Starting
            } else {
                BackendState::Disabled
            },
            gvfs: Vec::new(),
        };
        let (snap_tx, snap_rx) = watch::channel(Arc::new(state.snapshot()));
        let (tx, rx) = mpsc::channel(64);
        let conn = Arc::new(OnceCell::new());
        let kick = Arc::new(Notify::new());
        let mut tasks = vec![
            runtime
                .spawn(coordinator(rx, snap_tx, state))
                .abort_handle(),
            runtime
                .spawn(mountinfo_task(
                    config.mountinfo_path.clone(),
                    tx.clone(),
                    kick.clone(),
                ))
                .abort_handle(),
        ];
        if let Some(bus) = udisks_bus.clone() {
            tasks.push(
                runtime
                    .spawn(udisks_task(bus, conn.clone(), tx.clone()))
                    .abort_handle(),
            );
        }
        if let Some(dir) = config.gvfs_dir.clone() {
            tasks.push(
                runtime
                    .spawn(gvfs_task(dir, tx.clone(), kick.clone()))
                    .abort_handle(),
            );
            if config.gvfs_signals != GvfsSignalSource::Disabled {
                tasks.push(
                    runtime
                        .spawn(gvfs_signal_task(config.gvfs_signals.clone(), kick))
                        .abort_handle(),
                );
            }
        }
        drop(tx);
        Self {
            inner: Arc::new(Inner {
                rx: snap_rx,
                udisks: udisks_bus,
                conn,
                tasks,
            }),
        }
    }

    /// The latest snapshot.
    pub fn snapshot(&self) -> Arc<DrivesSnapshot> {
        self.inner.rx.borrow().clone()
    }

    /// Subscribe to changes. The subscription's first
    /// [`DrivesSubscription::changed`] waits for the next change after
    /// this call.
    pub fn subscribe(&self) -> DrivesSubscription {
        let mut rx = self.inner.rx.clone();
        rx.mark_unchanged();
        DrivesSubscription { rx }
    }

    /// Mount a udisks volume; returns where it was mounted. udisks picks
    /// the mount point (`/run/media/$USER/<label>`) and asks polkit if
    /// needed. Must be awaited on the core runtime.
    pub async fn mount(&self, id: &VolumeId) -> Result<PathBuf, DriveError> {
        let vol = self.udisks_volume(id)?;
        if !vol.mount_points.is_empty() {
            return Err(DriveError::AlreadyMounted);
        }
        if !vol.actions.mount {
            return Err(DriveError::NotSupported("mounted"));
        }
        let conn = self.connection().await?;
        let object = object_path(&vol.id)?;
        match udisks::mount(&conn, object).await {
            Ok(path) => Ok(path),
            Err(f) => Err(failure(f, &vol).await),
        }
    }

    /// Unmount a udisks volume. A busy mount comes back as
    /// [`DriveError::Busy`] listing the processes holding it.
    pub async fn unmount(&self, id: &VolumeId) -> Result<(), DriveError> {
        let vol = self.udisks_volume(id)?;
        if vol.mount_points.is_empty() {
            return Err(DriveError::NotMounted);
        }
        if !vol.actions.unmount {
            return Err(DriveError::NotSupported("unmounted"));
        }
        let conn = self.connection().await?;
        self.unmount_on(&conn, &vol).await
    }

    /// Eject a volume's drive: unmount every mounted volume on it, then
    /// eject the media (optical, card readers) or power the drive off (USB
    /// sticks and disks), whichever the drive supports.
    pub async fn eject(&self, id: &VolumeId) -> Result<(), DriveError> {
        let vol = self.udisks_volume(id)?;
        let Some(drive) = vol.drive.clone().filter(|_| vol.actions.eject) else {
            return Err(DriveError::NotSupported("ejected"));
        };
        let siblings: Vec<Volume> = self
            .snapshot()
            .volumes
            .iter()
            .filter(|v| {
                v.origin == VolumeOrigin::Udisks
                    && v.drive.as_ref().map(|d| &d.id) == Some(&drive.id)
                    && !v.mount_points.is_empty()
            })
            .cloned()
            .collect();
        // A drive carrying `/` or another system mount is never ejected,
        // and nothing on it is unmounted trying (re-checked here against
        // the current snapshot, not only the flag the caller saw).
        if siblings.iter().any(|s| !s.actions.unmount) {
            return Err(DriveError::NotSupported("ejected"));
        }
        let conn = self.connection().await?;
        for sibling in &siblings {
            match self.unmount_on(&conn, sibling).await {
                Ok(()) | Err(DriveError::NotMounted) => {}
                Err(e) => return Err(e),
            }
        }
        let path = drive.id.as_str();
        let result = if drive.ejectable {
            udisks::eject(&conn, path).await
        } else {
            udisks::power_off(&conn, path).await
        };
        match result {
            Ok(()) => Ok(()),
            // Every listed filesystem is unmounted by now: what holds the
            // drive is something the list does not show, so a /proc scan
            // of mount points would name the wrong culprit.
            Err(CallFailure::Busy) => Err(DriveError::DriveBusy),
            Err(f) => Err(failure(f, &vol).await),
        }
    }

    async fn unmount_on(&self, conn: &zbus::Connection, vol: &Volume) -> Result<(), DriveError> {
        match udisks::unmount(conn, object_path(&vol.id)?).await {
            Ok(()) => Ok(()),
            Err(f) => Err(failure(f, vol).await),
        }
    }

    fn udisks_volume(&self, id: &VolumeId) -> Result<Volume, DriveError> {
        let snap = self.snapshot();
        let vol = snap.volume(id).ok_or(DriveError::UnknownVolume)?;
        if vol.origin != VolumeOrigin::Udisks {
            return Err(DriveError::NotSupported("managed here"));
        }
        Ok(vol.clone())
    }

    async fn connection(&self) -> Result<zbus::Connection, DriveError> {
        let Some(bus) = &self.inner.udisks else {
            return Err(DriveError::Unavailable("turned off".to_owned()));
        };
        self.inner
            .conn
            .get_or_try_init(|| udisks::connect(bus))
            .await
            .cloned()
            .map_err(|e| DriveError::Unavailable(display_text(&e.to_string())))
    }
}

fn object_path(id: &VolumeId) -> Result<&str, DriveError> {
    id.0.strip_prefix(UDISKS_ID_PREFIX)
        .ok_or(DriveError::NotSupported("managed here"))
}

/// Turn a udisks failure into a [`DriveError`]; a busy mount gets its
/// holders from a `/proc` scan of each of the volume's mount points.
async fn failure(f: CallFailure, vol: &Volume) -> DriveError {
    match f {
        CallFailure::Busy => {
            let mount_points = vol.mount_points.clone();
            let Some(first) = mount_points.first().cloned() else {
                return DriveError::Busy {
                    mount_point: PathBuf::new(),
                    report: BusyReport::default(),
                };
            };
            let report = tokio::task::spawn_blocking(move || {
                let mut merged = BusyReport::default();
                let mut by_pid: BTreeMap<u32, BusyHolder> = BTreeMap::new();
                for mp in &mount_points {
                    let r = busy::scan_mount_holders(mp);
                    merged.incomplete |= r.incomplete;
                    merged.truncated |= r.truncated;
                    for h in r.holders {
                        by_pid
                            .entry(h.pid)
                            .and_modify(|e| e.kinds.extend(h.kinds.iter().copied()))
                            .or_insert(h);
                    }
                }
                merged.holders = by_pid.into_values().collect();
                merged
            })
            .await
            .unwrap_or_else(|_| BusyReport {
                incomplete: true,
                ..BusyReport::default()
            });
            DriveError::Busy {
                mount_point: first,
                report,
            }
        }
        CallFailure::NotAuthorized => DriveError::NotAuthorized,
        CallFailure::AlreadyMounted => DriveError::AlreadyMounted,
        CallFailure::NotMounted => DriveError::NotMounted,
        CallFailure::Cancelled => DriveError::Cancelled,
        CallFailure::TimedOut => DriveError::TimedOut,
        CallFailure::Other(msg) => DriveError::Failed(msg),
    }
}

// ---------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------

struct State {
    mounts: Vec<MountEntry>,
    mounts_state: BackendState,
    udisks: Vec<UdisksVolume>,
    udisks_state: BackendState,
    gvfs: Vec<GvfsMount>,
}

impl State {
    fn apply(&mut self, update: Update) {
        match update {
            Update::Mounts(Ok(entries)) => {
                self.mounts = entries;
                self.mounts_state = BackendState::Ready;
            }
            Update::Mounts(Err(e)) => {
                self.mounts.clear();
                self.mounts_state = BackendState::Unavailable(e);
            }
            Update::Udisks(Ok(volumes)) => {
                self.udisks = volumes;
                self.udisks_state = BackendState::Ready;
            }
            Update::Udisks(Err(e)) => {
                // Stale udisks entries would offer actions that cannot
                // work; the mount table still lists what is mounted.
                self.udisks.clear();
                self.udisks_state = BackendState::Unavailable(e);
            }
            Update::Gvfs(list) => self.gvfs = list,
        }
    }

    fn snapshot(&self) -> DrivesSnapshot {
        DrivesSnapshot {
            volumes: merge(&self.mounts, &self.udisks, &self.gvfs),
            udisks: self.udisks_state.clone(),
            mounts: self.mounts_state.clone(),
        }
    }
}

async fn coordinator(
    mut rx: mpsc::Receiver<Update>,
    tx: watch::Sender<Arc<DrivesSnapshot>>,
    mut state: State,
) {
    while let Some(update) = rx.recv().await {
        state.apply(update);
        // Coalesce whatever else is already queued into one snapshot.
        while let Ok(update) = rx.try_recv() {
            state.apply(update);
        }
        let snap = state.snapshot();
        tx.send_if_modified(|cur| {
            if **cur == snap {
                false
            } else {
                *cur = Arc::new(snap);
                true
            }
        });
    }
}

async fn mountinfo_task(path: PathBuf, tx: mpsc::Sender<Update>, gvfs_kick: Arc<Notify>) {
    let mut watcher = match MountinfoWatcher::new(&path) {
        Ok(w) => w,
        Err(e) => {
            let msg = format!("{}: {e}", path.display());
            let _ = tx.send(Update::Mounts(Err(display_text(&msg)))).await;
            return;
        }
    };
    loop {
        // The descriptor is registered before this read, so a change that
        // lands between the read and the wait still wakes the wait.
        let read = watcher
            .read()
            .await
            .map_err(|e| display_text(&e.to_string()));
        if tx.send(Update::Mounts(read)).await.is_err() {
            return;
        }
        // `gvfsd-fuse` coming or going changes what the GVFS dir holds.
        gvfs_kick.notify_one();
        if let Err(e) = watcher.changed().await {
            tracing::warn!(%e, "mountinfo watch failed; mount changes will not be noticed");
            return;
        }
        // Let a burst of mount changes (a container starting, a disk with
        // many partitions) settle into one re-read.
        tokio::time::sleep(SETTLE).await;
        watcher.clear_pending();
    }
}

async fn udisks_task(
    bus: udisks::Bus,
    conn: Arc<OnceCell<zbus::Connection>>,
    tx: mpsc::Sender<Update>,
) {
    let unavailable = |e: String| Update::Udisks(Err(display_text(&e)));
    let conn = match conn.get_or_try_init(|| udisks::connect(&bus)).await {
        Ok(c) => c.clone(),
        Err(e) => {
            let _ = tx.send(unavailable(e.to_string())).await;
            return;
        }
    };
    // Subscribe before the first fetch so no change falls between them.
    let (mut changes, mut owner) = match udisks::change_streams(&conn).await {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(unavailable(e.to_string())).await;
            return;
        }
    };
    // Only signals from the connection that currently owns udisks' name
    // count; any other peer on the bus can emit a signal with udisks'
    // path and interface. The owner is learnt now and then followed
    // through NameOwnerChanged, itself accepted only from the bus daemon.
    let mut owner_name = udisks::name_owner(&conn).await;

    // The signal streams are drained *while* a fetch is in flight, not
    // only between fetches: zbus's reader waits for room in a full stream
    // before it reads further, so a burst larger than the stream's queue
    // during `GetManagedObjects` would otherwise hold back the reply that
    // ends the fetch. Each accepted signal bumps a generation; the
    // refresher waits for a bump, lets the burst settle, and re-reads once.
    let (dirty_tx, mut dirty_rx) = watch::channel(0u64);
    let pump = async {
        loop {
            tokio::select! {
                m = changes.next() => match m {
                    None => return,
                    Some(Ok(msg)) => {
                        let from_owner = msg.header().sender().map(|s| s.as_str())
                            == owner_name.as_deref();
                        if from_owner {
                            dirty_tx.send_modify(|g| *g += 1);
                        }
                    }
                    Some(Err(_)) => {}
                },
                m = owner.next() => match m {
                    None => return,
                    Some(Ok(msg)) => {
                        if let Some(new_owner) = udisks::owner_change(&msg) {
                            owner_name = new_owner;
                            dirty_tx.send_modify(|g| *g += 1);
                        }
                    }
                    Some(Err(_)) => {}
                },
            }
        }
    };
    let refresh = async {
        loop {
            let fetched = udisks::fetch(&conn).await;
            if tx.send(Update::Udisks(fetched)).await.is_err() {
                return false;
            }
            if dirty_rx.changed().await.is_err() {
                return true;
            }
            tokio::time::sleep(SETTLE).await;
            dirty_rx.borrow_and_update();
        }
    };
    let connection_lost = tokio::select! {
        () = pump => true,
        alive = refresh => alive,
    };
    if connection_lost {
        let _ = tx
            .send(unavailable("the connection to udisks2 closed".to_owned()))
            .await;
    }
}

async fn gvfs_task(dir: PathBuf, tx: mpsc::Sender<Update>, kick: Arc<Notify>) {
    // A listing that timed out is still running on a blocking thread; it
    // is awaited again rather than piling up a second one.
    let mut pending: Option<JoinHandle<std::io::Result<Vec<GvfsMount>>>> = None;
    loop {
        let mut handle = pending.take().unwrap_or_else(|| {
            let dir = dir.clone();
            tokio::task::spawn_blocking(move || gvfs::list_gvfs(&dir))
        });
        match tokio::time::timeout(GVFS_LIST_TIMEOUT, &mut handle).await {
            Ok(Ok(Ok(list))) => {
                if tx.send(Update::Gvfs(list)).await.is_err() {
                    return;
                }
            }
            Ok(Ok(Err(e))) => {
                tracing::debug!(%e, dir = %dir.display(), "GVFS directory not readable");
                if tx.send(Update::Gvfs(Vec::new())).await.is_err() {
                    return;
                }
            }
            Ok(Err(e)) => tracing::warn!(%e, "GVFS listing task failed"),
            Err(_) => {
                tracing::warn!(dir = %dir.display(), "GVFS directory listing hung; keeping the last list");
                pending = Some(handle);
            }
        }
        kick.notified().await;
        // Settle, then drop a kick that arrived meanwhile: this listing
        // covers it.
        tokio::time::sleep(SETTLE).await;
        let _ = kick.notified().now_or_never();
    }
}

async fn gvfs_signal_task(source: GvfsSignalSource, kick: Arc<Notify>) {
    let run = async {
        let conn = match &source {
            GvfsSignalSource::Session => zbus::Connection::session().await?,
            GvfsSignalSource::Address(a) => {
                zbus::connection::Builder::address(a.as_str())
                    .build()
                    .await?
            }
            GvfsSignalSource::Disabled => return Ok(()),
        };
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.gtk.vfs.MountTracker")
            .build()?;
        let mut stream = zbus::MessageStream::for_match_rule(rule, &conn, None).await?;
        while stream.next().await.is_some() {
            kick.notify_one();
        }
        Ok::<(), zbus::Error>(())
    };
    if let Err(e) = run.await {
        tracing::debug!(%e, "no GVFS mount-tracker signals; GVFS is re-read on mount changes only");
    }
}

// ---------------------------------------------------------------------
// Merging
// ---------------------------------------------------------------------

/// glibc's `major()`/`minor()` for a 64-bit `dev_t`.
fn dev_major_minor(dev: u64) -> (u32, u32) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major as u32, minor as u32)
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn file_name_label(path: &Path) -> String {
    match path.file_name() {
        Some(name) => display_text(&name.to_string_lossy()),
        None => path.display().to_string(),
    }
}

fn udisks_to_volume(u: &UdisksVolume, mounts: &[MountEntry]) -> Volume {
    let mut mount_points = u.mount_points.clone();
    let (major, minor) = dev_major_minor(u.device_number);
    let same_device = |e: &&MountEntry| {
        (u.device_number != 0 && e.dev_major == major && e.dev_minor == minor)
            || e.source.as_os_str() == u.device.as_os_str()
    };
    for entry in mounts.iter().filter(same_device) {
        if mountinfo::is_user_visible(entry) && !mount_points.contains(&entry.mount_point) {
            mount_points.push(entry.mount_point.clone());
        }
    }
    let read_only = u.read_only
        || mounts
            .iter()
            .any(|e| Some(&e.mount_point) == mount_points.first() && e.is_read_only());
    let kind = match &u.drive {
        _ if u.is_loop => VolumeKind::Loop,
        Some(d) if d.optical => VolumeKind::Optical,
        Some(d)
            if d.removable
                || d.media_removable
                || matches!(d.connection_bus.as_str(), "usb" | "sdio" | "ieee1394") =>
        {
            VolumeKind::Removable
        }
        _ => VolumeKind::Fixed,
    };
    let label = if !u.label.is_empty() {
        u.label.clone()
    } else if let Some(mp) = mount_points.first() {
        if mp == Path::new("/") {
            "/".to_owned()
        } else {
            file_name_label(mp)
        }
    } else if u.size > 0 {
        format!("{} Volume", human_size(u.size))
    } else {
        file_name_label(&u.device)
    };
    let mounted = !mount_points.is_empty();
    // Unmounting the root filesystem, or a system volume (udisks' HintSystem:
    // every non-removable disk) mounted somewhere other than the user mount
    // areas (`/boot/efi`, `/home`), is not a drive-bar action: it fails, or
    // worse, half-works. An internal data disk under /run/media stays
    // unmountable.
    let in_user_area = |p: &PathBuf| {
        ["/run/media", "/media", "/mnt"]
            .iter()
            .any(|a| p.starts_with(a))
    };
    let unmountable = mounted
        && !mount_points.iter().any(|p| p == Path::new("/"))
        && (!u.hint_system || mount_points.iter().all(in_user_area));
    let eject = u.drive.as_ref().is_some_and(|d| d.offers_eject());
    Volume {
        id: VolumeId(format!("{UDISKS_ID_PREFIX}{}", u.object_path)),
        label,
        kind,
        origin: VolumeOrigin::Udisks,
        device: Some(u.device.clone()),
        source: None,
        fs_type: Some(u.fs_type.clone()).filter(|s| !s.is_empty()),
        uuid: Some(u.uuid.clone()).filter(|s| !s.is_empty()),
        size: Some(u.size).filter(|&s| s > 0),
        mount_points,
        read_only,
        system: u.hint_system,
        drive: u.drive.as_ref().map(|d| DriveInfo {
            id: DriveId(d.object_path.clone()),
            vendor: d.vendor.clone(),
            model: d.model.clone(),
            connection_bus: d.connection_bus.clone(),
            removable: d.removable || d.media_removable,
            ejectable: d.ejectable,
            can_power_off: d.can_power_off,
        }),
        actions: VolumeActions {
            mount: !mounted,
            unmount: unmountable,
            eject,
        },
    }
}

fn mount_to_volume(e: &MountEntry) -> Volume {
    let fs = e.fs_type.as_str();
    let kind = if mountinfo::is_network_fs(fs) {
        VolumeKind::Network
    } else if mountinfo::is_fuse_fs(fs) {
        VolumeKind::Fuse
    } else if e.mount_point.starts_with("/run/media") {
        VolumeKind::Removable
    } else {
        VolumeKind::Fixed
    };
    let source_bytes = e.source.as_encoded_bytes();
    let device = source_bytes
        .starts_with(b"/dev/")
        .then(|| PathBuf::from(&e.source));
    let source = (device.is_none() && source_bytes != b"none")
        .then(|| display_text(&e.source.to_string_lossy()))
        .filter(|s| !s.is_empty());
    let label = if e.mount_point == Path::new("/") {
        "/".to_owned()
    } else {
        file_name_label(&e.mount_point)
    };
    Volume {
        id: VolumeId(format!("mount:{}", e.mount_point.display())),
        label,
        kind,
        origin: VolumeOrigin::Mountinfo,
        device,
        source,
        fs_type: Some(e.fs_type.clone()),
        uuid: None,
        size: None,
        mount_points: vec![e.mount_point.clone()],
        read_only: e.is_read_only(),
        system: false,
        drive: None,
        actions: VolumeActions::default(),
    }
}

fn gvfs_to_volume(g: &GvfsMount) -> Volume {
    Volume {
        id: VolumeId(format!("gvfs:{}", g.name.to_string_lossy())),
        label: g.label.clone(),
        kind: match g.kind {
            GvfsKind::Network => VolumeKind::Network,
            GvfsKind::MediaDevice => VolumeKind::MediaDevice,
            GvfsKind::Other => VolumeKind::Other,
        },
        origin: VolumeOrigin::Gvfs,
        device: None,
        source: Some(display_text(&g.name.to_string_lossy())),
        fs_type: (!g.scheme.is_empty()).then(|| format!("gvfs.{}", g.scheme)),
        uuid: None,
        size: None,
        mount_points: vec![g.path.clone()],
        read_only: false,
        system: false,
        drive: None,
        actions: VolumeActions::default(),
    }
}

/// Merge the three sources. A mount-table entry already described by a
/// udisks volume (same device number, same device node, or one of its
/// mount points) is not listed twice.
fn merge(mounts: &[MountEntry], udisks: &[UdisksVolume], gvfs: &[GvfsMount]) -> Vec<Volume> {
    let mut volumes: Vec<Volume> = udisks.iter().map(|u| udisks_to_volume(u, mounts)).collect();
    // Eject unmounts everything on the drive first, so it is offered only
    // when every mounted volume on the drive may be unmounted: a USB disk
    // carrying `/` (or `/boot/efi`) is never ejectable from the bar.
    let pinned: Vec<DriveId> = volumes
        .iter()
        .filter(|v| !v.mount_points.is_empty() && !v.actions.unmount)
        .filter_map(|v| v.drive.as_ref().map(|d| d.id.clone()))
        .collect();
    for v in &mut volumes {
        if v.drive.as_ref().is_some_and(|d| pinned.contains(&d.id)) {
            v.actions.eject = false;
        }
    }
    for entry in mountinfo::visible_mounts(mounts) {
        let covered = volumes.iter().any(|v| {
            v.mount_points.contains(&entry.mount_point)
                || v.device.as_deref().map(Path::as_os_str) == Some(entry.source.as_os_str())
        }) || udisks.iter().any(|u| {
            u.device_number != 0
                && dev_major_minor(u.device_number) == (entry.dev_major, entry.dev_minor)
        });
        if !covered {
            volumes.push(mount_to_volume(&entry));
        }
    }
    volumes.extend(gvfs.iter().map(gvfs_to_volume));
    volumes.sort_by(|a, b| {
        (
            a.kind,
            a.mount_points.is_empty(),
            a.mount_point(),
            &a.label,
            &a.id,
        )
            .cmp(&(
                b.kind,
                b.mount_points.is_empty(),
                b.mount_point(),
                &b.label,
                &b.id,
            ))
    });
    volumes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn udisks_vol(path: &str, dev: &str, devnum: u64, mps: &[&str]) -> UdisksVolume {
        UdisksVolume {
            object_path: format!("/org/freedesktop/UDisks2/block_devices/{path}"),
            device: PathBuf::from(dev),
            device_number: devnum,
            label: String::new(),
            fs_type: "vfat".into(),
            uuid: "ABCD-1234".into(),
            size: 16_000_000_000,
            mount_points: mps.iter().map(PathBuf::from).collect(),
            hint_system: false,
            is_loop: false,
            read_only: false,
            drive: Some(udisks::UdisksDrive {
                object_path: "/org/freedesktop/UDisks2/drives/Stick".into(),
                vendor: "Acme".into(),
                model: "Stick".into(),
                removable: true,
                media_removable: false,
                ejectable: false,
                can_power_off: true,
                optical: false,
                connection_bus: "usb".into(),
            }),
        }
    }

    #[test]
    fn display_text_strips_controls_and_bidi() {
        assert_eq!(display_text("a\u{1b}[2Jb"), "a[2Jb");
        assert_eq!(display_text("evil\u{202E}txt.exe"), "eviltxt.exe");
        assert_eq!(display_text("  x\n"), "x");
        assert_eq!(display_text(&"x".repeat(1000)).len(), MAX_DISPLAY_CHARS);
        assert_eq!(
            display_text("S\u{200B}T\u{200C}I\u{200D}C\u{FEFF}K\u{2028}\u{2029}\u{E0041}\u{E007F}"),
            "STICK"
        );
    }

    #[test]
    fn eject_not_offered_for_a_drive_holding_a_system_mount() {
        // Same USB drive: one partition is `/`, the other a data volume.
        let root = udisks_vol("sdb2", "/dev/sdb2", 0, &["/"]);
        let data = udisks_vol("sdb1", "/dev/sdb1", 0, &["/run/media/me/DATA"]);
        let vols = merge(&[], &[root, data.clone()], &[]);
        assert!(vols.iter().all(|v| !v.actions.eject), "{vols:#?}");
        // Alone, the data volume's drive is ejectable.
        let vols = merge(&[], &[data], &[]);
        assert!(vols[0].actions.eject);
    }

    #[test]
    fn dev_t_split() {
        // 8:17 (sdb1) and a large minor.
        assert_eq!(dev_major_minor((8 << 8) | 17), (8, 17));
        let dev = (259u64 << 8) | (0x12345 & 0xff) | ((0x12345u64 & !0xff) << 12);
        assert_eq!(dev_major_minor(dev), (259, 0x12345));
    }

    #[test]
    fn merge_dedups_udisks_mounts_and_keeps_the_rest() {
        let mounts = mountinfo::parse_mountinfo(
            b"22 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n\
              30 22 8:17 / /run/media/me/STICK rw - vfat /dev/sdb1 rw\n\
              31 22 0:50 / /mnt/nas rw - nfs4 nas:/export rw\n\
              32 22 0:51 / /home/me/remote rw - fuse.sshfs me@host:/srv rw\n",
        );
        let udisks = vec![udisks_vol("sdb1", "/dev/sdb1", (8 << 8) | 17, &[])];
        let gvfs = vec![GvfsMount {
            name: OsString::from("sftp:host=h,user=u"),
            path: PathBuf::from("/run/user/1000/gvfs/sftp:host=h,user=u"),
            scheme: "sftp".into(),
            label: "u@h".into(),
            kind: GvfsKind::Network,
        }];
        let vols = merge(&mounts, &udisks, &gvfs);
        let summary: Vec<_> = vols
            .iter()
            .map(|v| (v.kind, v.origin, v.label.as_str(), v.mount_point()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    VolumeKind::Fixed,
                    VolumeOrigin::Mountinfo,
                    "/",
                    Some(Path::new("/"))
                ),
                (
                    VolumeKind::Removable,
                    VolumeOrigin::Udisks,
                    // No filesystem label: the mount point's name. udisks
                    // had not caught up; the mount table fills it in.
                    "STICK",
                    Some(Path::new("/run/media/me/STICK"))
                ),
                (
                    VolumeKind::Network,
                    VolumeOrigin::Mountinfo,
                    "remote",
                    Some(Path::new("/home/me/remote"))
                ),
                (
                    VolumeKind::Network,
                    VolumeOrigin::Mountinfo,
                    "nas",
                    Some(Path::new("/mnt/nas"))
                ),
                (
                    VolumeKind::Network,
                    VolumeOrigin::Gvfs,
                    "u@h",
                    Some(Path::new("/run/user/1000/gvfs/sftp:host=h,user=u"))
                ),
            ]
        );
        let stick = &vols[1];
        assert_eq!(
            stick.actions,
            VolumeActions {
                mount: false,
                unmount: true,
                eject: true
            }
        );
        assert_eq!(vols[3].source.as_deref(), Some("nas:/export"));
        assert_eq!(vols[0].device.as_deref(), Some(Path::new("/dev/nvme0n1p2")));
    }

    #[test]
    fn internal_disk_never_offers_power_off() {
        let mut u = udisks_vol("sda1", "/dev/sda1", (8 << 8) | 1, &["/data"]);
        let d = u.drive.as_mut().unwrap();
        d.removable = false;
        d.connection_bus = "ata".into();
        let v = udisks_to_volume(&u, &[]);
        assert_eq!(v.kind, VolumeKind::Fixed);
        assert!(!v.actions.eject);
    }

    #[test]
    fn labels_and_system_volumes() {
        let unmounted = udisks_to_volume(&udisks_vol("sdb1", "/dev/sdb1", 0, &[]), &[]);
        assert_eq!(unmounted.label, "16.0 GB Volume");
        let root = udisks_to_volume(&udisks_vol("dm_2d0", "/dev/dm-0", 0, &["/", "/home"]), &[]);
        assert_eq!(root.label, "/");
        assert!(!root.actions.unmount);
        let mut sys = udisks_vol("sda1", "/dev/sda1", 0, &["/boot/efi"]);
        sys.hint_system = true;
        let sys = udisks_to_volume(&sys, &[]);
        assert_eq!(sys.label, "efi");
        assert!(sys.system && !sys.actions.unmount);
        let mut data = udisks_vol("sdc1", "/dev/sdc1", 0, &["/run/media/me/data"]);
        data.hint_system = true;
        assert!(udisks_to_volume(&data, &[]).actions.unmount);
    }

    #[test]
    fn busy_message_lists_holders() {
        let mut kinds = std::collections::BTreeSet::new();
        kinds.insert(HoldKind::WorkingDirectory);
        let report = BusyReport {
            holders: vec![
                BusyHolder {
                    pid: 42,
                    name: "bash".into(),
                    kinds: kinds.clone(),
                    is_self: false,
                },
                BusyHolder {
                    pid: 7,
                    name: "duet".into(),
                    kinds,
                    is_self: true,
                },
            ],
            truncated: false,
            incomplete: true,
        };
        let err = DriveError::Busy {
            mount_point: PathBuf::from("/run/media/me/STICK"),
            report,
        };
        assert_eq!(
            err.to_string(),
            "/run/media/me/STICK is in use by bash (PID 42), Duet (PID 7), \
             and possibly processes of other users"
        );
    }
}
