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

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};

use duet_types::{ErrorKind, MountId, Result, VPath, VfsError};
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};

use super::leased::LeasedReader;
use super::provider::MountOptions;
use super::router::Vfs;
use super::table::{MountLease, is_gone};
use crate::AsyncReadSeek;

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
    _held: Mutex<Vec<Box<dyn AsyncReadSeek>>>,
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
            held.extend(
                lease
                    .hold_open()
                    .await
                    .map_err(|e| gone_is_changed(lease, e))?,
            );
        }
        let _held = Mutex::new(held);
        Ok(self.with_pins(Arc::new(Pins { leases, _held })))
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
            let mut current = self.table().refresh(&lease).await?;
            if let Some((id, serial)) = lease.unsettled() {
                self.table().retire_inner(&id, Some(serial));
                current = false;
            }
            if !current {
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

    /// `e`, met while reading through `lease`, or what it comes from if
    /// the archive changed.
    pub(super) async fn explained(&self, lease: &MountLease, e: Box<VfsError>) -> Box<VfsError> {
        if self.pin_set().is_none() || ArchiveChanged::of(&e).is_some() {
            return e;
        }
        match unchanged(lease).await {
            Err(changed) if ArchiveChanged::of(&changed).is_some() => changed,
            _ => e,
        }
    }

    pub(super) fn reader(
        &self,
        inner: Box<dyn AsyncReadSeek>,
        lease: MountLease,
    ) -> Box<dyn AsyncReadSeek> {
        let pinned = self.pin_set().is_some() && lease.id().is_nested();
        let inner = LeasedReader {
            inner,
            _lease: lease,
        };
        if !pinned {
            return Box::new(inner);
        }
        Box::new(PinnedReader {
            inner,
            check: None,
            failed: None,
            vouched: false,
        })
    }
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

/// Fails with [`ArchiveChanged`] if the container that reads through
/// `lease` go to is not the one that was opened, or is gone.
async fn unchanged(lease: &MountLease) -> Result<()> {
    match lease.still_reads_what_was_opened().await {
        Ok(true) => Ok(()),
        Ok(false) => Err(changed(lease)),
        Err(e) => Err(gone_is_changed(lease, e)),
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

type Check = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// A member's reader that says it is at the end, or failed, only after it
/// has looked whether the archive is still the same. Until it has said "end"
/// nothing vouches for the bytes, so a copy is read until then, not until it
/// is long enough.
struct PinnedReader {
    inner: LeasedReader,
    /// The look in progress.
    check: Option<Check>,
    /// What the read failed with that the look is for; `None`: the end.
    failed: Option<io::Error>,
    /// Nothing was read since the last look.
    vouched: bool,
}

impl PinnedReader {
    fn look(&mut self, failed: Option<io::Error>) {
        let lease = self.inner._lease.clone();
        self.failed = failed;
        self.check = Some(Box::pin(async move { unchanged(&lease).await }));
    }
}

impl AsyncRead for PinnedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if this.check.is_none() {
            let before = buf.filled().len();
            match ready!(Pin::new(&mut this.inner).poll_read(cx, buf)) {
                Ok(()) if buf.filled().len() > before => {
                    this.vouched = false;
                    return Poll::Ready(Ok(()));
                }
                Ok(()) if this.vouched => return Poll::Ready(Ok(())),
                Ok(()) => this.look(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Poll::Ready(Err(e)),
                Err(e) => this.look(Some(e)),
            }
        }
        let check = this.check.as_mut().expect("just made");
        let found = ready!(check.as_mut().poll(cx));
        this.check = None;
        let failed = this.failed.take();
        Poll::Ready(match (found, failed) {
            (Err(e), _) if ArchiveChanged::of(&e).is_some() => Err(io::Error::other(*e)),
            (_, Some(e)) => Err(e),
            (Ok(()), None) => {
                this.vouched = true;
                Ok(())
            }
            (Err(e), None) => Err(as_io(*e)),
        })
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

impl AsyncSeek for PinnedReader {
    fn start_seek(mut self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        // The read that wanted to know was given up.
        self.check = None;
        self.failed = None;
        Pin::new(&mut self.inner).start_seek(position)
    }

    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Pin::new(&mut self.inner).poll_complete(cx)
    }
}
