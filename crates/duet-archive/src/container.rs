// SPDX-License-Identifier: MIT
//! The container a mount was indexed from, and the check that member reads
//! still see that same file.
//!
//! An index records where each member's bytes are (offsets, checkpoints).
//! A member read opens the container again by path, so if the file was
//! rewritten after indexing -- even in place, at the same size -- those
//! offsets would point into different bytes and the read would return
//! them without error. [`ContainerIdentity`] (size, modification and
//! change times, device, inode, taken when the index is built) is checked
//! every time a format opens the container for a member: [`VerifyingFs`]
//! wraps the source filesystem the framework hands to every format, so
//! `ar`, zip and the tar family all get the check without doing anything.
//! A mismatch is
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
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, ConfineRoot, CopyOutcome, DeviceIdentity,
    DirEntry, FileSystem, ListOpts, Mode, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle,
    VolumeStats, WriteOpts,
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

    fn content_traits(&self, p: &VPath) -> duet_vfs::ContentTraits {
        self.inner.content_traits(p)
    }

    fn read_locality(&self, p: &VPath) -> Option<u64> {
        self.inner.read_locality(p)
    }

    /// The confined view checks the container as well.
    fn confined(&self, roots: &[ConfineRoot]) -> Option<Arc<dyn FileSystem>> {
        let inner = self.inner.confined(roots)?;
        Some(Arc::new(VerifyingFs {
            inner,
            path: self.path.clone(),
            identity: self.identity,
            shown: self.shown.clone(),
        }))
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

    async fn sync(&self, p: &VPath) -> Result<()> {
        self.inner.sync(p).await
    }

    async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
        self.inner.sync_fs(p).await
    }

    async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn SyncHandle>>> {
        self.inner.sync_handle(p).await
    }

    fn sync_handles_supported(&self) -> bool {
        self.inner.sync_handles_supported()
    }

    fn pending_writeback_bytes(&self) -> Option<u64> {
        self.inner.pending_writeback_bytes()
    }

    fn pending_writeback_upper_bound(&self) -> Option<u64> {
        self.inner.pending_writeback_upper_bound()
    }

    async fn device_of(&self, p: &VPath) -> Result<DeviceIdentity> {
        self.inner.device_of(p).await
    }

    async fn entry_identity(&self, p: &VPath) -> Result<duet_vfs::EntryIdentity> {
        self.inner.entry_identity(p).await
    }

    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        self.inner.exchange_replace_supported(p).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `fn`s of the block after `header` (as in the router's test).
    fn methods_after(source: &str, header: &str) -> Vec<String> {
        let body = &source[source.find(header).expect("header present")..];
        let end = body.find("\n}\n").expect("block closes");
        body[..end]
            .lines()
            .filter_map(|line| {
                let rest = line
                    .strip_prefix("    async fn ")
                    .or_else(|| line.strip_prefix("    fn "))?;
                Some(rest.split(['(', '<']).next()?.trim().to_string())
            })
            .collect()
    }

    /// A provided method left out here would answer for the wrapper, not
    /// for the backend that holds the archive.
    #[test]
    fn the_wrapper_overrides_every_file_system_method() {
        let mut wanted = methods_after(
            include_str!("../../duet-vfs/src/fs.rs"),
            "pub trait FileSystem",
        );
        let mut have = methods_after(
            include_str!("container.rs"),
            "impl FileSystem for VerifyingFs {",
        );
        assert!(wanted.len() > 10, "parsed the trait: {wanted:?}");
        wanted.sort();
        have.sort();
        assert_eq!(have, wanted);
    }

    #[tokio::test]
    async fn a_confined_view_still_checks_the_container() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.zip");
        std::fs::write(&file, b"one").unwrap();
        let vpath = |p: &std::path::Path| {
            VPath::local(duet_types::UnixPathBuf::new(p.to_str().unwrap()).unwrap())
        };
        let inner: Arc<dyn FileSystem> = Arc::new(duet_vfs::LocalFs);
        let path = vpath(&file);
        let identity = ContainerIdentity::of(&inner.stat(&path, true).await.unwrap());
        let fs = VerifyingFs {
            inner,
            path: path.clone(),
            identity,
            shown: path.clone(),
        };
        let root = duet_vfs::ConfineRoot::from(vpath(dir.path()));
        let view = fs.confined(&[root]).expect("LocalFs has such a view");
        assert!(view.open_read(&path).await.is_ok());
        std::fs::write(&file, b"another").unwrap();
        let e = view.open_read(&path).await.err().expect("changed");
        assert_eq!(e.kind(), ErrorKind::Retryable);
    }
}
