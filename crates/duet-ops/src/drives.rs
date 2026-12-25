// SPDX-License-Identifier: MIT
//! Which drives a moved file is not entrusted to.
//!
//! A move removes a source once the copy was flushed. On a drive without a
//! journal that is not enough in two cases, and in both of them no question to
//! the drive finds out: nothing shows it, and comparing the files only shows
//! what the kernel still has in memory. So the source is kept, and the report
//! says why ([`why_kept`]). Copies are made as always.
//!
//! - **A write to it failed.** The kernel reports that once, and nothing writes
//!   the lost block again: the next flush has nothing to do and says "fine".
//!   It can have been a block of a folder or of the list of used blocks, so
//!   every file there is in question, also those of another job, until the
//!   drive is mounted again and what is on it is read afresh. [`Watched`],
//!   which every call of a job goes through, notes such failures, whoever made
//!   the call and whatever became of the answer: in the process
//!   ([`remember`]), and in the job's journal
//!   ([`JournalRecord::DriveFailed`]), from which the scan at the next start
//!   puts them back.
//! - **A job goes on there after it was mounted again** (a resume after a power
//!   cut, a re-run after the drive was pulled out). The list of used blocks may
//!   not have been written before the cut, and new files are then written over
//!   finished ones, which were already compared.
//!
//! A drive that is certain to have a journal has neither
//! ([`FileSystem::journal_is_certain`]). What is left there is a *file* whose
//! own content could not be written: its flush fails once and succeeds the next
//! time, with the content in memory only. That is remembered by file.
//!
//! A mount is known by its id, which Linux gives out only once since 6.8 (until
//! the next boot). Before, ids are used again. Both doubts are resolved in
//! favour of the source: such an id is enough to say "that is the one that
//! failed", and not to say "that is still the one the job began on".

use std::collections::HashSet;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};

use async_trait::async_trait;
use duet_platform::mounts::mountinfo;
use duet_types::{
    Caps, ErrorKind, MetaPatch, Metadata, Result, Timestamp, UnixPathBuf, VPath, VfsError,
};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CommitOutcome, ConfineRoot, ContentTraits,
    CopyOutcome, DeviceIdentity, DirEntry, EntryIdentity, FileSystem, ListOpts, LocalFs, Mode,
    PendingBytes, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle, VolumeStats, WriteOpts,
    Writers,
};
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWrite;
use tokio::runtime::Handle;

use crate::anchor::AnchorRole;
use crate::plan::Plan;

/// One time a drive was mounted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mount {
    /// `st_dev`.
    pub dev: Option<u64>,
    /// Its ids ([`DeviceIdentity::mount_id`]): several if the drive could be
    /// reached in several places. None: not known.
    pub ids: Vec<u64>,
    /// The boot they were given out in ([`boot_id`]).
    pub boot: String,
}

/// What a [`Plan`] knows of the drives it writes to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drives {
    /// The mounts the job wrote to when it began. `None` in the plan of a job
    /// that has not begun; none of them known in a journal from before the
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) began_on: Option<Vec<Mount>>,
    /// Mounts a write to which had failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) failed: Vec<Mount>,
}

impl Drives {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Drives::default()
    }

    /// For the plan of a job that goes on where `original`'s stopped.
    pub(crate) fn of_the_rest(original: &Plan) -> Drives {
        let drives = &original.drives;
        Drives {
            // (A plan that has none is this process's: a journal's has.)
            began_on: Some(
                drives
                    .began_on
                    .clone()
                    .unwrap_or_else(|| begins_on(original)),
            ),
            failed: drives.failed.clone(),
        }
    }
}

/// The mounts `plan` was made for, in this boot.
pub(crate) fn begins_on(plan: &Plan) -> Vec<Mount> {
    let anchors = plan.anchors.iter();
    anchors
        .filter(|anchor| anchor.role == AnchorRole::Destination && anchor.dev.is_some())
        .map(|anchor| Mount {
            dev: anchor.dev,
            ids: anchor.mount_id.into_iter().collect(),
            boot: boot_id().to_string(),
        })
        .collect()
}

/// The kernel's name for this boot; empty if it does not tell.
fn boot_id() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id");
        id.unwrap_or_default().trim().to_string()
    })
}

/// From here on a mount id is never given out again (Linux 6.8).
const FIRST_UNIQUE: u64 = 1 << 31;

impl Mount {
    /// The one `at` is on (a symlink is followed), by the id it has there.
    async fn of(fs: &dyn FileSystem, at: &VPath) -> Option<Mount> {
        let DeviceIdentity { dev, mount_id } = fs.device_of(at).await.ok()?;
        Some(Mount {
            dev,
            ids: mount_id.into_iter().collect(),
            boot: boot_id().to_string(),
        })
    }

    /// The same with the ids it has in all other places: the drive stays
    /// mounted until it is gone from the last of them.
    async fn everywhere(mut self) -> Mount {
        let table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
        for other in mountinfo::parse_mountinfo(&table) {
            if Some(libc::makedev(other.dev_major, other.dev_minor)) != self.dev {
                continue;
            }
            let at = other.mount_point.to_str().map(UnixPathBuf::new);
            if let Some(Ok(at)) = at
                && let Ok(there) = LocalFs.device_of(&VPath::local(at)).await
                && there.dev == self.dev
                && let Some(id) = there.mount_id
                && !self.ids.contains(&id)
            {
                self.ids.push(id);
            }
        }
        self
    }

    fn shares_an_id(&self, other: &Mount) -> bool {
        self.ids.iter().any(|id| other.ids.contains(id))
    }

    /// Whether it can be the same: also if that cannot be told.
    fn may_be(&self, other: &Mount) -> bool {
        self.dev == other.dev
            && self.boot == other.boot
            && (self.ids.is_empty() || other.ids.is_empty() || self.shares_an_id(other))
    }

    /// Whether it is certain to be the same.
    fn is_surely(&self, other: &Mount) -> bool {
        let unique = |mount: &Mount| mount.ids.iter().all(|id| *id >= FIRST_UNIQUE);
        self.dev.is_some()
            && self.may_be(other)
            && self.shares_an_id(other)
            && !self.boot.is_empty()
            && unique(self)
            && unique(other)
    }
}

/// What failed, for as long as this process lives.
#[derive(Default)]
struct Failed {
    mounts: Vec<Mount>,
    /// Files whose content could not be written: on a drive with a journal only
    /// they are in question.
    files: HashSet<FileId>,
}

/// Device, number and time of birth: numbers are used again.
type FileId = (u64, u64, Option<Timestamp>);

async fn file_id(fs: &dyn FileSystem, at: &VPath) -> Option<FileId> {
    let meta = fs.stat(at, false).await.ok()?;
    let is_file = meta.kind.is_file();
    is_file.then_some((meta.dev?, meta.ino?, meta.created))
}

static FAILED: Mutex<Option<Failed>> = Mutex::new(None);

fn failed<T>(with: impl FnOnce(&mut Failed) -> T) -> T {
    let mut failed = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    with(failed.get_or_insert_default())
}

/// A write to `mounts` failed.
pub(crate) fn remember(mounts: &[Mount]) {
    failed(|failed| {
        for mount in mounts.iter().filter(|mount| mount.boot == boot_id()) {
            add(&mut failed.mounts, mount);
        }
    });
}

/// Puts `mount` in `known`, and returns whether it is new there. One without
/// an id stays one that can be any: it is never taken for another.
fn add(known: &mut Vec<Mount>, mount: &Mount) -> bool {
    if known.contains(mount) {
        return false;
    }
    let same = |known: &&mut Mount| known.may_be(mount) && known.shares_an_id(mount);
    match known.iter_mut().find(same) {
        Some(known) => {
            known.learn(mount);
            false
        }
        None => {
            known.push(mount.clone());
            true
        }
    }
}

impl Mount {
    fn learn(&mut self, other: &Mount) {
        for id in &other.ids {
            if !self.ids.contains(id) {
                self.ids.push(*id);
            }
        }
    }
}

fn file_failed(file: FileId) {
    failed(|failed| failed.files.insert(file));
}

/// All that is known to have failed, for the journal of a job that begins.
pub(crate) fn known_to_have_failed() -> Vec<Mount> {
    failed(|failed| failed.mounts.clone())
}

/// Whether a write to `now` failed, by whatever way it was reached.
async fn has_failed(now: &Mount) -> bool {
    let same_drive = |known: &Mount| known.dev == now.dev && known.boot == now.boot;
    if !failed(|failed| failed.mounts.iter().any(same_drive)) {
        return false;
    }
    let now = now.clone().everywhere().await;
    failed(|failed| {
        let has = failed.mounts.iter().any(|known| known.may_be(&now));
        if has {
            // Mounted in one more place since: that counts as long as it lasts.
            add(&mut failed.mounts, &now);
        }
        has
    })
}

/// Why the source of a move is not removed although `copy` (or, without one,
/// every folder a file of the job can be in: `folders`) is in order; `None` if
/// it can be (module docs). `began_on`: of a job that goes on after another.
pub(crate) async fn why_kept(
    fs: &dyn FileSystem,
    began_on: Option<&[Mount]>,
    copy: Option<&VPath>,
    folders: &[VPath],
) -> Option<String> {
    // Not the copy: a symlink leads somewhere else.
    let parent = copy.and_then(VPath::parent);
    for at in parent.as_ref().map_or(folders, std::slice::from_ref) {
        if fs.journal_is_certain(at).await {
            if let Some(copy) = copy
                && !failed(|failed| failed.files.is_empty())
                && let Some(id) = file_id(fs, copy).await
                && failed(|failed| failed.files.contains(&id))
            {
                return Some(format!(
                    "{copy} could not be written to the drive when it was flushed before, and that \
                     another flush succeeds does not mean that it is there. Delete that copy and \
                     move again"
                ));
            }
            continue;
        }
        let Some(now) = Mount::of(fs, at).await else {
            return Some(format!("it cannot be told which drive {at} is on"));
        };
        if has_failed(&now).await {
            return Some(format!(
                "a write to the drive {at} is on failed. That drive keeps no journal, so more can \
                 be missing there than was reported. Unplug it and plug it in again (or unmount it \
                 and mount it again), then move again"
            ));
        }
        if let Some(began_on) = began_on
            && !began_on.iter().any(|then| then.is_surely(&now))
        {
            return Some(format!(
                "the drive {at} is on was mounted again since the operation began, or that cannot \
                 be told. It keeps no journal, so a copy finished before can be damaged without a \
                 sign of it. Check the drive for errors, then move again"
            ));
        }
    }
    None
}

/// What a call does, for what its error means.
#[derive(Clone, Copy, PartialEq)]
enum Call {
    /// It makes sure that what was written is on the drive.
    Flush,
    /// It changes something. Refusals are common, and mean nothing.
    Change,
}

/// Whether something that was written can be missing on the drive after `e`.
/// When in doubt it can.
fn lost_a_write(call: Call, e: &VfsError) -> bool {
    use std::error::Error as _;
    let io = e.source().and_then(|s| s.downcast_ref::<std::io::Error>());
    means_a_lost_write(call, e.kind(), io.and_then(std::io::Error::raw_os_error))
}

fn means_a_lost_write(call: Call, kind: ErrorKind, errno: Option<i32>) -> bool {
    match (call, errno) {
        // Nothing was asked of the drive.
        (Call::Flush, Some(errno)) => !matches!(
            errno,
            libc::ENOENT
                | libc::ENOTDIR
                // A commit also gives the file its name.
                | libc::EEXIST
                | libc::EISDIR
                | libc::ENOTEMPTY
                | libc::EXDEV
                | libc::ELOOP
                | libc::ENAMETOOLONG
                | libc::EACCES
                | libc::EPERM
                | libc::EMFILE
                | libc::ENFILE
        ),
        (Call::Flush, None) => !matches!(
            kind,
            ErrorKind::NotFound | ErrorKind::Conflict | ErrorKind::CrossMount
        ),
        (Call::Change, errno) => matches!(
            errno,
            Some(
                libc::EIO
                    | libc::ENXIO
                    | libc::ENODEV
                    | libc::ENOMEDIUM
                    | libc::EROFS
                    | libc::ETIMEDOUT
                    | libc::EREMOTEIO
                    | libc::EBADMSG
                    | libc::EUCLEAN
                    | libc::ENOTCONN
                    | libc::ECONNABORTED
                    | libc::ESHUTDOWN
            )
        ),
    }
}

/// Puts a failed drive in the job's journal, and returns once it is there.
pub(crate) type Tell = Box<dyn Fn(Mount) -> BoxFuture<'static, ()> + Send + Sync>;

/// A backend whose failed writes and flushes are remembered (module docs):
/// each is noted before its answer is given, so that no caller can forget to,
/// and none that has stopped waiting is needed for it.
pub(crate) struct Watched<'a> {
    fs: Backend<'a>,
    notes: Arc<Notes>,
}

enum Backend<'a> {
    Shared(Arc<dyn FileSystem>),
    Borrowed(&'a (dyn FileSystem + 'a)),
}

impl<'a> Deref for Backend<'a> {
    type Target = dyn FileSystem + 'a;

    fn deref(&self) -> &Self::Target {
        match self {
            Backend::Shared(fs) => &**fs,
            Backend::Borrowed(fs) => *fs,
        }
    }
}

#[derive(Default)]
struct Notes {
    tell: Option<Tell>,
    /// What the journal has.
    told: Mutex<Vec<Mount>>,
}

impl Watched<'static> {
    /// For a job whose journal has `known`, and is written to with `tell`.
    pub(crate) fn new(fs: Arc<dyn FileSystem>, tell: Tell, known: Vec<Mount>) -> Self {
        Watched {
            fs: Backend::Shared(fs),
            notes: Arc::new(Notes {
                tell: Some(tell),
                told: Mutex::new(known),
            }),
        }
    }

    /// Without a journal: the job it prepares has all that is known in its own.
    pub(crate) fn unwritten(fs: Arc<dyn FileSystem>) -> Self {
        Watched {
            fs: Backend::Shared(fs),
            notes: Arc::default(),
        }
    }
}

impl<'a> Watched<'a> {
    /// [`Watched::unwritten`] of a backend that is not shared.
    pub(crate) fn borrowed(fs: &'a dyn FileSystem) -> Self {
        Watched {
            fs: Backend::Borrowed(fs),
            notes: Arc::default(),
        }
    }
}

impl Notes {
    /// A write to the drive of the first of `at` that is there failed.
    async fn drive_failed(&self, fs: &dyn FileSystem, at: &[VPath]) {
        for at in at {
            let Some(mount) = Mount::of(fs, at).await else {
                continue;
            };
            if !fs.journal_is_certain(at).await {
                self.mount_failed(mount).await;
            }
            return;
        }
    }

    async fn mount_failed(&self, mount: Mount) {
        let mount = mount.everywhere().await;
        remember(std::slice::from_ref(&mount));
        let is_new = {
            let mut told = self.told.lock().unwrap();
            add(&mut told, &mount)
        };
        if let Some(tell) = &self.tell
            && is_new
        {
            tell(mount).await;
        }
    }
}

/// Where to ask which drive `p` itself is on: the folder it is in, which
/// may be the only thing left.
fn around(p: &VPath) -> Vec<VPath> {
    p.parent().into_iter().chain([p.clone()]).collect()
}

impl Watched<'_> {
    async fn note<T>(&self, call: Call, at: &[VPath], answer: Result<T>) -> Result<T> {
        if let Err(e) = &answer
            && lost_a_write(call, e)
        {
            self.notes.drive_failed(&*self.fs, at).await;
        }
        answer
    }

    /// Remembers that the content of `p` could not be written, if that is what
    /// `answer` says.
    async fn note_file(&self, p: &VPath, answer: &Result<()>) {
        if let Err(e) = answer
            && lost_a_write(Call::Flush, e)
            && let Some(id) = file_id(&*self.fs, p).await
        {
            file_failed(id);
        }
    }

    /// The mount `p` is on, unless a failed write there says nothing about the
    /// others: for what is written to later, and cannot ask then.
    async fn in_question(&self, p: &VPath) -> Option<Mount> {
        let at = p.parent()?;
        if self.fs.journal_is_certain(&at).await {
            return None;
        }
        Mount::of(&*self.fs, &at).await
    }
}

#[async_trait]
impl FileSystem for Watched<'_> {
    fn scheme(&self) -> &'static str {
        self.fs.scheme()
    }

    fn caps(&self) -> Caps {
        self.fs.caps()
    }

    fn caps_for(&self, p: &VPath) -> Caps {
        self.fs.caps_for(p)
    }

    fn content_traits(&self, p: &VPath) -> ContentTraits {
        self.fs.content_traits(p)
    }

    fn read_locality(&self, p: &VPath) -> Option<u64> {
        self.fs.read_locality(p)
    }

    fn confined(&self, roots: &[ConfineRoot]) -> Option<Arc<dyn FileSystem>> {
        self.fs.confined(roots)
    }

    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        self.fs.read_dir(p, opts)
    }

    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        self.fs.stat(p, follow).await
    }

    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        self.fs.volume_stats(p).await
    }

    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        self.fs.open_read(p).await
    }

    async fn open_regular(&self, p: &VPath) -> Result<Option<Box<dyn AsyncReadSeek>>> {
        self.fs.open_regular(p).await
    }

    async fn hold_off_writers(&self, p: &VPath) -> Result<Writers> {
        self.fs.hold_off_writers(p).await
    }

    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        let opened = self.fs.open_write(p, o).await;
        let inner = self.note(Call::Change, &around(p), opened).await?;
        Ok(match self.in_question(p).await {
            None => inner,
            Some(mount) => Box::new(WatchedWriter {
                inner,
                mount,
                notes: Arc::clone(&self.notes),
                failed: false,
            }),
        })
    }

    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
        let made = self.fs.create_dir(p, mode).await;
        self.note(Call::Change, &around(p), made).await
    }

    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
        let removed = self.fs.remove(p, kind).await;
        self.note(Call::Change, &around(p), removed).await
    }

    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
        let renamed = self.fs.rename(from, to, flags).await;
        self.note(Call::Change, &around(to), renamed).await
    }

    async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
        let linked = self.fs.link(source, dest).await;
        self.note(Call::Change, &around(dest), linked).await
    }

    async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
        let linked = self.fs.symlink(target, link_path).await;
        self.note(Call::Change, &around(link_path), linked).await
    }

    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        let set = self.fs.set_meta(p, m).await;
        self.note(Call::Change, &around(p), set).await
    }

    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        self.fs.watch(p)
    }

    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        let copied = self.fs.server_side_copy(from, to, on_progress).await;
        if matches!(&copied, Err(e) if e.path() == Some(from)) {
            // It could not be read.
            return copied;
        }
        self.note(Call::Change, &around(to), copied).await
    }

    async fn sync(&self, p: &VPath) -> Result<()> {
        let flushed = self.fs.sync(p).await;
        self.note_file(p, &flushed).await;
        // A folder that is a symlink is flushed where it leads.
        let at: Vec<VPath> = [p.clone()].into_iter().chain(p.parent()).collect();
        self.note(Call::Flush, &at, flushed).await
    }

    async fn sync_published(&self, p: &VPath) -> Result<()> {
        let flushed = self.fs.sync_published(p).await;
        self.note_file(p, &flushed).await;
        self.note(Call::Flush, &around(p), flushed).await
    }

    async fn confirm_flushed(&self, p: &VPath) -> Result<()> {
        let confirmed = self.fs.confirm_flushed(p).await;
        self.note_file(p, &confirmed).await;
        let mut at = around(p);
        // `p` may be the top folder of the drive, or a symlink to a folder.
        if confirmed.is_err() && matches!(self.fs.stat(p, true).await, Ok(meta) if meta.is_dir()) {
            at.reverse();
        }
        self.note(Call::Flush, &at, confirmed).await
    }

    async fn entry_is_only_a_name(&self, dir: &VPath) -> bool {
        self.fs.entry_is_only_a_name(dir).await
    }

    async fn journal_is_certain(&self, p: &VPath) -> bool {
        self.fs.journal_is_certain(p).await
    }

    async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
        let flushed = self.fs.sync_fs(p).await;
        let at: Vec<VPath> = [p.clone()].into_iter().chain(p.parent()).collect();
        self.note(Call::Flush, &at, flushed).await
    }

    async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn SyncHandle>>> {
        let Some(inner) = self.fs.sync_handle(p).await? else {
            return Ok(None);
        };
        Ok(Some(Box::new(WatchedHandle {
            inner,
            mount: self.in_question(p).await,
            // (It may have another name by then.)
            file: file_id(&*self.fs, p).await,
            notes: Arc::clone(&self.notes),
            runtime: Handle::current(),
        })))
    }

    fn sync_handles_supported(&self) -> bool {
        self.fs.sync_handles_supported()
    }

    fn pending_writeback_bytes(&self) -> Option<u64> {
        self.fs.pending_writeback_bytes()
    }

    fn pending_writeback_upper_bound(&self) -> Option<u64> {
        self.fs.pending_writeback_upper_bound()
    }

    async fn device_of(&self, p: &VPath) -> Result<DeviceIdentity> {
        self.fs.device_of(p).await
    }

    async fn entry_identity(&self, p: &VPath) -> Result<EntryIdentity> {
        self.fs.entry_identity(p).await
    }

    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        self.fs.exchange_replace_supported(p).await
    }
}

struct WatchedWriter {
    inner: Box<dyn AsyncWriteCommit>,
    mount: Mount,
    notes: Arc<Notes>,
    /// A write failed: noted by the call that ends the writer.
    failed: bool,
}

impl WatchedWriter {
    fn saw<T>(&mut self, answer: Poll<std::io::Result<T>>) -> Poll<std::io::Result<T>> {
        if let Poll::Ready(Err(e)) = &answer {
            let kind = ErrorKind::from_io_error(e);
            if means_a_lost_write(Call::Change, kind, e.raw_os_error()) {
                // At once, too: it may only be dropped.
                remember(std::slice::from_ref(&self.mount));
                self.failed = true;
            }
        }
        answer
    }
}

impl AsyncWrite for WatchedWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let answer = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.saw(answer)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let answer = Pin::new(&mut self.inner).poll_flush(cx);
        self.saw(answer)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let answer = Pin::new(&mut self.inner).poll_shutdown(cx);
        self.saw(answer)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let answer = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.saw(answer)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

#[async_trait]
impl AsyncWriteCommit for WatchedWriter {
    async fn commit(self: Box<Self>) -> Result<CommitOutcome> {
        let committed = self.inner.commit().await;
        if self.failed || matches!(&committed, Err(e) if lost_a_write(Call::Flush, e)) {
            self.notes.mount_failed(self.mount).await;
        }
        committed
    }

    async fn abort(self: Box<Self>) -> Result<()> {
        if self.failed {
            self.notes.mount_failed(self.mount).await;
        }
        self.inner.abort().await
    }
}

struct WatchedHandle {
    inner: Box<dyn SyncHandle>,
    /// See [`Watched::in_question`].
    mount: Option<Mount>,
    file: Option<FileId>,
    notes: Arc<Notes>,
    runtime: Handle,
}

impl SyncHandle for WatchedHandle {
    fn start_writeback(&self) {
        self.inner.start_writeback();
    }

    /// (Not called on a thread of the runtime: it blocks for the drive.)
    fn sync_data(&self) -> Result<()> {
        let flushed = self.inner.sync_data();
        if matches!(&flushed, Err(e) if lost_a_write(Call::Flush, e)) {
            if let Some(file) = self.file {
                file_failed(file);
            }
            if let Some(mount) = self.mount.clone() {
                self.runtime.block_on(self.notes.mount_failed(mount));
            }
        }
        flushed
    }

    fn pending_bytes(&self) -> PendingBytes {
        self.inner.pending_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `fn`s of the block after `header`.
    fn methods_after(source: &str, header: &str) -> Vec<String> {
        let body = &source[source.find(header).expect("header present")..];
        let end = body.find("\n}\n").expect("block closes");
        let mut found: Vec<String> = body[..end]
            .lines()
            .filter_map(|line| {
                let rest = line
                    .strip_prefix("    async fn ")
                    .or_else(|| line.strip_prefix("    fn "))?;
                Some(rest.split(['(', '<']).next()?.trim().to_string())
            })
            .collect();
        found.sort();
        found
    }

    /// A provided method left out would answer for the wrapper, not for the
    /// backend, and a new way to write or flush would go unwatched.
    #[test]
    fn the_wrappers_override_every_method() {
        let here = include_str!("drives.rs");
        for (vfs, wanted, have) in [
            (
                include_str!("../../duet-vfs/src/fs.rs"),
                "pub trait FileSystem",
                "impl FileSystem for Watched",
            ),
            (
                include_str!("../../duet-vfs/src/io.rs"),
                "pub trait AsyncWriteCommit",
                "impl AsyncWriteCommit for WatchedWriter",
            ),
            (
                include_str!("../../duet-vfs/src/sync_outcome.rs"),
                "pub trait SyncHandle",
                "impl SyncHandle for WatchedHandle",
            ),
        ] {
            let wanted = methods_after(vfs, wanted);
            assert!(wanted.len() > 1, "parsed the trait: {wanted:?}");
            assert_eq!(methods_after(here, have), wanted);
        }
    }

    fn mount(dev: u64, ids: &[u64]) -> Mount {
        Mount {
            dev: Some(dev),
            ids: ids.to_vec(),
            boot: "this one".to_string(),
        }
    }

    /// In doubt it is the one that failed, and not the one the job began on.
    #[test]
    fn a_mount_is_the_same_only_if_that_is_certain() {
        let (one, two) = (FIRST_UNIQUE + 1, FIRST_UNIQUE + 2);
        let of_another_boot = Mount {
            boot: "another".to_string(),
            ..mount(1, &[one])
        };
        let of_no_boot = Mount {
            boot: String::new(),
            ..mount(1, &[one])
        };
        let of_no_drive = Mount {
            dev: None,
            ..mount(1, &[one])
        };
        for (then, now, may_be, surely) in [
            (mount(1, &[one]), mount(1, &[one]), true, true),
            // In one more place, or no longer in all of them.
            (mount(1, &[one]), mount(1, &[two, one]), true, true),
            (mount(1, &[one]), mount(1, &[two]), false, false),
            // The number of a drive that is gone is given to the next.
            (mount(1, &[one]), mount(2, &[one]), false, false),
            // Before Linux 6.8, and where no id is known at all.
            (mount(1, &[40]), mount(1, &[40]), true, false),
            (mount(1, &[one, 40]), mount(1, &[one]), true, false),
            (mount(1, &[]), mount(1, &[one]), true, false),
            (mount(1, &[]), mount(1, &[]), true, false),
            (mount(1, &[one]), of_another_boot, false, false),
            (of_no_boot.clone(), of_no_boot, true, false),
            (of_no_drive.clone(), of_no_drive, true, false),
        ] {
            assert_eq!(then.may_be(&now), may_be, "{then:?}, {now:?}");
            assert_eq!(then.is_surely(&now), surely, "{then:?}, {now:?}");
        }
    }

    /// One without an id is not taken for the next that has one: it can still
    /// be any other.
    #[test]
    fn what_failed_is_not_narrowed_down() {
        let mut known = Vec::new();
        assert!(add(&mut known, &mount(1, &[])));
        assert!(!add(&mut known, &mount(1, &[])));
        assert!(add(&mut known, &mount(1, &[7])));
        assert!(!add(&mut known, &mount(1, &[8, 7])));
        assert!(add(&mut known, &mount(1, &[9])));
        assert_eq!(known, [mount(1, &[]), mount(1, &[7, 8]), mount(1, &[9])]);
    }

    #[test]
    fn refusals_and_what_is_not_there_are_no_lost_writes() {
        for (call, errno, lost) in [
            (Call::Flush, libc::EIO, true),
            (Call::Flush, libc::ENOSPC, true),
            (Call::Flush, libc::EROFS, true),
            (Call::Flush, libc::EINVAL, true),
            (Call::Flush, libc::ENOENT, false),
            (Call::Flush, libc::EACCES, false),
            (Call::Flush, libc::EEXIST, false),
            (Call::Change, libc::EIO, true),
            (Call::Change, libc::EROFS, true),
            (Call::Change, libc::ENODEV, true),
            (Call::Change, libc::ENOSPC, false),
            (Call::Change, libc::EEXIST, false),
            (Call::Change, libc::EOPNOTSUPP, false),
        ] {
            let e = VfsError::from_io(std::io::Error::from_raw_os_error(errno));
            assert_eq!(lost_a_write(call, &e), lost, "{e:?}");
        }
        // Found out by reading back.
        let e = VfsError::new(ErrorKind::Fatal, "it is damaged");
        assert!(lost_a_write(Call::Flush, &e));
        assert!(!lost_a_write(Call::Change, &e));
        let e = VfsError::new(ErrorKind::NotFound, "it is gone");
        assert!(!lost_a_write(Call::Flush, &e));
    }
}
