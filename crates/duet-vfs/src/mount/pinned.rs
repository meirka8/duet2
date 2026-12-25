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
//! place under an open decoder would pass unseen otherwise. Who reads a
//! member only in part has no such promise for it.
//!
//! A container that changed cannot be read again by trying again, so that
//! is `Fatal` here, with [`ArchiveChanged`] as the reason, and so is
//! whatever else fails to be read once it has.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use duet_types::{ErrorKind, MountId, Result, VPath, VfsError};
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};

use super::leased::LeasedReader;
use super::provider::MountOptions;
use super::router::Vfs;
use super::table::MountLease;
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
#[derive(Debug)]
pub(super) struct Pins(Vec<MountLease>);

impl Pins {
    pub(super) fn get(&self, id: &MountId) -> Option<&MountLease> {
        // A job reads from a handful.
        self.0.iter().find(|l| l.id() == id)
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
    /// `leases` (a tab's own, say, for the version it shows), at any depth
    /// around them too, and no other archive reachable. Never opens one;
    /// root mounts are served as ever. The view and its clones hold the
    /// leases.
    ///
    /// # Errors
    /// `Fatal` with [`ArchiveChanged`] if two of them are on different
    /// versions of one archive.
    pub fn pinned(&self, leases: impl IntoIterator<Item = MountLease>) -> Result<Vfs> {
        let mut pins: Vec<MountLease> = Vec::new();
        for lease in leases {
            if !lease.is_of(self.table()) {
                return Err(Box::new(VfsError::new(
                    ErrorKind::Fatal,
                    "a lease of another mount table cannot be pinned",
                )));
            }
            let around = lease.around();
            for l in std::iter::once(lease).chain(around) {
                if !l.id().is_nested() {
                    continue;
                }
                match pins.iter().find(|p| p.id() == l.id()) {
                    Some(p) if p.is_same_mount(&l) => {}
                    Some(_) => {
                        let stamp = l.container().expect("a nested mount has one");
                        return Err(ArchiveChanged::error(stamp.path));
                    }
                    None => pins.push(l),
                }
            }
        }
        Ok(self.with_pins(Arc::new(Pins(pins))))
    }

    /// Opens `mounts`, as [`super::MountTable::mount_with`] does, and
    /// returns [`Self::pinned`] of them.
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
            leases.push(self.table().mount_with(id, holder, options.clone()).await?);
        }
        self.pinned(leases)
    }

    /// The leases of a [`Self::pinned`] router, the archives around those
    /// asked for included; none for any other. For
    /// [`MountLease::container`] and [`MountLease::hidden_members`].
    pub fn pins(&self) -> &[MountLease] {
        self.pin_set().map_or(&[], |p| &p.0)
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

/// Fails with [`ArchiveChanged`] if the container that reads through
/// `lease` go to is not the one that was opened, or is gone.
async fn unchanged(lease: &MountLease) -> Result<()> {
    let Some(stamp) = lease.container() else {
        return Ok(());
    };
    match lease.still_reads_what_was_opened().await {
        Ok(true) => Ok(()),
        Ok(false) => Err(ArchiveChanged::error(stamp.path)),
        // A file where a folder on the way to it was is a `Conflict`.
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::Conflict) => {
            Err(ArchiveChanged::error(stamp.path))
        }
        Err(e) => Err(e),
    }
}

type Check = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// A member's reader that says it is at the end, or failed, only after it
/// has looked whether the archive is still the same.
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
