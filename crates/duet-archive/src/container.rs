// SPDX-License-Identifier: MIT
//! The container a mount was indexed from, and the check that member reads
//! still see that same file.
//!
//! An index records where each member's bytes are (offsets, checkpoints).
//! A member read opens the container again by path, so if the file was
//! rewritten after indexing -- even in place, at the same size -- those
//! offsets would point into different bytes and the read would return
//! them without error. [`ContainerIdentity`] (size, modification and
//! change times, device, inode, taken when the index is built) is checked every time a
//! format opens the container for a member: [`VerifyingFs`] wraps the
//! source filesystem the framework hands to every format, so `ar`, zip and
//! the tar family all get the check without doing anything. A mismatch is
//! `Retryable` ("the archive changed since it was opened"): re-opening the
//! archive indexes the new file.
//!
//! The change time (ctime) is what tells a rewrite that put the old
//! modification time back. The kernel also moves it for a `chmod`, a
//! rename or a new hard link of the container, which leave the bytes
//! alone: those too end the mount's reads until the archive is opened
//! again. Where the backend has no ctime, or one that moves with every
//! `stat` ([`ctime_drifts`]), the other fields decide.
//!
//! Limits: the check runs when the container is opened, so a rewrite while
//! a member stream is already reading is caught only by the codec's own
//! checks, if any. A rewrite within one tick of the filesystem's coarse
//! timestamp clock (a few milliseconds on Linux), at the same size and
//! inode, is not detected. A spill copy (private, never rewritten) is not
//! checked.

use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, MetaPatch, Metadata, Result, Timestamp, VPath, VfsError};
use duet_vfs::mount::{MountSource, ctime_drifts};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    Mode, RemoveKind, RenameFlags, VolumeStats, WriteOpts,
};
use futures_core::stream::BoxStream;

/// What identifies one version of a container file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerIdentity {
    pub size: u64,
    pub modified: Option<Timestamp>,
    /// Where the backend has one ([`Metadata::changed`]).
    pub changed: Option<Timestamp>,
    pub dev: Option<u64>,
    pub ino: Option<u64>,
}

impl ContainerIdentity {
    pub fn of(m: &Metadata) -> Self {
        ContainerIdentity {
            size: m.size,
            modified: m.modified,
            changed: m.changed,
            dev: m.dev,
            ino: m.ino,
        }
    }
}

pub(crate) fn changed(path: &VPath) -> Box<VfsError> {
    Box::new(
        VfsError::new(
            ErrorKind::Retryable,
            "the archive changed since it was opened; open it again to see its current contents",
        )
        .with_path(path.clone()),
    )
}

/// Opens `src`'s container for a parse or a member. It was a regular file
/// when it was mounted; if it is anything else by now it changed, and in
/// particular a FIFO is not waited for.
pub(crate) async fn open_container(src: &MountSource) -> Result<Box<dyn AsyncReadSeek>> {
    let r = src.fs.open_regular(&src.path).await?;
    r.ok_or_else(|| changed(&crate::format::user_path(src)))
}

/// The container's filesystem, checking [`ContainerIdentity`] before every
/// open of the container. Everything else is passed through.
pub(crate) struct VerifyingFs {
    pub(crate) inner: Arc<dyn FileSystem>,
    pub(crate) path: VPath,
    pub(crate) identity: ContainerIdentity,
    /// The container as the user opened it, for the error.
    pub(crate) shown: VPath,
}

impl VerifyingFs {
    async fn verify(&self) -> Result<()> {
        let now = self.inner.stat(&self.path, true).await?;
        let seen = ContainerIdentity::of(&now);
        let but_for_ctime = ContainerIdentity {
            changed: self.identity.changed,
            ..seen
        } == self.identity;
        if seen != self.identity
            && !(but_for_ctime && ctime_drifts(self.inner.as_ref(), &self.path, &now).await?)
        {
            tracing::warn!(container = %self.shown, "archive changed under a live mount");
            return Err(changed(&self.shown));
        }
        Ok(())
    }
}

#[async_trait]
impl FileSystem for VerifyingFs {
    fn scheme(&self) -> &'static str {
        self.inner.scheme()
    }

    fn caps(&self) -> Caps {
        self.inner.caps()
    }

    fn caps_for(&self, p: &VPath) -> Caps {
        self.inner.caps_for(p)
    }

    fn read_locality(&self, p: &VPath) -> Option<u64> {
        self.inner.read_locality(p)
    }

    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        self.inner.read_dir(p, opts)
    }

    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        self.inner.stat(p, follow).await
    }

    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        self.inner.volume_stats(p).await
    }

    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        if p == &self.path {
            self.verify().await?;
        }
        self.inner.open_read(p).await
    }

    async fn open_regular(&self, p: &VPath) -> Result<Option<Box<dyn AsyncReadSeek>>> {
        if p == &self.path {
            self.verify().await?;
        }
        self.inner.open_regular(p).await
    }

    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        self.inner.open_write(p, o).await
    }

    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
        self.inner.create_dir(p, mode).await
    }

    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
        self.inner.remove(p, kind).await
    }

    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
        self.inner.rename(from, to, flags).await
    }

    async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
        self.inner.link(source, dest).await
    }

    async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
        self.inner.symlink(target, link_path).await
    }

    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        self.inner.set_meta(p, m).await
    }

    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        self.inner.watch(p)
    }

    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        self.inner.server_side_copy(from, to, on_progress).await
    }

    async fn entry_identity(&self, p: &VPath) -> Result<duet_vfs::EntryIdentity> {
        self.inner.entry_identity(p).await
    }
}
