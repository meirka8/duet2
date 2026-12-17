//! `Vfs` — the router: one `FileSystem` over every mount.

use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, MetaPatch, Metadata, Result, VPath, VfsError};
use futures_core::stream::BoxStream;
use futures_util::StreamExt;

use super::leased::{LeasedReader, LeasedSyncHandle, LeasedWriter, drive};
use super::table::{MountLease, MountTable};
use crate::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    Mode, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle, VolumeStats, WriteOpts,
};

/// Label of the leases the router takes for the duration of one call.
const CALL: &str = "call";

/// A [`FileSystem`] that serves every path by handing it to the backend of
/// the path's mount (design.md §9.1, T-6.1.1).
///
/// Nested mounts are opened on first use through the [`MountTable`], and
/// each call holds a lease on its mount for as long as it runs; a reader,
/// writer, sync handle or stream it returns holds one until dropped. A
/// mount nobody else holds is therefore torn down when the last such use
/// ends, and its index stays cached for the next.
///
/// The executor and the UI switch from `LocalFs` to this in later Phase 6
/// branches (B5, B10); nothing uses it in production yet.
///
/// # What is not a per-mount question
///
/// [`FileSystem::caps`] has no path, and a router spans backends with
/// different capabilities, so it reports `Caps::empty()` (the trait's
/// pessimistic answer). Callers ask [`FileSystem::caps_for`], which the
/// router answers from the backend serving that path. `sync_handles_supported`
/// and `pending_writeback_bytes` are answered by the `file:` root, the only
/// backend for which they mean anything today.
#[derive(Clone, Debug)]
pub struct Vfs {
    table: MountTable,
}

impl Vfs {
    pub fn new(table: MountTable) -> Self {
        Vfs { table }
    }

    pub fn table(&self) -> &MountTable {
        &self.table
    }

    async fn lease(&self, p: &VPath) -> Result<MountLease> {
        self.table
            .mount(p.mount(), CALL)
            .await
            .map_err(|e| attach_path(e, p))
    }

    fn local_root(&self) -> Option<Arc<dyn FileSystem>> {
        self.table.lookup(&duet_types::MountId::local())
    }
}

/// Adds `p` to an error that has no path yet.
fn attach_path(e: Box<VfsError>, p: &VPath) -> Box<VfsError> {
    if e.path().is_some() {
        e
    } else {
        Box::new(e.with_path(p.clone()))
    }
}

fn cross_mount(what: &str, from: &VPath) -> Box<VfsError> {
    Box::new(
        VfsError::new(
            ErrorKind::Fatal,
            format!("cannot {what} across mounts; copy and remove instead"),
        )
        .with_path(from.clone()),
    )
}

#[async_trait]
impl FileSystem for Vfs {
    fn scheme(&self) -> &'static str {
        "vfs"
    }

    fn caps(&self) -> Caps {
        Caps::empty()
    }

    fn caps_for(&self, p: &VPath) -> Caps {
        // Synchronous: answered for mounts that are open (and roots). A
        // nested mount nobody holds is closed and claims nothing; the
        // caller opens it (any call does) before relying on its caps.
        self.table
            .lookup(p.mount())
            .map(|fs| fs.caps_for(p))
            .unwrap_or_else(Caps::empty)
    }

    fn read_locality(&self, p: &VPath) -> Option<u64> {
        self.table.lookup(p.mount())?.read_locality(p)
    }

    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        let table = self.table.clone();
        let p = p.clone();
        drive(move |tx| async move {
            let lease = match table.mount(p.mount(), CALL).await {
                Ok(l) => l,
                Err(e) => {
                    let _ = tx.send(Err(attach_path(e, &p))).await;
                    return;
                }
            };
            let fs = lease.fs().clone();
            let mut inner = fs.read_dir(&p, opts);
            while let Some(chunk) = inner.next().await {
                if tx.send(chunk).await.is_err() {
                    break;
                }
            }
            drop(inner);
            drop(lease);
        })
    }

    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        let lease = self.lease(p).await?;
        lease.fs().stat(p, follow).await
    }

    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        let lease = self.lease(p).await?;
        lease.fs().volume_stats(p).await
    }

    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        let lease = self.lease(p).await?;
        let inner = lease.fs().open_read(p).await?;
        Ok(Box::new(LeasedReader {
            inner,
            _lease: lease,
        }))
    }

    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        let lease = self.lease(p).await?;
        let inner = lease.fs().open_write(p, o).await?;
        Ok(Box::new(LeasedWriter {
            inner,
            _lease: lease,
        }))
    }

    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
        let lease = self.lease(p).await?;
        lease.fs().create_dir(p, mode).await
    }

    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
        let lease = self.lease(p).await?;
        lease.fs().remove(p, kind).await
    }

    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
        if from.mount() != to.mount() {
            return Err(cross_mount("rename", from));
        }
        let lease = self.lease(from).await?;
        lease.fs().rename(from, to, flags).await
    }

    async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
        if source.mount() != dest.mount() {
            return Err(cross_mount("hard-link", source));
        }
        let lease = self.lease(source).await?;
        lease.fs().link(source, dest).await
    }

    async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
        let lease = self.lease(link_path).await?;
        lease.fs().symlink(target, link_path).await
    }

    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        let lease = self.lease(p).await?;
        lease.fs().set_meta(p, m).await
    }

    /// Validates the subscription synchronously (so an unsupported or
    /// missing path is an immediate `Err`, as the trait asks), then serves
    /// the events from a second subscription owned by the returned stream.
    /// Only for an open mount or a root: a nested mount nobody holds is
    /// reported `NotFound`.
    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        let lease = self.table.try_lease(p.mount(), CALL).ok_or_else(|| {
            Box::new(
                VfsError::new(ErrorKind::NotFound, "this location is not open")
                    .with_path(p.clone()),
            )
        })?;
        drop(lease.fs().watch(p)?);
        let p = p.clone();
        Ok(drive(move |tx| async move {
            let fs = lease.fs().clone();
            let Ok(mut inner) = fs.watch(&p) else { return };
            while let Some(ev) = inner.next().await {
                if tx.send(ev).await.is_err() {
                    break;
                }
            }
            drop(inner);
            drop(lease);
        }))
    }

    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        if from.mount() != to.mount() {
            return Ok(CopyOutcome::Unsupported);
        }
        let lease = self.lease(from).await?;
        lease.fs().server_side_copy(from, to, on_progress).await
    }

    async fn sync(&self, p: &VPath) -> Result<()> {
        let lease = self.lease(p).await?;
        lease.fs().sync(p).await
    }

    async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
        let lease = self.lease(p).await?;
        lease.fs().sync_fs(p).await
    }

    async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn SyncHandle>>> {
        let lease = self.lease(p).await?;
        let inner = lease.fs().sync_handle(p).await?;
        Ok(inner.map(|inner| {
            Box::new(LeasedSyncHandle {
                inner,
                _lease: lease,
            }) as Box<dyn SyncHandle>
        }))
    }

    fn sync_handles_supported(&self) -> bool {
        self.local_root()
            .is_some_and(|fs| fs.sync_handles_supported())
    }

    fn pending_writeback_bytes(&self) -> Option<u64> {
        self.local_root()?.pending_writeback_bytes()
    }
}
