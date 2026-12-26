// SPDX-License-Identifier: MIT
//! The backend a job works with, whose failed writes and flushes are
//! remembered (the module above).

use std::any::Any;
use std::ops::Deref;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, MetaPatch, Metadata, Result, VPath, VfsError};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CommitOutcome, ConfineRoot, ContentTraits,
    CopyOutcome, DeviceIdentity, DirEntry, EntryIdentity, FileIdentity, FileSystem, ListOpts, Mode,
    PendingBytes, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle, VolumeStats, WriteOpts,
    Writers,
};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use tokio::io::AsyncWrite;
use tokio::runtime::Handle;

use super::place::{mount_over, read_only};
use super::{Because, Mount, add, failed_now, file_failed, file_id, remember_because};

/// What a call does, for what its error means.
#[derive(Clone, Copy, PartialEq)]
enum Call {
    /// It makes sure that what was written is on the drive.
    Flush,
    /// It changes something. Refusals are common, and mean nothing.
    Change,
    /// It only changes what a file or folder has besides content and name. Some
    /// drivers answer `EIO` to what they cannot do (ntfs-3g to permissions).
    SetMeta,
}

/// Whether something that was written can be missing on the drive after `e`.
/// When in doubt it can.
fn lost_a_write(call: Call, e: &VfsError) -> bool {
    means_a_lost_write(call, e.kind(), errno(e))
}

/// Whether the call only failed because somebody mounted the place `at`
/// read-only: that says nothing about the drive. (One that failed is made
/// read-only by the kernel, and its mounts are not.) A flush that finds the drive
/// itself read-only is no such case: whoever made it so may have been told of a
/// failed write instead of us. (Nor is `mount -o remount,ro`, with which the drive
/// looks like one that failed.)
fn is_so_by_choice(call: Call, e: &VfsError, at: &VPath) -> bool {
    errno(e) == Some(libc::EROFS)
        && read_only(at).is_some_and(|is| is.mount && (call != Call::Flush || !is.drive))
}

/// Whether the backend itself refused the call, without asking the drive: a
/// folder of the job is another one, or cannot be told (`local::beneath`).
pub(crate) fn is_refusal(e: &VfsError) -> bool {
    errno(e) == Some(libc::ELOOP)
}

/// What a copy made by the backend failed at: one the drive took and then did not
/// keep has lost bytes as when a flush fails, also if the answer is "full".
fn as_failed_by(e: &VfsError) -> Call {
    match duet_vfs::local::was_not_kept(e) {
        true => Call::Flush,
        false => Call::Change,
    }
}

fn reason(e: &VfsError) -> Because {
    match e.kind() {
        ErrorKind::Space => Because::Full,
        _ => Because::Broken,
    }
}

/// The kernel's, if it is known.
pub(crate) fn errno(e: &VfsError) -> Option<i32> {
    use std::error::Error as _;
    // (Not only the nearest one: a refusal can say more than its number.)
    let mut source = e.source();
    while let Some(e) = source {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            return io.raw_os_error();
        }
        source = e.source();
    }
    None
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
        (Call::SetMeta, Some(libc::EIO)) => false,
        (Call::Change | Call::SetMeta, errno) => matches!(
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

/// Puts a failed drive in the job's journal, and returns once it is there;
/// `false` if it cannot be written.
pub(crate) type Tell = Box<dyn Fn(Mount) -> BoxFuture<'static, bool> + Send + Sync>;

/// A backend whose failed writes and flushes are remembered (module docs):
/// each is noted before its answer is given, so that no caller can forget to,
/// and none that has stopped waiting is needed for it.
pub(crate) struct Watched<F> {
    fs: F,
    notes: Arc<Notes>,
}

struct Notes {
    tell: Tell,
    /// What the journal has.
    told: Mutex<Vec<Mount>>,
}

impl<F> Watched<F> {
    /// For a job whose journal has `known`, and is written to with `tell`.
    pub(crate) fn new(fs: F, tell: Tell, known: Vec<Mount>) -> Self {
        Watched {
            fs,
            notes: Arc::new(Notes {
                tell,
                told: Mutex::new(known),
            }),
        }
    }
}

/// Which drive a folder was on.
struct Place {
    at: VPath,
    mount: Mount,
}

impl Notes {
    /// A write to the drive of `on` failed.
    async fn drive_failed(&self, fs: &dyn FileSystem, on: &Place, why: Because) {
        // Before anything is waited for: a flush that ends meanwhile must not be
        // believed. (Where the journal is certain nobody asks for it.)
        if why == Because::Broken && on.mount.dev.is_some() {
            failed_now(on.mount.dev);
        }
        // Of what is mounted there now the answer about the journal is.
        let certain = fs.journal_is_certain(&on.at).await;
        if certain && on.mount.dev.is_none() {
            // It would put every other drive in question, but not this one.
            return;
        }
        if !certain || Mount::of(fs, &on.at).await.as_ref() != Some(&on.mount) {
            self.mount_failed(on.mount.clone(), why).await;
        }
    }

    async fn mount_failed(&self, mount: Mount, why: Because) {
        if why == Because::Broken {
            failed_now(mount.dev);
        }
        // At once: another job may be about to remove a source.
        remember_because(std::slice::from_ref(&mount), why);
        let mount = mount.everywhere();
        remember_because(std::slice::from_ref(&mount), why);
        // Another failure of the same drive meanwhile waits for a record of
        // its own: this one may not be written yet.
        let is_told = self
            .told
            .lock()
            .unwrap()
            .iter()
            .any(|told| told == &mount || told.has_every_id_of(&mount));
        if !is_told && (self.tell)(mount.clone()).await {
            add(&mut self.told.lock().unwrap(), &mount);
        }
    }
}

/// Where to ask which drive `p` itself is on: the folder it is in, or, if it
/// is not there (any more), the nearest one that is.
fn around(p: &VPath) -> impl Iterator<Item = VPath> + Send {
    let mut above = above(p);
    above.next().into_iter().chain([p.clone()]).chain(above)
}

/// Where to ask which drive `p` leads to: a folder that is a symlink is flushed
/// where it leads.
fn here(p: &VPath) -> impl Iterator<Item = VPath> + Send {
    [p.clone()].into_iter().chain(above(p))
}

fn above(p: &VPath) -> impl Iterator<Item = VPath> + Send + use<> {
    let mut at = p.clone();
    std::iter::from_fn(move || {
        at = at.parent()?;
        Some(at.clone())
    })
}

impl<F> Watched<F>
where
    F: Deref + Send + Sync,
    F::Target: FileSystem,
{
    /// The drive of the first of `at` that is there. To be asked before a call
    /// that writes: after a failure the drive may not answer, or something else
    /// may be mounted in its place.
    async fn drive_of(&self, at: impl Iterator<Item = VPath> + Send) -> Place {
        let mut first = None;
        for at in at {
            let mount = match self.fs.device_of(&at).await {
                Ok(found) => Mount::from(found),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    first.get_or_insert(at);
                    continue;
                }
                // Not asked. (What a symlink leads to is not where it writes.)
                Err(e) if is_refusal(&e) => Mount::unknown(),
                Err(_) => mount_over(&at).unwrap_or_else(Mount::unknown),
            };
            return Place { at, mount };
        }
        Place {
            at: first.expect("a path has a place"),
            mount: Mount::unknown(),
        }
    }

    /// `on`: where the call was about to write.
    async fn note<T>(&self, call: Call, on: &Place, answer: Result<T>) -> Result<T> {
        if let Err(e) = &answer
            && lost_a_write(call, e)
            && !is_so_by_choice(call, e, &on.at)
        {
            self.notes.drive_failed(self, on, reason(e)).await;
        }
        answer
    }

    /// Remembers that the content of `p` could not be written, if that is what
    /// `answer` says. `file`: what it was before.
    async fn note_file(&self, p: &VPath, file: Option<FileIdentity>, answer: &Result<()>) {
        if let Err(e) = answer
            && lost_a_write(Call::Flush, e)
        {
            let now = match file {
                None => file_id(self, p).await,
                known => known,
            };
            if let Some(file) = now {
                file_failed(file);
            }
        }
    }

    /// What `flush` answers, which was asked for the content of `file` at `p`, if
    /// it is known, and for the drive of `on`. One that panics counts as failed: it
    /// can have been told of a failed write, and the kernel tells that once.
    async fn flushed<T>(
        &self,
        on: &[&Place],
        p: &VPath,
        file: Option<FileIdentity>,
        flush: impl Future<Output = Result<T>> + Send,
    ) -> Result<T> {
        match AssertUnwindSafe(flush).catch_unwind().await {
            Ok(answer) => answer,
            Err(panic) => {
                self.note_file(p, file, &Err(not_answered())).await;
                for on in on {
                    let _ = self.note::<()>(Call::Flush, on, Err(not_answered())).await;
                }
                resume_unwind(panic)
            }
        }
    }

    /// The mount of `on`, unless a failed write there says nothing about the
    /// others: for what is written to later, and cannot ask then.
    async fn in_question(&self, on: Place) -> Option<Mount> {
        (!self.fs.journal_is_certain(&on.at).await).then_some(on.mount)
    }
}

fn not_answered() -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Fatal, "the flush panicked"))
}

/// Of a call for which a panic counts as a failed flush: the error to note, and
/// the panic to go on with then.
fn or_panicked<T>(
    answer: std::result::Result<Result<T>, Box<dyn Any + Send>>,
) -> (Result<T>, Option<Box<dyn Any + Send>>) {
    match answer {
        Ok(answer) => (answer, None),
        Err(panic) => (Err(not_answered()), Some(panic)),
    }
}

// A provided method left out would answer for the wrapper, not for the backend,
// and a new way to write or flush would go unwatched.
#[deny(clippy::missing_trait_methods)]
#[async_trait]
impl<F> FileSystem for Watched<F>
where
    F: Deref + Send + Sync,
    F::Target: FileSystem,
{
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
        let fs = self.fs.confined(roots)?;
        let notes = Arc::clone(&self.notes);
        Some(Arc::new(Watched { fs, notes }))
    }

    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        self.fs.read_dir(p, opts)
    }

    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        self.fs.stat(p, follow).await
    }

    async fn stat_fresh(&self, p: &VPath) -> Result<Metadata> {
        self.fs.stat_fresh(p).await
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

    async fn open_regular_with_metadata(
        &self,
        p: &VPath,
    ) -> Result<Option<(Box<dyn AsyncReadSeek>, Metadata)>> {
        self.fs.open_regular_with_metadata(p).await
    }

    async fn hold_off_writers(&self, p: &VPath) -> Result<Writers> {
        self.fs.hold_off_writers(p).await
    }

    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        let on = self.drive_of(around(p)).await;
        let opened = self.fs.open_write(p, o).await;
        let inner = self.note(Call::Change, &on, opened).await?;
        Ok(match self.in_question(on).await {
            None => inner,
            Some(mount) => Box::new(WatchedWriter {
                inner,
                mount,
                notes: Arc::clone(&self.notes),
                failed: false,
                panicked: None,
            }),
        })
    }

    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
        let on = self.drive_of(around(p)).await;
        let made = self.fs.create_dir(p, mode).await;
        self.note(Call::Change, &on, made).await
    }

    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
        let on = self.drive_of(around(p)).await;
        let removed = self.fs.remove(p, kind).await;
        self.note(Call::Change, &on, removed).await
    }

    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
        let on = self.drive_of(around(to)).await;
        let renamed = self.fs.rename(from, to, flags).await;
        self.note(Call::Change, &on, renamed).await
    }

    async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
        let on = self.drive_of(around(dest)).await;
        let linked = self.fs.link(source, dest).await;
        self.note(Call::Change, &on, linked).await
    }

    async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
        let on = self.drive_of(around(link_path)).await;
        let linked = self.fs.symlink(target, link_path).await;
        self.note(Call::Change, &on, linked).await
    }

    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        let on = self.drive_of(around(p)).await;
        let set = self.fs.set_meta(p, m).await;
        self.note(Call::SetMeta, &on, set).await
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
        let on = self.drive_of(around(to)).await;
        // As a flush that panics: nobody knows what it had been told.
        let copied = self.fs.server_side_copy(from, to, on_progress);
        let copied = self.flushed(&[&on], to, None, copied).await;
        if matches!(&copied, Err(e) if e.path() == Some(from)) {
            // It could not be read.
            return copied;
        }
        let call = copied
            .as_ref()
            .map_or_else(|e| as_failed_by(e), |_| Call::Change);
        self.note(call, &on, copied).await
    }

    async fn sync(&self, p: &VPath) -> Result<()> {
        let on = self.drive_of(here(p)).await;
        let file = file_id(self, p).await;
        let flushed = self.flushed(&[&on], p, file, self.fs.sync(p)).await;
        self.note_file(p, file, &flushed).await;
        self.note(Call::Flush, &on, flushed).await
    }

    async fn sync_published(&self, p: &VPath) -> Result<()> {
        let on = self.drive_of(around(p)).await;
        let file = file_id(self, p).await;
        let flushed = self.fs.sync_published(p);
        let flushed = self.flushed(&[&on], p, file, flushed).await;
        self.note_file(p, file, &flushed).await;
        self.note(Call::Flush, &on, flushed).await
    }

    async fn confirm_flushed(&self, p: &VPath) -> Result<()> {
        let on = self.drive_of(around(p)).await;
        let within = self.drive_of(here(p)).await;
        let file = file_id(self, p).await;
        let confirmed = self.fs.confirm_flushed(p);
        let confirmed = self.flushed(&[&on, &within], p, file, confirmed).await;
        self.note_file(p, file, &confirmed).await;
        if confirmed.is_err() && within.mount != on.mount {
            // `p` may be the top folder of the drive, or a symlink to a folder.
            match self.fs.stat(p, true).await {
                Ok(meta) if meta.is_dir() => {
                    return self.note(Call::Flush, &within, confirmed).await;
                }
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    let confirmed = self.note(Call::Flush, &within, confirmed).await;
                    return self.note(Call::Flush, &on, confirmed).await;
                }
                _ => {}
            }
        }
        self.note(Call::Flush, &on, confirmed).await
    }

    async fn entry_is_only_a_name(&self, dir: &VPath) -> bool {
        self.fs.entry_is_only_a_name(dir).await
    }

    async fn journal_is_certain(&self, p: &VPath) -> bool {
        self.fs.journal_is_certain(p).await
    }

    async fn mount_inside(&self, folders: &[VPath]) -> Result<Option<(usize, String)>> {
        self.fs.mount_inside(folders).await
    }

    async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
        let on = self.drive_of(here(p)).await;
        let flushed = self.flushed(&[&on], p, None, self.fs.sync_fs(p)).await;
        self.note(Call::Flush, &on, flushed).await
    }

    async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn SyncHandle>>> {
        let Some(inner) = self.fs.sync_handle(p).await? else {
            return Ok(None);
        };
        Ok(Some(Box::new(WatchedHandle {
            inner,
            mount: self.in_question(self.drive_of(around(p)).await).await,
            // (It may have another name by then.)
            file: file_id(self, p).await,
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

    async fn file_identity(&self, p: &VPath) -> Result<Option<FileIdentity>> {
        self.fs.file_identity(p).await
    }

    async fn numbers_are_lent(&self, p: &VPath) -> bool {
        self.fs.numbers_are_lent(p).await
    }

    async fn is_in_memory(&self, p: &VPath) -> bool {
        self.fs.is_in_memory(p).await
    }

    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        self.fs.exchange_replace_supported(p).await
    }

    async fn may_miss_new_names(&self, p: &VPath) -> bool {
        self.fs.may_miss_new_names(p).await
    }
}

struct WatchedWriter {
    inner: Box<dyn AsyncWriteCommit>,
    mount: Mount,
    notes: Arc<Notes>,
    /// A write failed: noted by the call that ends the writer.
    failed: bool,
    /// One panicked, which goes on once that is noted: no call may end the writer
    /// then.
    panicked: Option<Mutex<Panicked>>,
}

/// The note, and the panic.
type Panicked = (BoxFuture<'static, ()>, Box<dyn Any + Send>);

impl WatchedWriter {
    /// What `write` answers. One that panics counts as failed.
    fn asked<T>(
        &mut self,
        cx: &mut Context<'_>,
        write: impl FnOnce(Pin<&mut dyn AsyncWriteCommit>, &mut Context<'_>) -> Poll<std::io::Result<T>>,
    ) -> Poll<std::io::Result<T>> {
        if self.panicked.is_none() {
            let inner = Pin::new(&mut *self.inner);
            match catch_unwind(AssertUnwindSafe(|| write(inner, cx))) {
                Ok(answer) => return self.saw(answer),
                Err(panic) => {
                    self.lost();
                    let (notes, mount) = (Arc::clone(&self.notes), self.mount.clone());
                    let noted = async move { notes.mount_failed(mount, Because::Broken).await };
                    self.panicked = Some(Mutex::new((Box::pin(noted), panic)));
                }
            }
        }
        if let Some(panicked) = &mut self.panicked {
            let (noted, _) = panicked.get_mut().unwrap();
            std::task::ready!(noted.as_mut().poll(cx));
        }
        let panicked = self.panicked.take().expect("it panicked");
        resume_unwind(panicked.into_inner().unwrap().1)
    }

    /// At once: it may only be dropped.
    fn lost(&mut self) {
        failed_now(self.mount.dev);
        remember_because(std::slice::from_ref(&self.mount), Because::Broken);
        self.failed = true;
    }

    fn saw<T>(&mut self, answer: Poll<std::io::Result<T>>) -> Poll<std::io::Result<T>> {
        if let Poll::Ready(Err(e)) = &answer {
            let kind = ErrorKind::from_io_error(e);
            if means_a_lost_write(Call::Change, kind, e.raw_os_error()) {
                self.lost();
            }
        }
        answer
    }
}

#[deny(clippy::missing_trait_methods)]
impl AsyncWrite for WatchedWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.asked(cx, |inner, cx| inner.poll_write(cx, buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.asked(cx, |inner, cx| inner.poll_flush(cx))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.asked(cx, |inner, cx| inner.poll_shutdown(cx))
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        self.asked(cx, |inner, cx| inner.poll_write_vectored(cx, bufs))
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

#[deny(clippy::missing_trait_methods)]
#[async_trait]
impl AsyncWriteCommit for WatchedWriter {
    async fn commit(self: Box<Self>) -> Result<CommitOutcome> {
        let committed = AssertUnwindSafe(self.inner.commit()).catch_unwind().await;
        let (committed, panic) = or_panicked(committed);
        let lost = committed.as_ref().err();
        let lost = lost.filter(|e| lost_a_write(Call::Flush, e));
        if self.failed || lost.is_some() {
            let why = match (self.failed, lost) {
                (false, Some(e)) => reason(e),
                _ => Because::Broken,
            };
            self.notes.mount_failed(self.mount, why).await;
        }
        if let Some(panic) = panic {
            resume_unwind(panic);
        }
        committed
    }

    async fn abort(self: Box<Self>) -> Result<()> {
        if self.failed {
            self.notes.mount_failed(self.mount, Because::Broken).await;
        }
        self.inner.abort().await
    }
}

struct WatchedHandle {
    inner: Box<dyn SyncHandle>,
    /// See [`Watched::in_question`].
    mount: Option<Mount>,
    file: Option<FileIdentity>,
    notes: Arc<Notes>,
    runtime: Handle,
}

#[deny(clippy::missing_trait_methods)]
impl SyncHandle for WatchedHandle {
    fn start_writeback(&self) {
        self.inner.start_writeback();
    }

    /// (Not called on a thread of the runtime: it blocks for the drive.)
    fn sync_data(&self) -> Result<()> {
        let flushed = catch_unwind(AssertUnwindSafe(|| self.inner.sync_data()));
        let (flushed, panic) = or_panicked(flushed);
        if let Err(e) = &flushed
            && lost_a_write(Call::Flush, e)
        {
            if let Some(file) = self.file {
                file_failed(file);
            }
            if let Some(mount) = self.mount.clone() {
                let noted = self.notes.mount_failed(mount, reason(e));
                self.runtime.block_on(noted);
            }
        }
        if let Some(panic) = panic {
            resume_unwind(panic);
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

    /// The methods declared after `header` in `source`.
    fn methods_after(source: &str, header: &str) -> std::collections::BTreeSet<String> {
        let body = &source[source.find(header).expect("the header")..];
        let body = &body[..body.find("\n}\n").expect("the end of the block")];
        let methods = body.lines().filter_map(|line| {
            let line = line.strip_prefix("    ")?;
            let line = line.strip_prefix("async ").unwrap_or(line);
            let name = line.strip_prefix("fn ")?.split(['(', '<']).next()?;
            Some(name.to_string())
        });
        methods.collect()
    }

    /// A method left to its provided body answers for no backend in particular.
    #[test]
    fn it_forwards_every_file_system_method() {
        let of_trait = include_str!("../../../duet-vfs/src/fs.rs");
        let wanted = methods_after(of_trait, "pub trait FileSystem");
        assert!(wanted.len() > 20, "{wanted:?}");
        let header = "impl<F> FileSystem for Watched<F>";
        assert_eq!(methods_after(include_str!("watched.rs"), header), wanted);
    }

    #[test]
    fn refusals_and_what_is_not_there_are_no_lost_writes() {
        for (call, errno, lost) in [
            (Call::Flush, libc::EIO, true),
            (Call::SetMeta, libc::EIO, false),
            (Call::SetMeta, libc::EROFS, true),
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

    /// What the backend refuses by itself, without having asked the drive.
    #[tokio::test]
    async fn a_refusal_is_no_lost_write() {
        use duet_vfs::LocalFs;
        let dir = tempfile::TempDir::new().unwrap();
        let path = |p: &std::path::Path| {
            VPath::local(duet_types::UnixPathBuf::new(p.to_str().unwrap()).unwrap())
        };
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join("swapped")).unwrap();
        let roots = [ConfineRoot {
            numbers_lent: false,
            path: path(&root),
            identity: None,
        }];
        let fs = LocalFs.confined(&roots).unwrap();
        // The folder of a job on a FAT drive that was mounted again since.
        let [lent] = roots.clone().map(|root| ConfineRoot {
            numbers_lent: true,
            identity: Some(EntryIdentity {
                dev: Some(1),
                ino: Some(1),
                ..Default::default()
            }),
            ..root
        });
        let lent = LocalFs.confined(&[lent]).unwrap();
        let foreign = VPath::new(
            duet_types::MountId::Root {
                scheme: duet_types::Scheme::new("mem").unwrap(),
                authority: None,
            },
            duet_types::UnixPathBuf::new("/f").unwrap(),
        );
        let own = path(&root.join("f"));
        for (fs, p) in [
            (&fs, path(&root.join("swapped/f"))),
            (&fs, foreign),
            (&lent, own),
        ] {
            for e in [
                fs.sync(&p).await.unwrap_err(),
                fs.sync_published(&p).await.unwrap_err(),
                fs.confirm_flushed(&p).await.unwrap_err(),
                fs.sync_fs(&p).await.unwrap_err(),
            ] {
                // (The folder itself is flushed where the link leads: no "f".)
                let refused = e.message().contains("nothing was done");
                assert!(refused || e.kind() == ErrorKind::NotFound, "{e}");
                assert_eq!(is_refusal(&e), refused && p.mount().is_local(), "{e}");
                assert!(!lost_a_write(Call::Flush, &e), "{e}");
            }
        }
    }

    /// What is not there is asked for where it would be, and so is what does
    /// not answer; only what the backend refuses can be on any drive.
    #[tokio::test]
    async fn a_drive_that_does_not_answer_is_not_taken_for_its_folders() {
        use duet_vfs::LocalFs;
        let path = |p: &str| VPath::local(duet_types::UnixPathBuf::new(p).unwrap());
        let tell: Tell = Box::new(|_| Box::pin(async { true }));
        let fs = Watched::new(Arc::new(LocalFs) as Arc<dyn FileSystem>, tell, Vec::new());
        let proc = Mount::of(&fs, &path("/proc")).await.unwrap();
        let on = fs.drive_of(here(&path("/proc/there is none"))).await;
        assert_eq!((&on.at, &on.mount), (&path("/proc"), &proc));
        // (No folder: another answer than "there is none".)
        let on = fs.drive_of([path("/proc/version/x"), path("/dev")].into_iter());
        assert_eq!(on.await.mount, proc);
        // What is removed may never have been made, nor the folder it was in.
        for at in ["/proc/none/in", "/proc/none/in/it"] {
            let on = fs.drive_of(around(&path(at))).await;
            assert_eq!((&on.at, &on.mount), (&path("/proc"), &proc), "{at}");
        }
        let roots = [ConfineRoot {
            numbers_lent: false,
            path: path("/proc"),
            identity: None,
        }];
        let confined = fs.confined(&roots).expect("LocalFs has such a view");
        let linked = path("/proc/self/status");
        confined.sync(&linked).await.unwrap_err();
        let known = super::super::known_to_have_failed();
        assert!(!known.contains(&Mount::unknown()), "{known:?}");
    }

    /// A failure is in the journal only once it is written there; and what was
    /// confined goes on noting for the same job.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failure_is_told_until_it_was_written_also_by_a_confined_view() {
        use duet_vfs::LocalFs;
        use std::sync::atomic::{AtomicU32, Ordering};
        let path = |p: &str| VPath::local(duet_types::UnixPathBuf::new(p).unwrap());
        let asked = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&asked);
        // The journal cannot be written the first time.
        let tell: Tell = Box::new(move |_| {
            let written = count.fetch_add(1, Ordering::SeqCst) > 0;
            Box::pin(async move { written })
        });
        let fs = Watched::new(Arc::new(LocalFs) as Arc<dyn FileSystem>, tell, Vec::new());
        let proc = ConfineRoot {
            numbers_lent: false,
            path: path("/proc"),
            identity: None,
        };
        let confined = fs.confined(&[proc]).expect("LocalFs has such a view");
        // It cannot be flushed, which is no answer from a drive that works.
        let file = path("/proc/version");
        confined.sync(&file).await.unwrap_err();
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        fs.sync(&file).await.unwrap_err();
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        confined.sync(&file).await.unwrap_err();
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// "Full" from a write took nothing; from the close it is about what was taken.
    #[tokio::test]
    async fn a_copy_the_drive_did_not_keep_is_a_lost_write() {
        use duet_vfs::failpoint::LATE_ERRORS;
        let dir = tempfile::tempdir().unwrap();
        let below = dir.path().join(LATE_ERRORS);
        std::fs::create_dir(&below).unwrap();
        std::fs::write(dir.path().join("f"), b"content").unwrap();
        let path = |p: &std::path::Path| {
            VPath::local(duet_types::UnixPathBuf::new(p.to_str().unwrap()).unwrap())
        };
        let from = path(&dir.path().join("f"));
        for errno in ["EIO", "ENOSPC", "EDQUOT", "EINTR"] {
            let to = path(&below.join(format!("lost-{errno}")));
            let copied = duet_vfs::LocalFs.server_side_copy(&from, &to, &|_| false);
            let e = copied.await.unwrap_err();
            assert!(lost_a_write(as_failed_by(&e), &e), "{e}");
        }
        let full = VfsError::from_io(std::io::Error::from_raw_os_error(libc::ENOSPC));
        assert!(!lost_a_write(as_failed_by(&full), &full));

        // The same through what watches the drive. (`EINTR` alone says nothing of a
        // call that only makes something.)
        let tell: Tell = Box::new(|_| Box::pin(async { true }));
        let fs = Watched::new(
            Arc::new(duet_vfs::LocalFs) as Arc<dyn FileSystem>,
            tell,
            Vec::new(),
        );
        let dev = Mount::of(&fs, &from).await.unwrap().dev;
        let before = super::super::now();
        let to = path(&below.join("lost-EINTR"));
        let copied = fs.server_side_copy(&from, &to, &|_| false).await;
        copied.unwrap_err();
        assert!(super::super::failed_since(dev, before));
    }

    /// The writer may only be dropped after it, and another copy asks at once.
    #[tokio::test]
    async fn a_write_that_failed_counts_before_the_writer_ends() {
        let dir = tempfile::tempdir().unwrap();
        let at = duet_types::UnixPathBuf::new(dir.path().join("f").to_str().unwrap()).unwrap();
        let inner = duet_vfs::LocalFs
            .open_write(&VPath::local(at), WriteOpts::create_new())
            .await
            .unwrap();
        // A drive no other test has.
        let dev = Some(0x5e5e_0000_0001);
        let before = super::super::now();
        let mut writer = WatchedWriter {
            inner,
            mount: Mount {
                dev,
                ids: vec![1],
                boot: String::from("another boot"),
            },
            notes: Arc::new(Notes {
                tell: Box::new(|_| Box::pin(async { true })),
                told: Mutex::default(),
            }),
            failed: false,
            panicked: None,
        };
        let _ = writer.saw(Poll::Ready(Err::<(), _>(
            std::io::Error::from_raw_os_error(libc::EIO),
        )));
        assert!(super::super::failed_since(dev, before));
        assert!(!super::super::failed_since(dev, super::super::now()));
        assert!(!super::super::failed_since(Some(0x5e5e_0000_0002), before));
    }
}
