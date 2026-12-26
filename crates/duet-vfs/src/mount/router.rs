//! `Vfs` — the router: one `FileSystem` over every mount.

use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, MetaPatch, Metadata, Result, VPath, VfsError};
use futures_core::stream::BoxStream;
use futures_util::StreamExt;

use super::canon::canonical_path;
use super::leased::{LeasedHold, LeasedSyncHandle, LeasedWriter, drive};
use super::pinned::Pins;
use super::table::{MountLease, MountTable};
use crate::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    Mode, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle, VolumeStats, WriteOpts, Writers,
};

/// Label of the leases the router takes for the duration of one call.
const CALL: &str = "call";

/// A [`FileSystem`] that serves every path by handing it to the backend of
/// the path's mount (design.md §9.1, T-6.1.1).
///
/// Every path is canonicalised first: container paths in its mount chain
/// lose their `.`/`..`, and inside a nested mount `..` cannot climb above
/// the archive's root (`NotFound`), so no backend ever sees an escaping
/// path and one container is one mount.
///
/// Nested mounts are opened on first use through the [`MountTable`], and
/// each call holds a lease on its mount for as long as it runs; a reader,
/// writer, sync handle or stream it returns holds one until dropped. A
/// mount nobody else holds is therefore torn down when the last such use
/// ends, and its index stays cached for the next.
///
/// A call always goes to the current mount of its path. A holder of a lease
/// on a retired one ([`MountTable::retire`]) that wants the version it has
/// open asks [`MountLease::fs`], or a router pinned to it
/// ([`Self::pinned`]).
///
/// Nothing in the application goes through this yet: the UI's listings
/// switch to it with the archive panel PR (B5), the executor and the
/// recovery after a crash with B10.
///
/// # What is not a per-mount question
///
/// [`FileSystem::caps`] has no path, and a router spans backends with
/// different capabilities, so it reports `Caps::empty()` (the trait's
/// pessimistic answer). Callers ask [`FileSystem::caps_for`], which the
/// router answers from the backend serving that path.
/// `sync_handles_supported`, `pending_writeback_bytes` and
/// `pending_writeback_upper_bound` are answered by the `file:` root, the
/// only backend for which they mean anything today.
#[derive(Clone, Debug)]
pub struct Vfs {
    table: MountTable,
    /// The roots of a [`FileSystem::confined`] view: every call is handed
    /// to the serving backend's own confined view of them.
    confine: Option<Arc<[crate::ConfineRoot]>>,
    /// The only nested mounts there are, for a [`Self::pinned`] router.
    pins: Option<Arc<Pins>>,
}

impl Vfs {
    pub fn new(table: MountTable) -> Self {
        Vfs {
            table,
            confine: None,
            pins: None,
        }
    }

    pub(super) fn with_pins(&self, pins: Arc<Pins>) -> Self {
        Vfs {
            pins: Some(pins),
            ..self.clone()
        }
    }

    pub(super) fn pin_set(&self) -> Option<&Pins> {
        self.pins.as_deref()
    }

    /// The backend a call under `lease` goes to: the mount's own, or its
    /// confined view when this router is one (a backend that has none is
    /// used as it is).
    fn on(&self, lease: &MountLease) -> Arc<dyn FileSystem> {
        match &self.confine {
            Some(roots) => lease
                .fs()
                .confined(roots)
                .unwrap_or_else(|| Arc::clone(lease.fs())),
            None => Arc::clone(lease.fs()),
        }
    }

    pub fn table(&self) -> &MountTable {
        &self.table
    }

    /// The canonical form of `p` and a lease on its mount.
    async fn lease(&self, p: &VPath) -> Result<(VPath, MountLease)> {
        let p = canonical_path(p)?;
        if let (true, Some(pins)) = (p.mount().is_nested(), &self.pins) {
            let lease = pins.lease(&p)?;
            return Ok((p, lease));
        }
        let lease = self
            .table
            .mount(p.mount(), CALL)
            .await
            .map_err(|e| attach_path(e, &p))?;
        Ok((p, lease))
    }

    /// A lease on an already-open mount (or root), for synchronous
    /// questions; never opens anything.
    fn open_lease(&self, p: &VPath) -> Option<(VPath, MountLease)> {
        let p = canonical_path(p).ok()?;
        let lease = match &self.pins {
            Some(pins) if p.mount().is_nested() => pins.get(p.mount())?.clone(),
            _ => self.table.try_lease(p.mount(), CALL)?,
        };
        Some((p, lease))
    }

    fn local_root(&self) -> Option<MountLease> {
        self.table.try_lease(&duet_types::MountId::local(), CALL)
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
            ErrorKind::CrossMount,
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
        self.open_lease(p)
            .map(|(p, lease)| lease.fs().caps_for(&p))
            .unwrap_or_else(Caps::empty)
    }

    /// For a mount that is not open, the cautious answer: nothing is known
    /// of its content.
    fn content_traits(&self, p: &VPath) -> crate::ContentTraits {
        self.open_lease(p)
            .map(|(p, lease)| lease.fs().content_traits(&p))
            .unwrap_or(crate::ContentTraits::UNKNOWN)
    }

    fn read_locality(&self, p: &VPath) -> Option<u64> {
        let (p, lease) = self.open_lease(p)?;
        lease.fs().read_locality(&p)
    }

    /// The same router, with every call handed to the serving backend's
    /// confined view of `roots` (each backend sees all of them and keeps
    /// its own).
    fn confined(&self, roots: &[crate::ConfineRoot]) -> Option<Arc<dyn FileSystem>> {
        Some(Arc::new(Vfs {
            table: self.table.clone(),
            pins: self.pins.clone(),
            confine: Some(
                roots
                    .iter()
                    .filter_map(|r| {
                        canonical_path(&r.path)
                            .ok()
                            .map(|path| crate::ConfineRoot { path, ..r.clone() })
                    })
                    .collect(),
            ),
        }))
    }

    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        let me = self.clone();
        let p = p.clone();
        drive(move |tx| async move {
            let (p, lease) = match me.lease(&p).await {
                Ok(v) => v,
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            };
            let fs = me.on(&lease);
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
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).stat(p, follow).await
    }

    async fn stat_fresh(&self, p: &VPath) -> Result<Metadata> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).stat_fresh(p).await
    }

    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).volume_stats(p).await
    }

    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        let (p, lease) = self.lease(p).await?;
        let fs = self.on(&lease);
        if let Some(handle) = self.for_a_job(&lease) {
            return self.open_for_a_job(handle, lease, fs, p).await;
        }
        let inner = self
            .opening(&lease, async move { fs.open_read(&p).await })
            .await?;
        Ok(self.reader(inner, lease))
    }

    async fn open_regular(&self, p: &VPath) -> Result<Option<Box<dyn AsyncReadSeek>>> {
        let (p, lease) = self.lease(p).await?;
        let fs = self.on(&lease);
        let inner = self
            .opening(&lease, async move { fs.open_regular(&p).await })
            .await?;
        Ok(inner.map(|inner| self.reader(inner, lease)))
    }

    async fn open_regular_with_metadata(
        &self,
        p: &VPath,
    ) -> Result<Option<(Box<dyn AsyncReadSeek>, Metadata)>> {
        let (p, lease) = self.lease(p).await?;
        let fs = self.on(&lease);
        let opened = self
            .opening(
                &lease,
                async move { fs.open_regular_with_metadata(&p).await },
            )
            .await?;
        Ok(opened.map(|(inner, meta)| (self.reader(inner, lease), meta)))
    }

    async fn hold_off_writers(&self, p: &VPath) -> Result<Writers> {
        let (p, lease) = self.lease(p).await?;
        Ok(match self.on(&lease).hold_off_writers(&p).await? {
            Writers::HeldOff(inner) => Writers::HeldOff(Box::new(LeasedHold {
                inner,
                _lease: lease,
            })),
            other => other,
        })
    }

    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        let inner = self.on(&lease).open_write(p, o).await?;
        Ok(Box::new(LeasedWriter {
            inner,
            _lease: lease,
        }))
    }

    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).create_dir(p, mode).await
    }

    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).remove(p, kind).await
    }

    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
        let (from, lease) = self.lease(from).await?;
        let to = canonical_path(to)?;
        if from.mount() != to.mount() {
            return Err(cross_mount("rename", &from));
        }
        self.on(&lease).rename(&from, &to, flags).await
    }

    async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
        let (source, lease) = self.lease(source).await?;
        let dest = canonical_path(dest)?;
        if source.mount() != dest.mount() {
            return Err(cross_mount("hard-link", &source));
        }
        self.on(&lease).link(&source, &dest).await
    }

    async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
        let (link_path, lease) = self.lease(link_path).await?;
        self.on(&lease).symlink(target, &link_path).await
    }

    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).set_meta(p, m).await
    }

    /// Validates the subscription synchronously (so an unsupported or
    /// missing path is an immediate `Err`, as the trait asks), then serves
    /// the events from a second subscription owned by the returned stream.
    /// The stream starts with [`ChangeEvent::Overflow`], since events
    /// between the two subscriptions are lost and the consumer must
    /// rescan; if the second subscription fails, it yields `Overflow` and
    /// ends rather than ending silently. Only for an open mount or a root:
    /// a nested mount nobody holds is `NotFound`.
    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        let (p, lease) = self.open_lease(p).ok_or_else(|| {
            Box::new(
                VfsError::new(ErrorKind::NotFound, "this location is not open")
                    .with_path(p.clone()),
            )
        })?;
        drop(lease.fs().watch(&p)?);
        Ok(drive(move |tx| async move {
            if tx.send(ChangeEvent::Overflow).await.is_err() {
                return;
            }
            let fs = lease.fs().clone();
            let mut inner = match fs.watch(&p) {
                Ok(s) => s,
                Err(_) => {
                    let _ = tx.send(ChangeEvent::Overflow).await;
                    return;
                }
            };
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
        let from = canonical_path(from)?;
        let to = canonical_path(to)?;
        if from.mount() != to.mount() {
            return Ok(CopyOutcome::Unsupported);
        }
        let (from, lease) = self.lease(&from).await?;
        self.on(&lease)
            .server_side_copy(&from, &to, on_progress)
            .await
    }

    async fn sync(&self, p: &VPath) -> Result<()> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).sync(p).await
    }

    async fn sync_published(&self, p: &VPath) -> Result<()> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).sync_published(p).await
    }

    async fn confirm_flushed(&self, p: &VPath) -> Result<()> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).confirm_flushed(p).await
    }

    async fn entry_is_only_a_name(&self, dir: &VPath) -> bool {
        match self.lease(dir).await {
            Ok((dir, lease)) => self.on(&lease).entry_is_only_a_name(&dir).await,
            Err(_) => false,
        }
    }

    async fn journal_is_certain(&self, p: &VPath) -> bool {
        match self.lease(p).await {
            Ok((p, lease)) => self.on(&lease).journal_is_certain(&p).await,
            Err(_) => false,
        }
    }

    async fn mount_inside(&self, folders: &[VPath]) -> Result<Option<(usize, String)>> {
        // Each mount is asked once: every question costs it a look at all mounts.
        let mut asked: Vec<(MountLease, Vec<usize>, Vec<VPath>)> = Vec::new();
        for (index, folder) in folders.iter().enumerate() {
            let Ok(p) = canonical_path(folder) else {
                continue;
            };
            let on = asked
                .iter_mut()
                .find(|(_, _, of)| of[0].mount() == p.mount());
            if let Some((_, indices, of)) = on {
                indices.push(index);
                of.push(p);
            } else if let Ok((p, lease)) = self.lease(folder).await {
                asked.push((lease, vec![index], vec![p]));
            }
        }
        let mut first: Option<(usize, String)> = None;
        for (lease, indices, of) in &asked {
            if let Some((at, mount)) = self.on(lease).mount_inside(of).await?
                && first.as_ref().is_none_or(|(index, _)| indices[at] < *index)
            {
                first = Some((indices[at], mount));
            }
        }
        Ok(first)
    }

    async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).sync_fs(p).await
    }

    async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn SyncHandle>>> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        let inner = self.on(&lease).sync_handle(p).await?;
        Ok(inner.map(|inner| {
            Box::new(LeasedSyncHandle {
                inner,
                _lease: lease,
            }) as Box<dyn SyncHandle>
        }))
    }

    fn sync_handles_supported(&self) -> bool {
        self.local_root()
            .is_some_and(|l| l.fs().sync_handles_supported())
    }

    fn pending_writeback_bytes(&self) -> Option<u64> {
        self.local_root()?.fs().pending_writeback_bytes()
    }

    // Forwarded, not left to the provided implementation: that falls back
    // to `pending_writeback_bytes`, which leaves out FUSE writeback-cache
    // pages, and the on-disk progress figure would then read high.
    fn pending_writeback_upper_bound(&self) -> Option<u64> {
        self.local_root()?.fs().pending_writeback_upper_bound()
    }

    async fn device_of(&self, p: &VPath) -> Result<crate::DeviceIdentity> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).device_of(p).await
    }

    async fn entry_identity(&self, p: &VPath) -> Result<crate::EntryIdentity> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).entry_identity(p).await
    }

    async fn numbers_are_lent(&self, p: &VPath) -> bool {
        let Ok((p, lease)) = self.lease(p).await else {
            return false;
        };
        lease.fs().numbers_are_lent(&p).await
    }

    async fn is_in_memory(&self, p: &VPath) -> bool {
        let Ok((p, lease)) = self.lease(p).await else {
            return false;
        };
        lease.fs().is_in_memory(&p).await
    }

    async fn file_identity(&self, p: &VPath) -> Result<Option<crate::FileIdentity>> {
        let (p, lease) = self.lease(p).await?;
        let p = &p;
        self.on(&lease).file_identity(p).await
    }

    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        let Ok((p, lease)) = self.lease(p).await else {
            return false;
        };
        lease.fs().exchange_replace_supported(&p).await
    }

    async fn may_miss_new_names(&self, p: &VPath) -> bool {
        let Ok((p, lease)) = self.lease(p).await else {
            return true;
        };
        lease.fs().may_miss_new_names(&p).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the guard is told of a root goes through the router whole: a
    /// flag it leaves out would call a drive that is lost for good "away".
    #[tokio::test]
    async fn a_confined_view_is_told_everything_about_its_roots() {
        use std::error::Error;
        let dir = tempfile::TempDir::new().unwrap();
        let path = duet_types::UnixPathBuf::new(dir.path().to_str().unwrap()).unwrap();
        let path = VPath::local(path);
        let fs = crate::LocalFs;
        let meta = fs.stat(&path, true).await.unwrap();
        let root = crate::ConfineRoot {
            path: path.clone(),
            identity: Some(crate::EntryIdentity {
                dev: meta.dev,
                ino: meta.ino,
                ..Default::default()
            }),
            numbers_lent: true,
        };
        let table = MountTable::new(Default::default());
        table.register_root(duet_types::MountId::local(), Arc::new(fs));
        let router = Vfs::new(table);
        let guard = router.confined(&[root]).unwrap();
        let e = guard
            .entry_identity(&path.join("x").unwrap())
            .await
            .unwrap_err();
        let why = e.source().unwrap_or_else(|| panic!("{e:?}"));
        assert!(why.is::<crate::local::NeverKnownAgain>(), "{e}");
    }

    /// Two mounts are asked, and what the second one finds is where it is among
    /// all folders, not among its own.
    #[tokio::test]
    async fn the_first_folder_with_a_mount_is_counted_among_all_of_them() {
        use duet_types::{MountId, Scheme, UnixPathBuf};
        let at = |path: &str| UnixPathBuf::new(path).unwrap();
        let elsewhere = MountId::Root {
            scheme: Scheme::new("other").unwrap(),
            authority: None,
        };
        let archived = MountId::Nested {
            scheme: Scheme::new("zip").unwrap(),
            parent: Arc::new(VPath::local(at("/not there.zip"))),
        };
        let table = MountTable::new(Default::default());
        table.register_root(MountId::local(), Arc::new(crate::LocalFs));
        table.register_root(elsewhere.clone(), Arc::new(crate::LocalFs));
        let router = Vfs::new(table);
        let dir = tempfile::TempDir::new().unwrap();
        let empty = VPath::local(at(dir.path().to_str().unwrap()));
        let mounted = VPath::local(at("/proc"));
        for first in [elsewhere, archived] {
            let folders = [VPath::new(first, at("/x")), empty.clone(), mounted.clone()];
            let found = router.mount_inside(&folders).await.unwrap();
            assert_eq!(found, Some((2, String::new())));
            let found = router.mount_inside(&folders[..2]).await.unwrap();
            assert_eq!(found, None);
        }
    }

    /// Each method forwards to the backend serving the path, or answers
    /// for the whole router on purpose, as `caps` does.
    #[test]
    fn the_router_overrides_every_file_system_method() {
        crate::overrides::assert_all_but(
            include_str!("router.rs"),
            "impl FileSystem for Vfs {",
            &[],
        );
    }
}
