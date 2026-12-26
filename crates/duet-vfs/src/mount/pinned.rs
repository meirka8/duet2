// SPDX-License-Identifier: MIT
//! A router that reads archives as they were when a job was planned.
//!
//! The router serves the current mount of a path: an archive that is
//! replaced is opened anew, and a job copying its members would take some
//! from the old version and some from the new one. A pinned router
//! ([`Vfs::pinned`]) holds a lease on each archive the job reads from and
//! goes to those mounts only.
//!
//! What it reads is of the pinned version or an error. The container is
//! compared when a member is opened (each format does that) and once more
//! at the member's end, before the reader says so: a file rewritten in
//! place under an open decoder would pass unseen otherwise.
//!
//! **Who copies a member has to read until the reader says "end"** (a read
//! that returns no bytes), also when it has as many as the member is long,
//! and only then publish the copy: what came before that can be of two
//! versions.
//!
//! A container that changed cannot be read again by trying again, so that
//! is `Fatal` here, with [`ArchiveChanged`] as the reason, and so is
//! whatever else fails to be read once it has.
//!
//! Members are opened, read, looked after and closed on the blocking pool
//! ([`super::errand`]), whatever the format does by itself: a job that is
//! cancelled gives up on them at once, also when the archive's drive does
//! not answer. A thread that is left behind holds no lease, so that the
//! archive can be closed meanwhile.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::ops::Range;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use duet_types::{ErrorKind, MountId, Result, VPath, VfsError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, ReadBuf, SeekFrom};
use tokio::runtime::Handle;

use super::busy::BusyGuard;
use super::errand::{Errand, drop_elsewhere, set_out};
use super::leased::LeasedReader;
use super::provider::MountOptions;
use super::router::Vfs;
use super::table::{Look, MountLease, is_gone};
use crate::{AsyncReadSeek, FileSystem};

/// Why a pinned router ([`Vfs::pinned`]) cannot read an archive any more:
/// its file is not the one that was opened, or is gone. The `source` of a
/// `Fatal` error; the job can only be planned anew.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveChanged {
    /// The file on disk; for an archive inside others the outermost.
    pub container: VPath,
}

impl fmt::Display for ArchiveChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} is not the archive that was opened", self.container)
    }
}

impl Error for ArchiveChanged {}

impl ArchiveChanged {
    /// Whether `e` is because of a changed archive, also if a reader
    /// reported it.
    pub fn of(e: &VfsError) -> Option<&ArchiveChanged> {
        let mut at: &(dyn Error + 'static) = e.source()?;
        loop {
            if let Some(found) = at.downcast_ref() {
                return Some(found);
            }
            // An `io::Error` names what the error in it comes from as its
            // source, not that error itself.
            let inner = at.downcast_ref::<io::Error>().and_then(|e| e.get_ref());
            at = match inner {
                Some(inner) => inner,
                None => at.source()?,
            };
        }
    }

    fn error(container: VPath) -> Box<VfsError> {
        let why = ArchiveChanged {
            container: container.clone(),
        };
        Box::new(
            VfsError::new(
                ErrorKind::Fatal,
                "the archive was changed, moved or deleted while files were being read from it",
            )
            .with_path(container)
            .with_source(why),
        )
    }
}

/// The mounts of a pinned router: those asked for and the ones around them.
pub(super) struct Pins {
    leases: Vec<MountLease>,
    /// The archives on disk that are read in place, held open: FAT and
    /// exFAT give a file nobody has open a new number when memory runs
    /// short, and it would no longer be known.
    held: Mutex<Vec<Held>>,
    /// Of the pinning. The last one to hold this can be a thread without a runtime.
    handle: Option<Handle>,
}

/// A file and the mark that its archive is not closed yet, in this order.
type Held = (Box<dyn AsyncReadSeek>, BusyGuard);

impl Drop for Pins {
    /// The end of a job. Its drive may have gone away, and then closing a
    /// file can take for ever. (Whoever waits to unmount one that is there
    /// sees the marks.) The archives themselves are let go of here and now.
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let held = self.held.get_mut().unwrap_or_else(PoisonError::into_inner);
        for file in held.drain(..) {
            drop_elsewhere(&handle, file);
        }
        for lease in self.leases.drain(..) {
            let busy = lease.busy();
            drop_elsewhere(&handle, (lease.close(), busy));
        }
    }
}

impl fmt::Debug for Pins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Pins").field(&self.leases).finish()
    }
}

impl Pins {
    pub(super) fn get(&self, id: &MountId) -> Option<&MountLease> {
        // A job reads from a handful.
        self.leases.iter().find(|l| l.id() == id)
    }

    pub(super) fn lease(&self, p: &VPath) -> Result<MountLease> {
        self.get(p.mount()).cloned().ok_or_else(|| {
            Box::new(
                VfsError::new(
                    ErrorKind::Fatal,
                    "this archive is not one of those the operation reads from",
                )
                .with_path(p.clone()),
            )
        })
    }
}

impl Vfs {
    /// This router, but with every archive read through the mounts of
    /// `leases`, at any depth around them too, and no other archive
    /// reachable. For a job on what a panel shows: it reads that version,
    /// from the panel's own lease, or fails if the file is another by now.
    /// ([`Self::pin`] is for the version there is.) Never opens an archive;
    /// root mounts are served as ever.
    ///
    /// The view and its clones hold the leases, and archives that are read
    /// in place on a local drive open: such a drive cannot be unmounted
    /// until the job is over.
    ///
    /// # Errors
    /// Those of looking at the files, and
    /// `Fatal`: with [`ArchiveChanged`] if two of them are on different
    /// versions of one archive; without if one did not hold still while it
    /// was opened, so that it may show parts of two versions.
    pub async fn pinned(&self, leases: impl IntoIterator<Item = MountLease>) -> Result<Vfs> {
        let leases = self.with_those_around(leases)?;
        let mut held = Vec::new();
        // One archive on disk may have many in it.
        for lease in leases.iter().filter(|l| l.id().depth() == 1) {
            let file = lease.hold_open().await;
            let file = file.map_err(|e| gone_is_changed(lease, e))?;
            held.extend(file.map(|file| (file, lease.busy())));
        }
        let held = Mutex::new(held);
        let handle = Handle::try_current().ok();
        Ok(self.with_pins(Arc::new(Pins {
            leases,
            held,
            handle,
        })))
    }

    /// `leases` and those around them, each once, if a job may read there.
    fn with_those_around(
        &self,
        leases: impl IntoIterator<Item = MountLease>,
    ) -> Result<Vec<MountLease>> {
        let mut pins: Vec<MountLease> = Vec::new();
        for lease in leases {
            if !lease.is_of(self.table()) {
                return Err(Box::new(VfsError::new(
                    ErrorKind::Fatal,
                    "a lease of another mount table cannot be pinned",
                )));
            }
            if lease.unsettled().is_some() {
                return Err(unsteady(&lease));
            }
            let around = lease.around();
            for l in std::iter::once(lease).chain(around) {
                if !l.id().is_nested() {
                    continue;
                }
                match pins.iter().find(|p| p.id() == l.id()) {
                    Some(p) if p.is_same_mount(&l) => {}
                    Some(_) => {
                        return Err(changed(&l));
                    }
                    None => pins.push(l),
                }
            }
        }
        Ok(pins)
    }

    /// Opens `mounts`, as [`super::MountTable::mount_with`] does, and
    /// returns [`Self::pinned`] of them: the archives as they are now. One
    /// that is open already (in a panel, say) is opened anew if its file
    /// changed since, or did not hold still when that was done. A job that
    /// wants the version a panel shows uses [`Self::pinned`] with its lease.
    ///
    /// # Errors
    /// As for the two.
    pub async fn pin(
        &self,
        mounts: impl IntoIterator<Item = &MountId>,
        holder: &'static str,
        options: MountOptions,
    ) -> Result<Vfs> {
        let mut leases = Vec::new();
        for id in mounts {
            let mut lease = self.table().mount_with(id, holder, options.clone()).await?;
            if !self.table().refresh_for_job(&lease).await? {
                lease = self
                    .table()
                    .mount_with(lease.id(), holder, options.clone())
                    .await?;
            }
            leases.push(lease);
        }
        self.pinned(leases).await
    }

    /// The leases of a [`Self::pinned`] router, the archives around those
    /// asked for included; none for any other. For
    /// [`MountLease::container`] and [`MountLease::hidden_members`].
    pub fn pins(&self) -> &[MountLease] {
        self.pin_set().map_or(&[], |p| &p.leases)
    }

    /// The blocking pool, if what goes through `lease` is read for a job.
    pub(super) fn for_a_job(&self, lease: &MountLease) -> Option<Handle> {
        (self.pin_set().is_some() && lease.id().is_nested())
            .then(|| Handle::try_current().ok())
            .flatten()
    }

    /// Runs `open`, which opens a member of `lease`'s mount: for a job on a
    /// thread it can leave behind, and with what an error comes from if the
    /// archive changed.
    pub(super) async fn opening<T: Send + 'static>(
        &self,
        lease: &MountLease,
        open: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        if self.pin_set().is_none() {
            return open.await;
        }
        let look = lease.look();
        let open = async move {
            match open.await {
                Err(e) if ArchiveChanged::of(&e).is_none() => {
                    match unchanged(look.as_ref()).await {
                        Err(changed) if ArchiveChanged::of(&changed).is_some() => Err(changed),
                        _ => Err(e),
                    }
                }
                opened => opened,
            }
        };
        let Some(handle) = self.for_a_job(lease) else {
            return open.await;
        };
        let pair = set_out().map_err(VfsError::from_io)?;
        let busy = lease.busy();
        let opening = Errand::start(&handle, pair, async move { (open.await, busy) });
        opening.await.map_err(VfsError::from_io)?.0
    }

    /// Opens a member for a job, on `handle`'s blocking pool, and reads its
    /// first bytes while there: for a small one that is all, and a way there
    /// and back takes longer than reading it. (Not an encrypted one: it may
    /// be opened to try a password only.)
    pub(super) async fn open_for_a_job(
        &self,
        handle: Handle,
        lease: MountLease,
        fs: Arc<dyn FileSystem>,
        p: VPath,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        let look = lease.look().map(Arc::new);
        let (its_look, busy) = (look.clone(), lease.busy());
        let opening = self.opening(&lease, async move {
            let to_be_tried = fs.content_traits(&p).encrypted;
            let inner = (fs.open_read(&p).await?, busy);
            if to_be_tried {
                return Ok(Back::with(inner));
            }
            // One byte more than there are, to see the end.
            let size = fs.stat(&p, true).await?.size.saturating_add(1);
            let first = usize::try_from(size).map_or(FIRST, |size| size.min(FIRST));
            let mut back = fetch(inner, vec![0; first], its_look).await;
            if matches!(back.found, Found::Bytes(_, Then::End)) {
                // Closed here, which saves another way.
                back.inner = None;
            }
            Ok(back)
        });
        let back = opening.await?;
        Ok(leased(PinnedReader::new(handle, look, back), lease))
    }

    pub(super) fn reader(
        &self,
        inner: Box<dyn AsyncReadSeek>,
        lease: MountLease,
    ) -> Box<dyn AsyncReadSeek> {
        let Some(handle) = self.for_a_job(&lease) else {
            return leased(inner, lease);
        };
        let (look, back) = (lease.look(), Back::with((inner, lease.busy())));
        leased(PinnedReader::new(handle, look.map(Arc::new), back), lease)
    }
}

/// The lease stays outside of what an errand may take with it.
fn leased(inner: impl AsyncReadSeek + 'static, lease: MountLease) -> Box<dyn AsyncReadSeek> {
    Box::new(LeasedReader {
        inner: Box::new(inner),
        _lease: lease,
    })
}

fn unsteady(lease: &MountLease) -> Box<VfsError> {
    let e = VfsError::new(
        ErrorKind::Fatal,
        "the archive kept changing while it was opened, so its files could come from different \
         versions of it. Try again when nothing writes to it any more; if it is on a remote \
         drive and this does not help, copy the archive to this computer first",
    );
    Box::new(match lease.container() {
        Some(stamp) => e.with_path(stamp.path),
        None => e,
    })
}

/// Fails with [`ArchiveChanged`] if the container that reads go to is not
/// the one that was opened, or is gone.
async fn unchanged(look: Option<&Look>) -> Result<()> {
    let Some(look) = look else {
        return Ok(());
    };
    match look.is_the_same().await {
        Ok(true) => Ok(()),
        Err(e) if !is_gone(&e) => Err(e),
        _ => Err(ArchiveChanged::error(look.path.clone())),
    }
}

fn changed(lease: &MountLease) -> Box<VfsError> {
    let stamp = lease.container().expect("a nested mount has one");
    ArchiveChanged::error(stamp.path)
}

/// `e`, met while looking at the outermost file that `lease` reads.
fn gone_is_changed(lease: &MountLease, e: Box<VfsError>) -> Box<VfsError> {
    if is_gone(&e) { changed(lease) } else { e }
}

/// Bytes read on one errand at most, and how many on the first: most files
/// are small, and one of them should cost no megabyte of memory.
const MOST: usize = 1024 * 1024;
const FIRST: usize = 128 * 1024;

/// An errand comes back after this long with what it has, so that a slow
/// drive can be seen to get on.
const LONG_ENOUGH: Duration = Duration::from_millis(100);

/// A member's reader that says it is at the end, or failed, only after it
/// has looked whether the archive is still the same. Until it has said "end"
/// nothing vouches for the bytes, so a copy is read until then, not until it
/// is long enough.
///
/// All that is done on errands, which have `inner` with them. One that was
/// given up is waited for by the next call, and if there is none, it is left
/// behind.
struct PinnedReader {
    handle: Handle,
    look: Option<Arc<Look>>,
    /// `None` while on an errand, for good if that broke down, and if
    /// `buf` has the whole member.
    inner: Option<Held>,
    errand: Option<Errand<Back>>,
    buf: Vec<u8>,
    /// The member's size, if all of it is in `buf`.
    whole: Option<usize>,
    /// What of `buf` the caller has not got yet.
    unread: Range<usize>,
    /// What comes behind that.
    then: Then,
    /// Where the caller is.
    pos: u64,
    /// Where the caller wants to be.
    seek: Option<SeekFrom>,
}

enum Then {
    More,
    End,
    Failed(io::Error),
}

/// What an errand comes back with.
struct Back {
    /// `None` if `buf` has the whole member.
    inner: Option<Held>,
    buf: Vec<u8>,
    found: Found,
}

impl Back {
    /// As if from an errand that read nothing.
    fn with(inner: Held) -> Back {
        Back {
            inner: Some(inner),
            buf: Vec::new(),
            found: Found::Bytes(0, Then::More),
        }
    }
}

enum Found {
    /// So many bytes, and what comes behind them.
    Bytes(usize, Then),
    /// The position after a seek.
    At(io::Result<u64>),
}

/// Reads on until `buf` is full or it takes long, and looks at the archive
/// if that is the end.
async fn fetch(mut inner: Held, mut buf: Vec<u8>, look: Option<Arc<Look>>) -> Back {
    let began = Instant::now();
    let mut n = 0;
    let then = loop {
        let failed = match inner.0.read(&mut buf[n..]).await {
            Ok(0) => None,
            Ok(more) => {
                n += more;
                if n == buf.len() || began.elapsed() > LONG_ENOUGH {
                    break Then::More;
                }
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => break Then::Failed(e),
            Err(e) => Some(e),
        };
        break match (unchanged(look.as_deref()).await, failed) {
            (Err(e), _) if ArchiveChanged::of(&e).is_some() => Then::Failed(io::Error::other(*e)),
            (_, Some(e)) => Then::Failed(e),
            (Ok(()), None) => Then::End,
            (Err(e), None) => Then::Failed(as_io(*e)),
        };
    };
    Back {
        inner: Some(inner),
        buf,
        found: Found::Bytes(n, then),
    }
}

impl PinnedReader {
    fn new(handle: Handle, look: Option<Arc<Look>>, back: Back) -> PinnedReader {
        let mut new = PinnedReader {
            handle,
            look,
            inner: None,
            errand: None,
            buf: Vec::new(),
            whole: None,
            unread: 0..0,
            then: Then::More,
            pos: 0,
            seek: None,
        };
        new.take_back(back);
        new
    }

    /// Takes what an errand came back with. `Some`: it was to seek and
    /// could not.
    fn take_back(&mut self, back: Back) -> Option<io::Error> {
        self.inner = back.inner;
        self.buf = back.buf;
        match back.found {
            Found::Bytes(n, then) => {
                self.whole = self.inner.is_none().then_some(n);
                (self.unread, self.then) = (0..n, then);
            }
            Found::At(Ok(pos)) => self.pos = pos,
            Found::At(Err(e)) => return Some(e),
        }
        None
    }

    fn set_out<F>(&mut self, errand: impl FnOnce(Held, Vec<u8>) -> F) -> io::Result<()>
    where
        F: Future<Output = Back> + Send + 'static,
    {
        let pair = set_out()?;
        let Some(inner) = self.inner.take() else {
            return Err(io::Error::other("reading this file broke down before"));
        };
        let errand = errand(inner, std::mem::take(&mut self.buf));
        self.errand = Some(Errand::start(&self.handle, pair, errand));
        Ok(())
    }

    /// Waits for the errand under way, if there is one, and goes where the
    /// caller wants to be. Fails if it cannot.
    fn poll_there(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if let Some(errand) = &mut self.errand {
                let back = ready!(Pin::new(errand).poll(cx));
                self.errand = None;
                // (Never mind where one could not go if the caller wants to be
                // somewhere else by now.)
                if let Some(e) = self.take_back(back?)
                    && self.seek.is_none()
                {
                    // `inner` may be ahead of the caller, who stays.
                    self.seek = Some(SeekFrom::Start(self.pos));
                    return Poll::Ready(Err(e));
                }
            }
            let Some(to) = self.seek else {
                return Poll::Ready(Ok(()));
            };
            if let Some(size) = self.whole {
                self.seek = None;
                self.pos = seek_target(to, self.pos, size as u64)?;
                let from = usize::try_from(self.pos).map_or(size, |pos| pos.min(size));
                self.unread = from..size;
                continue;
            }
            self.set_out(|mut inner, buf| async move {
                let at = inner.0.seek(to).await;
                Back {
                    inner: Some(inner),
                    buf,
                    found: Found::At(at),
                }
            })?;
            self.seek = None;
            (self.unread, self.then) = (0..0, Then::More);
        }
    }
}

/// Where `to` leads in `size` bytes for who is at `pos`. Past the end is
/// allowed, as for files.
fn seek_target(to: SeekFrom, pos: u64, size: u64) -> io::Result<u64> {
    match to {
        SeekFrom::Start(n) => Some(n),
        SeekFrom::End(d) => size.checked_add_signed(d),
        SeekFrom::Current(d) => pos.checked_add_signed(d),
    }
    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of range"))
}

impl AsyncRead for PinnedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            ready!(this.poll_there(cx))?;
            if !this.unread.is_empty() {
                let n = this.unread.len().min(out.remaining());
                out.put_slice(&this.buf[this.unread.start..][..n]);
                this.unread.start += n;
                this.pos += n as u64;
                return Poll::Ready(Ok(()));
            }
            match std::mem::replace(&mut this.then, Then::More) {
                Then::More => {}
                Then::End => {
                    this.then = Then::End;
                    return Poll::Ready(Ok(()));
                }
                Then::Failed(e) => return Poll::Ready(Err(e)),
            }
            let size = if this.buf.is_empty() { FIRST } else { MOST };
            let look = this.look.clone();
            this.set_out(|inner, mut buf| {
                buf.resize(size, 0);
                fetch(inner, buf, look)
            })?;
        }
    }
}

impl AsyncSeek for PinnedReader {
    fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        self.seek = Some(match position {
            // `inner` may be further on than the caller.
            SeekFrom::Current(_) => SeekFrom::Start(seek_target(position, self.pos, 0)?),
            from_an_end => from_an_end,
        });
        Ok(())
    }

    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        ready!(self.poll_there(cx))?;
        Poll::Ready(Ok(self.pos))
    }
}

impl Drop for PinnedReader {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            drop_elsewhere(&self.handle, inner);
        }
    }
}

/// `e` for a reader, which `VfsError::from_io` gives the same kind again
/// where it matters: to try again, or to ask for permission.
fn as_io(e: VfsError) -> io::Error {
    let kind = match e.kind() {
        ErrorKind::Retryable => io::ErrorKind::TimedOut,
        ErrorKind::Permission => io::ErrorKind::PermissionDenied,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, e)
}
