// SPDX-License-Identifier: MIT
//! Opening archives as folders (T-6.1.1, T-6.1.2): the app's one mount
//! table, and the ways a panel comes to stand inside an archive.
//!
//! Everything here that is `async` reads files: it runs on the core
//! runtime, never on the UI thread (the mount table refuses to open
//! anything there). `FileTable` starts it, keeps showing what it showed
//! until the archive is open and listed, and only then goes there
//! ([`Opened`] carries the listing).
//!
//! **Who keeps an archive open.** Each tab inside it, shown or hidden, and
//! each viewer holds its own [`MountLease`]; the table closes the archive
//! with the last one. A history entry holds none and opens it again.
//!
//! **Cancelling** ([`OpenTicket`]). One opening may mount several archives,
//! one inside the other. The ticket cancels the mount that runs, by a token
//! of its own, and keeps the next one from starting.
//!
//! **Passwords** ([`Archives::unlock`]). One that fits is remembered for its
//! archive until Duet quits, by the archive's path: closed, replaced or
//! rewritten, the archive is tried with it before anybody is asked. No other
//! archive is, and a search has none ([`Archives::for_search`]).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use duet_archive::zip::WrongPasswordOrDamaged;
use duet_archive::{ArchiveLimits, Formats, has_extension};
use duet_search::ArchiveSearch;
use duet_types::{EntryKind, ErrorKind, MountId, Scheme, UnixPathBuf, VPath, VfsError};
use duet_vfs::mount::{
    CacheDirProblem, CacheDirRefused, CancelToken, MountOptions, OpenPhase, OpenProgress,
    PasswordCache, Secret, SecretSource as _,
};
use duet_vfs::{
    DirEntry, FileSystem, ListFields, ListOpts, LocalFs, MountLease, MountTable, MountTableConfig,
    Vfs,
};
use futures_util::StreamExt as _;
use gpui::App;

use crate::location::escape_for_display;

/// What Enter opens as a folder by its name. Everything else is launched,
/// the documents and packages that happen to be zip or ar files included
/// (`.docx`, `.jar`, `.epub`, `.deb`, ...); Ctrl+PgDn enters those.
const ENTER_EXTENSIONS: &[&str] = &["zip", "7z", "iso", "cab", "a", "ar"];

/// Whether Enter opens a file of this name as a folder.
pub(crate) fn enter_opens(name: &str) -> bool {
    has_extension(Some(name), ENTER_EXTENSIONS)
        || has_extension(Some(name), duet_archive::tar::EXTENSIONS)
}

/// What `[vfs]` in `settings.toml` allows.
pub(crate) fn limits_from(settings: &duet_config::VfsSettings) -> (usize, ArchiveLimits) {
    let default = ArchiveLimits::DEFAULT;
    let max_members = settings.effective_archive_max_members();
    let limits = ArchiveLimits {
        max_members,
        // Room for the folders the members' paths imply.
        max_nodes: default.max_nodes.max(max_members.saturating_mul(2)),
        max_total_size: settings.effective_archive_max_total_size(),
        max_ratio: settings.effective_archive_max_ratio(),
        ..default
    };
    (settings.effective_max_nesting(), limits)
}

/// The app's mount table. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Archives {
    vfs: Vfs,
    formats: Arc<Formats>,
    passwords: PasswordCache,
    confirmed: Confirmed,
    /// What the settings allow, for a search too.
    config: MountTableConfig,
    limits: ArchiveLimits,
}

impl gpui::Global for Archives {}

/// The files whose password is known to fit, for as long as their archive
/// stays open.
#[derive(Clone, Default)]
struct Confirmed(Arc<Mutex<Vec<ConfirmedFile>>>);

struct ConfirmedFile {
    /// Which opening of the archive: it reads one version of its file. (Not
    /// kept open by this.)
    mount: Weak<dyn FileSystem>,
    at: VPath,
    serial: u64,
}

impl Confirmed {
    const MOST: usize = 1000;

    fn lock(&self) -> MutexGuard<'_, Vec<ConfirmedFile>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Where to go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Destination {
    /// The root of the archive in this file.
    Container(VPath),
    /// A folder inside an archive the tab knew before (history, a new tab,
    /// a breadcrumb). If it is gone, its nearest folder that is not.
    Place(VPath),
    /// A path the user typed or bookmarked: a folder on disk, an archive,
    /// or a folder inside one.
    Path(PathBuf),
}

/// An archive open and listed at `at`.
pub(crate) struct Opened {
    pub(crate) lease: MountLease,
    pub(crate) at: VPath,
    pub(crate) stamp: ArchiveStamp,
    pub(crate) entries: Vec<DirEntry>,
}

/// What the archive file on disk was when an archive in it was opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ArchiveStamp {
    /// See [`device_under`].
    pub(crate) device: Option<u64>,
    /// `None` when it could not be told.
    contents: Option<ContentsId>,
}

impl ArchiveStamp {
    /// Whether the archive holds the same files as when `other` was taken:
    /// it was opened again for a change of its mode or owner, say. `false`
    /// when unknown.
    pub(crate) fn same_contents(&self, other: &Self) -> bool {
        self.contents.is_some() && self.contents == other.contents
    }
}

/// What tells one content of a file from another, as the mount table has
/// it but for the ctime, which a `chmod` moves too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ContentsId {
    file: (u64, u64),
    size: u64,
    modified: (i64, i64),
}

impl ContentsId {
    /// Blocking.
    fn of(file: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata(file).ok()?;
        Some(ContentsId {
            file: (meta.dev(), meta.ino()),
            size: meta.size(),
            modified: (meta.mtime(), meta.mtime_nsec()),
        })
    }
}

/// Where an opening led. Handed over once, so its size does not matter.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Arrival {
    Folder(PathBuf),
    Archive(Opened),
}

/// Why an archive was not opened.
#[derive(Debug)]
pub(crate) enum OpenError {
    Cancelled,
    /// The file is not an archive of a kind Duet knows.
    NotAnArchive,
    /// No such file, or no such folder in the archive.
    Missing,
    Failed(Box<VfsError>),
}

impl From<Box<VfsError>> for OpenError {
    fn from(err: Box<VfsError>) -> Self {
        match err.kind() {
            ErrorKind::NotFound => OpenError::Missing,
            _ => OpenError::Failed(err),
        }
    }
}

/// Why a password is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    /// None was given.
    Missing,
    /// The one given does not fit.
    Wrong,
    /// What came out with it is not what was put in.
    WrongOrDamaged,
}

/// The password of the archive that `at` is in is needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PasswordNeed {
    /// The file that could not be read; the root of an archive whose names
    /// are encrypted.
    pub(crate) at: VPath,
    pub(crate) why: Why,
}

impl PasswordNeed {
    /// `None` if it failed for another reason, one no password helps with.
    pub(crate) fn of(err: &VfsError) -> Option<Self> {
        let why = match err.kind() {
            ErrorKind::NeedsPassword => Why::Missing,
            ErrorKind::BadPassword => Why::Wrong,
            _ if WrongPasswordOrDamaged::caused(err) => Why::WrongOrDamaged,
            _ => return None,
        };
        let at = err.path().filter(|at| at.mount().parent().is_some())?;
        Some(Self {
            at: at.clone(),
            why,
        })
    }

    /// The same for an error met while reading `at`.
    pub(crate) fn reading(at: &VPath, err: &std::io::Error) -> Option<Self> {
        if WrongPasswordOrDamaged::is(err) {
            return Some(Self {
                at: at.clone(),
                why: Why::WrongOrDamaged,
            });
        }
        Self::of(err.get_ref()?.downcast_ref::<VfsError>()?)
    }
}

/// `err`, but only its kind if it is about something in an archive: path and
/// message can have names out of there, which can be encrypted, and what is
/// logged is on the disk after a crash. That goes by the error's path: one
/// with a name from an archive in its message must carry the path it is about
/// (`VfsError::with_path`), or the name is logged.
pub(crate) fn for_the_log(err: &VfsError) -> String {
    match err.path() {
        Some(at) if at.mount().parent().is_some() => format!("{}, in an archive", err.kind()),
        _ => err.to_string(),
    }
}

/// What a password is asked for, done again with it.
#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // one per question
pub(crate) enum ToUnlock {
    Open(Destination),
    Read { at: VPath, lease: MountLease },
}

/// Handed over once.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Unlocked {
    Open(Arrival),
    Read,
}

/// How much of a file is read to see whether its password fits: a wrong one
/// may show only at its end.
pub(crate) const PROOF: u64 = 16 << 20;

/// A password being tried. Unless it is kept, the one there was before is
/// there again when this is dropped.
struct Trial<'a> {
    cache: &'a PasswordCache,
    mount: &'a MountId,
    serial: u64,
    before: Option<Secret>,
    keep: bool,
}

impl Drop for Trial<'_> {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        self.cache.reject(self.mount, self.serial);
        if let Some(before) = self.before.take()
            && !self.cache.contains(self.mount)
        {
            let _ = self.cache.set(self.mount, before);
        }
    }
}

impl OpenError {
    pub(crate) fn password_need(&self) -> Option<PasswordNeed> {
        match self {
            OpenError::Failed(err) => PasswordNeed::of(err),
            _ => None,
        }
    }

    /// For the log, to be written with `?`; see [`for_the_log`].
    pub(crate) fn log_text(&self) -> String {
        match self {
            OpenError::Failed(err) => for_the_log(err),
            other => format!("{other:?}"),
        }
    }

    /// The notice for `name`, a file or path as the user knows it: one
    /// whole message per case, ready to become Fluent messages (T-9.1.14).
    /// `None` when there is nothing to say (the user cancelled).
    pub(crate) fn message(&self, name: &str) -> Option<String> {
        let name = escape_for_display(name);
        // Not the archive but the folder its temporary copy would go to.
        if let OpenError::Failed(err) = self
            && let Some(refused) = std::error::Error::source(&**err)
                .and_then(|source| source.downcast_ref::<CacheDirRefused>())
        {
            let dir = refused.dir.to_string_lossy();
            let dir = escape_for_display(&dir);
            return Some(match refused.problem {
                CacheDirProblem::OthersCanChangeIt => format!(
                    "\u{201c}{name}\u{201d} can\u{2019}t be opened: Duet keeps its temporary \
                     copies in \u{201c}{dir}\u{201d}, and other users can change that folder. \
                     Take their write permission away and try again."
                ),
                CacheDirProblem::BelongsToAnotherUser => format!(
                    "\u{201c}{name}\u{201d} can\u{2019}t be opened: Duet keeps its temporary \
                     copies in \u{201c}{dir}\u{201d}, and that folder belongs to another user."
                ),
                CacheDirProblem::NotAFolder => format!(
                    "\u{201c}{name}\u{201d} can\u{2019}t be opened: Duet keeps its temporary \
                     copies in \u{201c}{dir}\u{201d}, and that is a link or a file, not a \
                     folder."
                ),
                CacheDirProblem::NoAccess => format!(
                    "\u{201c}{name}\u{201d} can\u{2019}t be opened: Duet keeps its temporary \
                     copies in \u{201c}{dir}\u{201d}, and you don\u{2019}t have permission \
                     to use that folder."
                ),
            });
        }
        Some(match self {
            OpenError::Cancelled => return None,
            OpenError::NotAnArchive => {
                format!("\u{201c}{name}\u{201d} isn\u{2019}t an archive Duet can open.")
            }
            OpenError::Missing => format!("\u{201c}{name}\u{201d} no longer exists."),
            OpenError::Failed(err) => match err.kind() {
                ErrorKind::NeedsPassword | ErrorKind::BadPassword => format!(
                    "\u{201c}{name}\u{201d} is password-protected. Press Enter on it to type \
                     the password."
                ),
                ErrorKind::Permission => {
                    format!("You don\u{2019}t have permission to read \u{201c}{name}\u{201d}.")
                }
                ErrorKind::Retryable => {
                    format!("\u{201c}{name}\u{201d} changed while Duet was opening it. Try again.")
                }
                ErrorKind::Space => format!(
                    "\u{201c}{name}\u{201d} can\u{2019}t be opened: there isn\u{2019}t enough \
                     free disk space for its temporary copy."
                ),
                _ => format!(
                    "\u{201c}{name}\u{201d} can\u{2019}t be opened: {}",
                    archive_trouble(err.message(), false)
                ),
            },
        })
    }
}

/// The formats as `duet-archive` begins its messages with them, and as a
/// file of the format is called.
const FORMATS: [(&str, &str); 9] = [
    ("zip archive", "a zip file"),
    ("7z archive", "a 7z file"),
    ("RAR archive", "a RAR file"),
    ("tar archive", "a tar file"),
    ("cabinet", "a cabinet file"),
    ("Debian package", "a Debian package"),
    ("RPM package", "an RPM package"),
    ("disc image", "a disc image"),
    ("ar archive", "an ar archive"),
];

/// What is wrong with an archive, for the end of a sentence, from the message
/// of its format. That names the format twice ("zip archive: not a zip
/// archive: ..."), and of a damaged file says at which byte: that is for the
/// log. `partly`: it could be opened.
pub(crate) fn archive_trouble(message: &str, partly: bool) -> String {
    let format = FORMATS.iter().find_map(|(prefix, file)| {
        let rest = message.strip_prefix(prefix)?.strip_prefix(": ")?;
        Some((rest, *file))
    });
    let Some((rest, file)) = format else {
        return escape_for_display(message).into_owned();
    };
    let is_damaged = [
        "not a ",
        "not an ",
        "it is not a ",
        "it is not an ",
        "corrupt ",
    ]
    .iter()
    .any(|start| rest.starts_with(start));
    if !is_damaged {
        return escape_for_display(rest).into_owned();
    }
    // Nothing is wrong with such a file. The reason is the last part.
    if rest.contains("not supported") {
        let why = rest.rsplit(": ").next().unwrap_or(rest);
        return escape_for_display(why).into_owned();
    }
    match partly {
        true => "it is damaged.".to_string(),
        false => format!("it is damaged or isn\u{2019}t {file}."),
    }
}

/// What looking at an open archive again found.
#[allow(clippy::large_enum_variant)] // handed over once
pub(crate) enum Refreshed {
    /// It is as it was.
    Same,
    /// It changed; this is the present one, at the same folder or, when
    /// that is gone, the nearest one above it.
    Reopened(Opened),
    /// The file is gone: the nearest place that is not.
    Gone {
        to: Arrival,
        /// Not only the file: its folder is gone too, or belongs to another
        /// file system than it did, as when a drive is unmounted.
        with_its_drive: bool,
    },
    /// It cannot be read now (half-written, say).
    Unreadable(OpenError),
}

#[derive(Default)]
enum Stage {
    /// Nothing is being mounted right now.
    #[default]
    Idle,
    Mounting(CancelToken),
    Cancelled,
}

/// One opening, for its progress and to cancel it -- see the module
/// documentation.
#[derive(Clone, Default)]
pub(crate) struct OpenTicket {
    stage: Arc<Mutex<Stage>>,
    progress: OpenProgress,
}

impl OpenTicket {
    fn stage(&self) -> MutexGuard<'_, Stage> {
        self.stage.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stops the opening if it still runs. Safe on the UI thread.
    pub(crate) fn cancel(&self) {
        let mut stage = self.stage();
        if let Stage::Mounting(token) = &*stage {
            token.cancel();
        }
        *stage = Stage::Cancelled;
    }

    /// A fresh token for the next mount, or `Cancelled`.
    fn begin(&self) -> Result<CancelToken, OpenError> {
        let mut stage = self.stage();
        if matches!(*stage, Stage::Cancelled) {
            return Err(OpenError::Cancelled);
        }
        let token = CancelToken::new();
        *stage = Stage::Mounting(token.clone());
        Ok(token)
    }

    /// The mount is over; from here its token is left alone. Whether it was
    /// not cancelled.
    fn end(&self) -> bool {
        let mut stage = self.stage();
        if matches!(*stage, Stage::Cancelled) {
            return false;
        }
        *stage = Stage::Idle;
        true
    }

    /// How far it is, 0 to 100, for a format that says.
    pub(crate) fn percent(&self) -> Option<u8> {
        let now = self.progress.get()?;
        if now.total == 0 || matches!(now.phase, OpenPhase::Copying) {
            return None;
        }
        Some((now.done.saturating_mul(100) / now.total).min(100) as u8)
    }
}

/// What `path` leads to on disk.
enum OnDisk {
    Folder,
    /// The first component that is a file, and the names after it.
    File(PathBuf, Vec<String>),
    Missing,
}

/// Blocking.
fn on_disk(path: &Path) -> Result<OnDisk, OpenError> {
    let mut prefixes: Vec<&Path> = path.ancestors().collect();
    prefixes.reverse();
    // The whole path first: the ordinary case is one `stat`.
    if std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return Ok(OnDisk::Folder);
    }
    for prefix in prefixes {
        let meta = match std::fs::metadata(prefix) {
            Ok(meta) => meta,
            Err(err) => {
                return match err.kind() {
                    std::io::ErrorKind::NotFound => Ok(OnDisk::Missing),
                    _ => Err(OpenError::Failed(Box::new(VfsError::from_io(err)))),
                };
            }
        };
        if meta.is_dir() {
            continue;
        }
        // Not a FIFO or a device: opening one could block forever.
        if !meta.is_file() {
            return Err(OpenError::NotAnArchive);
        }
        let rest = path.strip_prefix(prefix).unwrap_or(Path::new(""));
        let rest = rest
            .components()
            .map(|c| c.as_os_str().to_str().map(str::to_string))
            .collect::<Option<Vec<_>>>();
        return Ok(match rest {
            Some(rest) => OnDisk::File(prefix.to_path_buf(), rest),
            None => OnDisk::Missing,
        });
    }
    Ok(OnDisk::Missing)
}

/// The root folder of the archive `mount`.
pub(crate) fn root_of(mount: MountId) -> VPath {
    VPath::new(mount, UnixPathBuf::root())
}

impl Archives {
    pub(crate) fn new(
        config: MountTableConfig,
        limits: ArchiveLimits,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let table = MountTable::with_runtime(config.clone(), runtime);
        table.register_root(MountId::local(), Arc::new(LocalFs));
        let passwords = PasswordCache::new();
        table.set_secret_source(Some(Arc::new(passwords.clone())));
        let formats = Formats::builtin();
        if let Err(err) = formats.register_all(&table, limits) {
            tracing::error!(target: "duet_ui::archives", err = ?err.to_string(), "archive formats not registered");
        }
        Archives {
            vfs: Vfs::new(table),
            formats: Arc::new(formats),
            passwords,
            confirmed: Confirmed::default(),
            config,
            limits,
        }
    }

    /// Which password there is for `mount`: another one has another number.
    pub(crate) async fn password_serial(&self, mount: &MountId) -> Option<u64> {
        Some(self.passwords.secret(mount, 0).await?.serial())
    }

    /// The file `at` was read to its end with the password `serial`, which
    /// fits.
    pub(crate) fn confirm(&self, lease: &MountLease, at: &VPath, serial: u64) {
        let mut files = self.confirmed.lock();
        files.retain(|file| file.mount.strong_count() > 0);
        if files.len() >= Confirmed::MOST {
            files.remove(0);
        }
        files.push(ConfirmedFile {
            mount: Arc::downgrade(lease.fs()),
            at: at.clone(),
            serial,
        });
    }

    /// Whether [`Self::confirm`] was told so, of the archive as it is open
    /// now.
    pub(crate) fn is_confirmed(&self, lease: &MountLease, at: &VPath, serial: u64) -> bool {
        let mount = Arc::downgrade(lease.fs());
        self.confirmed
            .lock()
            .iter()
            .any(|file| file.serial == serial && file.at == *at && file.mount.ptr_eq(&mount))
    }

    /// What one search goes into archives with, under the panels' limits but
    /// apart from what they have open: the files Enter opens as folders.
    pub(crate) fn for_search(
        &self,
        runtime: tokio::runtime::Handle,
    ) -> Result<ArchiveSearch, Box<VfsError>> {
        #[cfg(test)]
        let opens = |name: &str| {
            search_gate::pass(name);
            enter_opens(name)
        };
        #[cfg(not(test))]
        let opens = enter_opens;
        ArchiveSearch::new(self.config.clone(), self.limits, runtime, opens)
    }

    /// The app's mount table; made here, with the default settings, if
    /// `run` installed none (as in a test).
    pub(crate) fn current(runtime: &tokio::runtime::Handle, cx: &mut App) -> Self {
        if let Some(installed) = cx.try_global::<Self>() {
            return installed.clone();
        }
        let config = MountTableConfig {
            // No default cache directory: this is a test.
            spill_root: None,
            ..MountTableConfig::default()
        };
        let archives = Self::new(config, ArchiveLimits::DEFAULT, runtime.clone());
        cx.set_global(archives.clone());
        archives
    }

    /// Removes what crashed instances left of their temporary copies.
    pub(crate) fn sweep(&self, runtime: &tokio::runtime::Handle) {
        let table = self.table().clone();
        runtime.spawn_blocking(move || match table.sweep_stale_spills() {
            Ok(0) => {}
            Ok(n) => tracing::info!(target: "duet_ui::archives", "removed {n} stale temporary copies"),
            Err(err) => {
                tracing::warn!(target: "duet_ui::archives", err = ?err.to_string(), "stale temporary copies not removed");
            }
        });
    }

    pub(crate) fn table(&self) -> &MountTable {
        self.vfs.table()
    }

    /// Goes to `to`.
    pub(crate) async fn open(
        &self,
        to: Destination,
        ticket: &OpenTicket,
    ) -> Result<Arrival, OpenError> {
        match to {
            Destination::Container(file) => {
                let lease = self.container(&file, ticket).await?;
                let at = root_of(lease.id().clone());
                self.listed(lease, at).await.map(Arrival::Archive)
            }
            Destination::Place(at) => self.place(&at, ticket).await.map(Arrival::Archive),
            Destination::Path(path) => self.path(path, ticket).await,
        }
    }

    /// Does `what` with `typed` as the password of `mount`, which is
    /// remembered unless it turns out wrong or the work is given up.
    pub(crate) async fn unlock(
        &self,
        what: &ToUnlock,
        mount: &MountId,
        typed: Secret,
        ticket: &OpenTicket,
    ) -> Result<Unlocked, OpenError> {
        let mut trial = Trial {
            cache: &self.passwords,
            mount,
            serial: typed.serial(),
            before: self.passwords.secret(mount, 0).await,
            keep: false,
        };
        self.passwords.set(mount, typed)?;
        #[cfg(test)]
        if let Some(file) = crate::location::container_on_disk(&root_of(mount.clone())) {
            crate::file_table::listing_gate::pass(&trying_gate(&file)).await;
        }
        let result = match what {
            ToUnlock::Open(to) => self.open(to.clone(), ticket).await.map(Unlocked::Open),
            ToUnlock::Read { at, lease } => match read_some(lease, at).await {
                // What else is wrong with it is said by who reads it.
                Err(err) if PasswordNeed::of(&err).is_some() => Err(OpenError::Failed(err)),
                _ => Ok(Unlocked::Read),
            },
        };
        trial.keep = match &result {
            Err(OpenError::Cancelled) => false,
            Err(err) => err.password_need().is_none_or(|n| n.at.mount() != mount),
            Ok(_) => true,
        };
        result
    }

    /// Whether `file` holds an archive Duet knows, whatever its name.
    pub(crate) async fn is_archive(&self, file: &VPath) -> bool {
        let named_so = self.formats.detect(&[], file.inner().file_name()).is_some();
        self.detect(file).await.is_ok() && (!named_so || self.begins_like_one(file).await)
    }

    /// Whether the first bytes of `file` are an archive's, whatever its name
    /// says. `false` too when they cannot be read.
    async fn begins_like_one(&self, file: &VPath) -> bool {
        use tokio::io::AsyncReadExt as _;
        let Ok(reader) = self.vfs.open_read(file).await else {
            return false;
        };
        let mut head = Vec::new();
        let limit = self.formats.probe_len() as u64;
        if reader.take(limit).read_to_end(&mut head).await.is_err() {
            return false;
        }
        // bzip2 is known by its name alone to `Formats`.
        head.starts_with(b"BZh") || self.formats.detect(&head, None).is_some()
    }

    async fn detect(&self, file: &VPath) -> Result<Scheme, OpenError> {
        // Detection asks what the file's own mount can do, which the router
        // knows only while that mount is open.
        let _held = self
            .table()
            .mount_with(file.mount(), "opening", MountOptions::default())
            .await?;
        // A FIFO or a device is not opened: that could block forever.
        if self.vfs.stat(file, true).await?.kind != EntryKind::File {
            return Err(OpenError::NotAnArchive);
        }
        let scheme = self
            .formats
            .detect_at(&self.vfs, file)
            .await?
            .ok_or(OpenError::NotAnArchive)?;
        Scheme::new(scheme).map_err(|_| OpenError::NotAnArchive)
    }

    async fn container(&self, file: &VPath, ticket: &OpenTicket) -> Result<MountLease, OpenError> {
        let scheme = self.detect(file).await?;
        let id = MountId::Nested {
            scheme,
            parent: Arc::new(file.clone()),
        };
        match self.mount(&id, ticket).await {
            // Only its name said so.
            Err(OpenError::Failed(err))
                if err.kind() == ErrorKind::Fatal
                    && PasswordNeed::of(&err).is_none()
                    && !self.begins_like_one(file).await =>
            {
                tracing::info!(target: "duet_ui::archives", err = ?for_the_log(&err), "not an archive");
                Err(OpenError::NotAnArchive)
            }
            result => result,
        }
    }

    pub(crate) async fn mount(
        &self,
        id: &MountId,
        ticket: &OpenTicket,
    ) -> Result<MountLease, OpenError> {
        let options = MountOptions {
            cancel: ticket.begin()?,
            progress: Some(ticket.progress.clone()),
            ..MountOptions::default()
        };
        let mounted = self.table().mount_with(id, "tab", options).await;
        match (mounted, ticket.end()) {
            (Ok(lease), true) => Ok(lease),
            (_, false) => Err(OpenError::Cancelled),
            (Err(err), true) => Err(err.into()),
        }
    }

    async fn listed(&self, lease: MountLease, at: VPath) -> Result<Opened, OpenError> {
        let entries = list(&lease, &at).await?;
        let stamp = self.stamp(&lease, &at).await;
        Ok(Opened {
            lease,
            at,
            stamp,
            entries,
        })
    }

    async fn stamp(&self, lease: &MountLease, at: &VPath) -> ArchiveStamp {
        let contents = async {
            let file = crate::location::container_on_disk(at)?;
            let look = tokio::task::spawn_blocking(move || ContentsId::of(&file));
            let contents = look.await.ok()??;
            // Afterwards: only then is it of the version `lease` shows.
            let current = self.table().is_current(lease).await;
            current.unwrap_or(false).then_some(contents)
        };
        ArchiveStamp {
            contents: contents.await,
            device: device_under(at).await,
        }
    }

    /// The folder `at`, or the nearest one above it in the same archive.
    async fn place(&self, at: &VPath, ticket: &OpenTicket) -> Result<Opened, OpenError> {
        let lease = self.mount(at.mount(), ticket).await?;
        let at = duet_vfs::mount::canonical_path(at)?;
        let (at, entries) = list_nearest(&lease, at).await?;
        let stamp = self.stamp(&lease, &at).await;
        Ok(Opened {
            lease,
            at,
            stamp,
            entries,
        })
    }

    async fn path(&self, path: PathBuf, ticket: &OpenTicket) -> Result<Arrival, OpenError> {
        let look = path.clone();
        let found = tokio::task::spawn_blocking(move || on_disk(&look))
            .await
            .map_err(|_| OpenError::Cancelled)??;
        let (file, rest) = match found {
            OnDisk::Folder => return Ok(Arrival::Folder(path)),
            OnDisk::Missing => return Err(OpenError::Missing),
            OnDisk::File(file, rest) => (file, rest),
        };
        let mut lease = self.container(&container_path(&file)?, ticket).await?;
        let mut at = root_of(lease.id().clone());
        for name in rest {
            at = at.join(&name).map_err(|_| OpenError::Missing)?;
            match lease.fs().stat(&at, true).await?.kind {
                EntryKind::Directory => {}
                EntryKind::File => {
                    // An archive in the archive. `lease` is held until the
                    // inner one is open.
                    lease = self.container(&at, ticket).await?;
                    at = root_of(lease.id().clone());
                }
                _ => return Err(OpenError::Missing),
            }
        }
        self.listed(lease, at).await.map(Arrival::Archive)
    }

    /// Whether the archive `lease` shows changed on disk, and what `at` is
    /// now.
    /// `device` is what [`device_under`] said when it was opened, `asked`
    /// whether the user wants it, not a watch.
    pub(crate) async fn refresh(
        &self,
        lease: &MountLease,
        at: &VPath,
        device: Option<u64>,
        asked: bool,
    ) -> Refreshed {
        let ticket = OpenTicket::default();
        let current = match asked {
            true => self.table().refresh_asked(lease).await,
            false => self.table().refresh(lease).await,
        };
        let err = match current {
            Ok(true) => return Refreshed::Same,
            Ok(false) => match self.place(at, &ticket).await {
                Ok(opened) => return Refreshed::Reopened(opened),
                Err(err) => err,
            },
            Err(err) => err.into(),
        };
        match err {
            OpenError::Missing => {
                let to = self.nearest_outside(at).await;
                let with_its_drive = drive_gone(at, device).await;
                Refreshed::Gone { to, with_its_drive }
            }
            err => Refreshed::Unreadable(err),
        }
    }

    /// The nearest place that can be shown around the archive `at` is in:
    /// a folder of the archive around it, or the folder on disk.
    async fn nearest_outside(&self, at: &VPath) -> Arrival {
        let mut at = at.clone();
        loop {
            let Some(container) = at.mount().parent() else {
                return Arrival::Folder(PathBuf::from("/"));
            };
            let folder = container.parent().unwrap_or_else(|| container.clone());
            if let Ok(dir) = duet_vfs::local::local_path(&folder) {
                return Arrival::Folder(nearest_folder(dir).await);
            }
            if let Ok(opened) = self.place(&folder, &OpenTicket::default()).await {
                return Arrival::Archive(opened);
            }
            at = folder;
        }
    }

    /// Waits until nothing keeps an archive in one of `files` open, so the
    /// drive holding them can be unmounted; at most `limit`.
    /// A file may be a typed path that goes on inside its archive.
    pub(crate) async fn wait_closed(&self, files: &[PathBuf], limit: Duration) {
        let on = |id: &MountId| {
            crate::location::container_on_disk(&root_of(id.clone()))
                .is_some_and(|archive| files.iter().any(|file| file.starts_with(&archive)))
        };
        let closed = async {
            loop {
                // In this order: an opening that ends well is among the
                // live ones before it is no longer in progress.
                self.table().idle(on).await;
                if !self.table().live().iter().any(|mount| on(&mount.id)) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let _ = tokio::time::timeout(limit, closed).await;
    }

    /// The end of the app: removes the temporary copies. Blocking, off the
    /// UI thread; the windows are gone. A viewer's thread may still be
    /// letting go of its archive: that is given a moment before what is
    /// left is reported (in a debug build).
    pub(crate) fn shut_down(&self) {
        let deadline = Instant::now() + Duration::from_millis(500);
        let in_use = || !self.table().busy().is_empty() || !self.table().live().is_empty();
        while in_use() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(report) = self.table().leak_report() {
            tracing::warn!(target: "duet_ui::archives", "{report}");
        }
        self.table().shutdown();
    }
}

/// Reads the first [`PROOF`] bytes of `at`.
async fn read_some(lease: &MountLease, at: &VPath) -> Result<(), Box<VfsError>> {
    use tokio::io::AsyncReadExt as _;
    let mut reader = lease.fs().open_read(at).await?.take(PROOF);
    tokio::io::copy(&mut reader, &mut tokio::io::sink())
        .await
        .map_err(|err| Box::new(VfsError::from_io(err).with_path(at.clone())))?;
    Ok(())
}

/// `dir`, or the nearest folder above it that can be listed.
async fn nearest_folder(dir: PathBuf) -> PathBuf {
    tokio::task::spawn_blocking(move || {
        let found = dir.ancestors().find(|dir| std::fs::read_dir(dir).is_ok());
        found.unwrap_or(&dir).to_path_buf()
    })
    .await
    .unwrap_or_else(|_| PathBuf::from("/"))
}

/// The device of the folder holding the archive file on disk that `at` is
/// in.
pub(crate) async fn device_under(at: &VPath) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    let folder = crate::location::container_on_disk(at)?
        .parent()?
        .to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::metadata(folder).ok().map(|m| m.dev()))
        .await
        .ok()
        .flatten()
}

/// Whether the archive file on disk that `at` is in is gone because what
/// holds it is.
async fn drive_gone(at: &VPath, device: Option<u64>) -> bool {
    let Some(file) = crate::location::container_on_disk(at) else {
        return false;
    };
    let there = tokio::task::spawn_blocking(move || std::fs::symlink_metadata(file).is_ok());
    if there.await.unwrap_or(true) {
        return false;
    }
    let now = device_under(at).await;
    now.is_none() || (device.is_some() && now != device)
}

/// `file` as the mount table names it.
pub(crate) fn container_path(file: &Path) -> Result<VPath, OpenError> {
    crate::file_table::local_vpath(file).map_err(|_| {
        OpenError::Failed(Box::new(VfsError::new(
            ErrorKind::Fatal,
            "its path is not valid UTF-8. Rename the file or its folder first.",
        )))
    })
}

/// The entries of `at`, a folder in the archive `lease` keeps open.
pub(crate) async fn list(lease: &MountLease, at: &VPath) -> Result<Vec<DirEntry>, Box<VfsError>> {
    let options = ListOpts {
        fields: ListFields::MODIFIED | ListFields::MODE,
        follow_symlinks: false,
    };
    let mut stream = lease.fs().read_dir(at, options);
    let mut entries = Vec::new();
    while let Some(chunk) = stream.next().await {
        entries.extend(chunk?);
    }
    Ok(entries)
}

/// [`list`] of `at`, or of the nearest folder above it when it is gone.
pub(crate) async fn list_nearest(
    lease: &MountLease,
    mut at: VPath,
) -> Result<(VPath, Vec<DirEntry>), Box<VfsError>> {
    loop {
        match list(lease, &at).await {
            Ok(entries) => return Ok((at, entries)),
            Err(err) => match (err.kind(), at.parent()) {
                (ErrorKind::NotFound | ErrorKind::Conflict, Some(up)) => at = up,
                _ => return Err(err),
            },
        }
    }
}

/// What a test holds (`listing_gate::hold`) to keep back the trial of a
/// password for the archive on disk `file`, or for one in it.
#[cfg(test)]
pub(crate) fn trying_gate(file: &Path) -> PathBuf {
    file.join("\0password")
}

/// Has a search hang at a file, as on a drive that does not answer: its
/// thread waits and sees no cancelling.
#[cfg(test)]
pub(crate) mod search_gate {
    use std::sync::{Condvar, Mutex, MutexGuard};

    /// The name searches hang at, and how many do.
    static HELD: Mutex<(Option<String>, usize)> = Mutex::new((None, 0));
    static CHANGED: Condvar = Condvar::new();

    fn held() -> MutexGuard<'static, (Option<String>, usize)> {
        HELD.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lets the searches go on when dropped.
    pub(crate) struct Held;

    pub(crate) fn hold(name: &str) -> Held {
        held().0 = Some(name.to_string());
        Held
    }

    impl Drop for Held {
        fn drop(&mut self) {
            held().0 = None;
            CHANGED.notify_all();
        }
    }

    /// How many searches hang now.
    pub(crate) fn waiting() -> usize {
        held().1
    }

    pub(super) fn pass(name: &str) {
        let mut state = held();
        while state.0.as_deref() == Some(name) {
            state.1 += 1;
            state = CHANGED.wait(state).unwrap_or_else(|e| e.into_inner());
            state.1 -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_opens_archives_and_not_documents_that_are_zips() {
        for name in [
            "a.zip",
            "A.ZIP",
            "a.7z",
            "lib.a",
            "x.ar",
            "a.tar",
            "a.tar.gz",
            "a.tgz",
            "a.tar.bz2",
            "a.tar.xz",
            "a.tar.zst",
            "a.iso",
        ] {
            assert!(enter_opens(name), "{name}");
        }
        for name in [
            "a.jar",
            "a.docx",
            "a.odt",
            "a.epub",
            "a.cbz",
            "a.cb7",
            "a.apk",
            "a.deb",
            "a.gz",
            "zip",
            "a.zip.txt",
            "a",
        ] {
            assert!(!enter_opens(name), "{name}");
        }
    }

    /// An empty zip in a folder of its own, and a table to open it with.
    fn fixture(runtime: &tokio::runtime::Runtime) -> (tempfile::TempDir, VPath, Archives) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().canonicalize().unwrap().join("a.zip");
        let mut empty = b"PK\x05\x06".to_vec();
        empty.resize(22, 0);
        std::fs::write(&file, empty).unwrap();
        let config = MountTableConfig {
            spill_root: Some(dir.path().join("cache")),
            ..MountTableConfig::default()
        };
        let archives = Archives::new(config, ArchiveLimits::DEFAULT, runtime.handle().clone());
        let file = container_path(&file).unwrap();
        (dir, file, archives)
    }

    fn opened(result: Result<Arrival, OpenError>) -> Opened {
        match result.unwrap() {
            Arrival::Archive(opened) => opened,
            Arrival::Folder(dir) => panic!("at {}", dir.display()),
        }
    }

    /// Giving up another password, or a wrong one, does not take away the one
    /// that opens other files of the archive.
    #[test]
    fn a_password_that_is_not_kept_leaves_the_one_before() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (_dir, file, archives) = fixture(&runtime);
        let mount = MountId::Nested {
            scheme: Scheme::new("zip").unwrap(),
            parent: Arc::new(file),
        };
        let cache = &archives.passwords;
        let known = || runtime.block_on(cache.secret(&mount, 0));
        let trial = |keep, before| {
            let typed = Secret::from_slice(b"typed");
            let trial = Trial {
                cache,
                mount: &mount,
                serial: typed.serial(),
                before,
                keep,
            };
            cache.set(&mount, typed).unwrap();
            trial
        };
        drop(trial(false, None));
        assert!(known().is_none());
        cache.set(&mount, Secret::from_slice(b"old")).unwrap();
        drop(trial(false, known()));
        assert_eq!(known().unwrap().expose(), b"old");
        drop(trial(true, known()));
        assert_eq!(known().unwrap().expose(), b"typed");
    }

    #[test]
    fn a_damaged_archive_is_said_in_plain_words() {
        for (message, whole, partly) in [
            (
                "zip archive: not a zip archive: too short for an end record",
                "it is damaged or isn\u{2019}t a zip file.",
                "it is damaged.",
            ),
            (
                "RPM package: corrupt package at offset 0: not an RPM package",
                "it is damaged or isn\u{2019}t an RPM package.",
                "it is damaged.",
            ),
            (
                "7z archive: its end is missing",
                "its end is missing",
                "its end is missing",
            ),
            (
                "RAR archive: it is not a RAR archive",
                "it is damaged or isn\u{2019}t a RAR file.",
                "it is damaged.",
            ),
            (
                "disc image: not available now",
                "not available now",
                "not available now",
            ),
            (
                "tar archive: corrupt tar archive at offset 9: a continuation (not supported)",
                "a continuation (not supported)",
                "a continuation (not supported)",
            ),
            (
                "it is nested\nan",
                "it is nested[U+000A]an",
                "it is nested[U+000A]an",
            ),
        ] {
            assert_eq!(archive_trouble(message, false), whole);
            assert_eq!(archive_trouble(message, true), partly);
        }
    }

    /// The messages come from another crate: a damaged file of each format
    /// gives the sentence for it. (Not RAR, which is no folder yet.)
    #[test]
    fn rubbish_is_said_to_be_no_file_of_its_format() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (dir, _, archives) = fixture(&runtime);
        // One member, and rubbish after it.
        let mut tar = vec![0u8; 512];
        tar[0] = b'a';
        tar[100..107].copy_from_slice(b"0000644");
        tar[124..135].copy_from_slice(b"00000000000");
        tar[148..156].copy_from_slice(b"        ");
        tar[156] = b'0';
        tar[257..265].copy_from_slice(b"ustar\x0000");
        let sum: u32 = tar.iter().map(|&b| u32::from(b)).sum();
        tar[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        // Its volume descriptor is where it should be, and that is all.
        let mut image = vec![0u8; 16 * 2048];
        image.extend(b"\x01CD001\x01");
        let damaged = |file: &str| format!("it is damaged or isn\u{2019}t {file}.");
        let cut = "its end is missing. It may be an incomplete download, or one part of a \
                   split archive";
        for (name, begins, why) in [
            ("a.zip", &b"PK\x03\x04"[..], damaged("a zip file")),
            ("a.cab", b"MSCF\0\0\0\0", damaged("a cabinet file")),
            ("a.a", b"!<arch>\nrubbish", damaged("an ar archive")),
            (
                "a.deb",
                b"!<arch>\ndebian-binary   ",
                damaged("a Debian package"),
            ),
            ("a.rpm", b"\xed\xab\xee\xdb", damaged("an RPM package")),
            ("a.tar", &tar, damaged("a tar file")),
            ("a.iso", &image, damaged("a disc image")),
            ("a.7z", b"7z\xbc\xaf\x27\x1c", cut.to_string()),
        ] {
            let path = dir.path().canonicalize().unwrap().join(name);
            let mut bytes = begins.to_vec();
            bytes.resize(begins.len() + 4096, b'x');
            std::fs::write(&path, bytes).unwrap();
            let to = Destination::Container(container_path(&path).unwrap());
            let ticket = OpenTicket::default();
            let opening = archives.open(to, &ticket);
            let err = match runtime.block_on(opening) {
                Err(err) => err,
                Ok(_) => panic!("{name} was opened"),
            };
            let said = err.message(name).unwrap();
            let expected = format!("\u{201c}{name}\u{201d} can\u{2019}t be opened: {why}");
            assert_eq!(said, expected, "{}", err.log_text());
        }
    }

    /// What helps is only in the message: closing another archive.
    #[test]
    fn a_lack_of_memory_is_said_as_it_is() {
        let why = "its list of files takes 50 MiB. Close one and try again";
        let e = OpenError::from(Box::new(VfsError::new(ErrorKind::Memory, why)));
        let shown = e.message("a.7z").unwrap();
        assert_eq!(
            shown,
            format!("\u{201c}a.7z\u{201d} can\u{2019}t be opened: {why}")
        );
    }

    #[test]
    fn the_settings_reach_the_mount_table() {
        let default = limits_from(&duet_config::VfsSettings::default());
        assert_eq!(default.0, duet_vfs::mount::DEFAULT_MAX_NESTING);
        assert_eq!(default.1, ArchiveLimits::DEFAULT);
        let (nesting, limits) = limits_from(&duet_config::VfsSettings {
            max_nesting: 2,
            archive_max_members: 2_000_000,
            archive_max_total_size: 7 << 20,
            archive_max_ratio: 20,
        });
        assert_eq!(nesting, 2);
        assert_eq!(limits.max_members, 2_000_000);
        assert_eq!(limits.max_nodes, 4_000_000);
        assert_eq!(limits.max_total_size, 7 << 20);
        assert_eq!(limits.max_ratio, 20);
    }

    /// The limits' own idea of the settings' maxima, for the error text.
    #[test]
    fn the_settings_maxima_are_the_ones_the_errors_know() {
        let (_, limits) = limits_from(&duet_config::VfsSettings {
            archive_max_members: u64::MAX,
            archive_max_ratio: u64::MAX,
            ..Default::default()
        });
        assert_eq!(limits.max_members, ArchiveLimits::MOST_MEMBERS);
        assert_eq!(limits.max_ratio, ArchiveLimits::MOST_RATIO);
    }

    /// Cancelled before it starts, nothing is opened; cancelled once it is
    /// open, whoever has it can go on reading.
    #[test]
    fn a_ticket_cancels_only_an_opening_still_running() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (_dir, file, archives) = fixture(&runtime);
        runtime.block_on(async {
            let ticket = OpenTicket::default();
            ticket.cancel();
            let result = archives
                .open(Destination::Container(file.clone()), &ticket)
                .await;
            assert!(matches!(result, Err(OpenError::Cancelled)));
            assert!(archives.table().live().is_empty());

            let ticket = OpenTicket::default();
            let result = archives.open(Destination::Container(file), &ticket).await;
            let open = opened(result);
            ticket.cancel();
            assert_eq!(list(&open.lease, &open.at).await.unwrap().len(), 0);
        });
    }

    /// What a tab was asked to open may be a folder in the archive, as
    /// typed: the archive is still what keeps the drive busy.
    #[test]
    fn waiting_for_an_archive_to_close_goes_by_its_file() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (dir, file, archives) = fixture(&runtime);
        let ticket = OpenTicket::default();
        let result = runtime.block_on(archives.open(Destination::Container(file), &ticket));
        let open = opened(result);
        let dir = dir.path().canonicalize().unwrap();
        let limit = Duration::from_millis(150);
        for (typed, waits) in [
            ("a.zip", true),
            ("a.zip/docs", true),
            ("a.zip2", false),
            ("", false),
        ] {
            let started = Instant::now();
            runtime.block_on(archives.wait_closed(&[dir.join(typed)], limit));
            assert_eq!(started.elapsed() >= limit, waits, "{typed}");
        }
        drop(open);
    }

    /// What is known of a password is known of that password, that file, and the
    /// archive as it is open now.
    #[test]
    fn a_confirmed_password_is_one_for_one_file_of_one_opening() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (_dir, file, archives) = fixture(&runtime);
        let open = || {
            let to = Destination::Container(file.clone());
            opened(runtime.block_on(archives.open(to, &OpenTicket::default())))
        };
        let first = open();
        let (at, other) = (first.at.join("a").unwrap(), first.at.join("b").unwrap());
        assert!(!archives.is_confirmed(&first.lease, &at, 1));
        archives.confirm(&first.lease, &at, 1);
        assert!(archives.is_confirmed(&first.lease, &at, 1));
        assert!(!archives.is_confirmed(&first.lease, &at, 2));
        assert!(!archives.is_confirmed(&first.lease, &other, 1));
        // Another tab in it.
        let same = open();
        assert!(archives.is_confirmed(&same.lease, &at, 1));
        drop((first, same));
        let limit = Duration::from_secs(10);
        runtime.block_on(archives.wait_closed(&[_dir.path().to_path_buf()], limit));
        let again = open();
        assert!(!archives.is_confirmed(&again.lease, &at, 1));
        // The one that is gone is forgotten, and there is a limit.
        for serial in 0..2 * Confirmed::MOST as u64 {
            archives.confirm(&again.lease, &at, serial);
        }
        assert_eq!(archives.confirmed.lock().len(), Confirmed::MOST);
        assert!(!archives.is_confirmed(&again.lease, &at, 0));
        assert!(archives.is_confirmed(&again.lease, &at, 2 * Confirmed::MOST as u64 - 1));
    }

    /// Quitting waits a moment for a viewer still closing its archive, and
    /// leaves no temporary copies.
    #[test]
    fn shutting_down_leaves_nothing_behind() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (dir, file, archives) = fixture(&runtime);
        let ticket = OpenTicket::default();
        let result = runtime.block_on(archives.open(Destination::Container(file), &ticket));
        let open = opened(result);
        // A viewer's thread that is a little late.
        let late = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(open);
        });
        archives.shut_down();
        assert!(archives.table().live().is_empty());
        late.join().unwrap();
        let left = std::fs::read_dir(dir.path().join("cache")).map_or(0, Iterator::count);
        assert_eq!(left, 0);
    }
}
