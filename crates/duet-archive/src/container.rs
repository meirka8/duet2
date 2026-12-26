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
//! every time a format opens the container, for its table of contents or
//! for a member. It is the opened file itself that is looked at
//! ([`FileSystem::open_regular_with_metadata`]), so that a folder or a
//! symlink on the way to it that leads elsewhere for a moment changes
//! nothing; where the backend can only say what is at the path, that is
//! done before and after the open. [`VerifyingFs`] wraps the source filesystem the framework hands
//! to every format, so `ar`, zip and the tar family all get the check
//! without doing anything.
//! A mismatch is
//! `Retryable` ("the archive changed since it was opened"): re-opening the
//! archive indexes the new file.
//!
//! The change time (ctime) is what tells a rewrite that put the old
//! modification time back. The kernel also moves it for a `chmod`, a
//! rename or a new hard link of the container, which leave the bytes
//! alone: those too end the mount's reads until the archive is opened
//! again. Where the backend has no ctime, or had one that moved with every
//! `stat` both before and after the archive was parsed
//! ([`duet_vfs::mount::ctime_drifts`]), the other fields decide.
//!
//! Limits: the check runs when the container is opened, so a rewrite while
//! a member stream is already reading is caught only by the codec's own
//! checks, if any, and by a router pinned to the mount
//! ([`duet_vfs::Vfs::pinned`]), which looks again at a member's end. A rewrite within one tick of the filesystem's coarse
//! timestamp clock (a few milliseconds on Linux), at the same size and
//! inode, is not detected. On a backend without descriptors a folder
//! swapped there and back between the two looks goes unnoticed, and, where
//! there is no ctime either, so does the container itself. A spill copy (private, never rewritten)
//! is not checked.

use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, MetaPatch, Metadata, Result, Timestamp, VPath, VfsError};
use duet_vfs::mount::MountSource;
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, ConfineRoot, CopyOutcome, DeviceIdentity,
    DirEntry, FileSystem, ListOpts, Mode, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle,
    VolumeStats, WriteOpts, Writers,
};
use futures_core::stream::BoxStream;

/// What identifies one version of a container file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerIdentity {
    pub size: u64,
    pub modified: Option<Timestamp>,
    /// Where the backend has one that means something
    /// ([`Metadata::changed`]); without it the ctime is not compared.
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

/// The container's filesystem, checking [`ContainerIdentity`] before and
/// after every open of the container. Everything else is passed through.
pub(crate) struct VerifyingFs {
    pub(crate) inner: Arc<dyn FileSystem>,
    pub(crate) path: VPath,
    pub(crate) identity: ContainerIdentity,
    /// The container as the user opened it, for the error.
    pub(crate) shown: VPath,
    /// Whether that is a name out of an encrypted archive.
    pub(crate) confidential: bool,
}

impl VerifyingFs {
    async fn verify(&self) -> Result<()> {
        self.is_it(&self.inner.stat(&self.path, true).await?)
    }

    fn is_it(&self, found: &Metadata) -> Result<()> {
        let mut now = ContainerIdentity::of(found);
        if self.identity.changed.is_none() {
            now.changed = None;
        }
        if now != self.identity {
            match self.confidential {
                true => tracing::warn!("an archive in an encrypted one changed under a live mount"),
                false => {
                    tracing::warn!(container = ?self.shown, "archive changed under a live mount");
                }
            }
            return Err(changed(&self.shown));
        }
        Ok(())
    }

    /// Awaits `open`, an open of `p`. If that is the container, the check
    /// before it saves opening something else for nothing, and the one
    /// after it is what vouches for the handle: a file renamed over the
    /// container in between is still there, and one that is gone again, or
    /// a rewrite, has moved the ctime.
    async fn verified<T>(&self, p: &VPath, open: impl Future<Output = Result<T>>) -> Result<T> {
        if p != &self.path {
            return open.await;
        }
        self.verify().await?;
        let opened = open.await?;
        self.verify().await?;
        Ok(opened)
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
            confidential: self.confidential,
        }))
    }

    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        self.inner.read_dir(p, opts)
    }

    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        self.inner.stat(p, follow).await
    }

    async fn stat_fresh(&self, p: &VPath) -> Result<Metadata> {
        self.inner.stat_fresh(p).await
    }

    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        self.inner.volume_stats(p).await
    }

    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        self.verified(p, self.inner.open_read(p)).await
    }

    async fn open_regular(&self, p: &VPath) -> Result<Option<Box<dyn AsyncReadSeek>>> {
        let opened = self.open_regular_with_metadata(p).await?;
        Ok(opened.map(|(r, _)| r))
    }

    /// Goes by the opened file itself, if the backend can say.
    async fn open_regular_with_metadata(
        &self,
        p: &VPath,
    ) -> Result<Option<(Box<dyn AsyncReadSeek>, Metadata)>> {
        let opened = self.inner.open_regular_with_metadata(p).await?;
        if let (Some((_, found)), true) = (&opened, p == &self.path) {
            self.is_it(found)?;
        }
        Ok(opened)
    }

    async fn hold_off_writers(&self, p: &VPath) -> Result<Writers> {
        self.inner.hold_off_writers(p).await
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

    async fn sync_published(&self, p: &VPath) -> Result<()> {
        self.inner.sync_published(p).await
    }

    async fn confirm_flushed(&self, p: &VPath) -> Result<()> {
        self.inner.confirm_flushed(p).await
    }

    async fn entry_is_only_a_name(&self, dir: &VPath) -> bool {
        self.inner.entry_is_only_a_name(dir).await
    }

    async fn mount_inside(&self, folders: &[VPath]) -> Result<Option<(usize, String)>> {
        self.inner.mount_inside(folders).await
    }

    async fn journal_is_certain(&self, p: &VPath) -> bool {
        self.inner.journal_is_certain(p).await
    }

    async fn drive_of(&self, p: &VPath) -> Result<duet_vfs::Drive> {
        self.inner.drive_of(p).await
    }

    async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
        self.inner.sync_fs(p).await
    }

    async fn flush_drive(&self, p: &VPath) -> Result<()> {
        self.inner.flush_drive(p).await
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

    async fn numbers_are_lent(&self, p: &VPath) -> bool {
        self.inner.numbers_are_lent(p).await
    }

    async fn file_identity(&self, p: &VPath) -> Result<Option<duet_vfs::FileIdentity>> {
        self.inner.file_identity(p).await
    }

    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        self.inner.exchange_replace_supported(p).await
    }

    async fn may_miss_new_names(&self, p: &VPath) -> bool {
        self.inner.may_miss_new_names(p).await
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
            confidential: false,
        };
        let root = duet_vfs::ConfineRoot::from(vpath(dir.path()));
        let view = fs.confined(&[root]).expect("LocalFs has such a view");
        assert!(view.open_read(&path).await.is_ok());
        std::fs::write(&file, b"another").unwrap();
        let e = view.open_read(&path).await.err().expect("changed");
        assert_eq!(e.kind(), ErrorKind::Retryable);
    }

    /// The local filesystem, except that opening `at` first runs `before`
    /// and then `after`: what another process may do between a check of
    /// the path and the open, and right after the open.
    #[derive(Clone)]
    struct Meddled {
        inner: Arc<dyn FileSystem>,
        at: VPath,
        before: Arc<dyn Fn() + Send + Sync>,
        after: Arc<dyn Fn() + Send + Sync>,
    }

    #[async_trait]
    impl FileSystem for Meddled {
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
        fn confined(&self, roots: &[ConfineRoot]) -> Option<Arc<dyn FileSystem>> {
            let inner = self.inner.confined(roots)?;
            Some(Arc::new(Meddled {
                inner,
                ..self.clone()
            }))
        }
        fn read_dir(&self, p: &VPath, o: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
            self.inner.read_dir(p, o)
        }
        async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
            self.inner.stat(p, follow).await
        }
        async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
            self.inner.volume_stats(p).await
        }
        async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
            assert_eq!(p, &self.at);
            (self.before)();
            let r = self.inner.open_read(p).await;
            (self.after)();
            r
        }
        async fn open_regular(&self, p: &VPath) -> Result<Option<Box<dyn AsyncReadSeek>>> {
            assert_eq!(p, &self.at);
            (self.before)();
            let r = self.inner.open_regular(p).await;
            (self.after)();
            r
        }
        async fn open_regular_with_metadata(
            &self,
            p: &VPath,
        ) -> Result<Option<(Box<dyn AsyncReadSeek>, Metadata)>> {
            assert_eq!(p, &self.at);
            (self.before)();
            let r = self.inner.open_regular_with_metadata(p).await;
            (self.after)();
            r
        }
        async fn open_write(&self, _: &VPath, _: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
            unreachable!()
        }
        async fn create_dir(&self, _: &VPath, _: Option<Mode>) -> Result<()> {
            unreachable!()
        }
        async fn remove(&self, _: &VPath, _: RemoveKind) -> Result<()> {
            unreachable!()
        }
        async fn rename(&self, _: &VPath, _: &VPath, _: RenameFlags) -> Result<()> {
            unreachable!()
        }
        async fn link(&self, _: &VPath, _: &VPath) -> Result<()> {
            unreachable!()
        }
        async fn symlink(&self, _: &str, _: &VPath) -> Result<()> {
            unreachable!()
        }
        async fn set_meta(&self, _: &VPath, _: &MetaPatch) -> Result<()> {
            unreachable!()
        }
        fn watch(&self, _: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
            unreachable!()
        }
        async fn server_side_copy(
            &self,
            _: &VPath,
            _: &VPath,
            _: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> Result<CopyOutcome> {
            unreachable!()
        }
    }

    /// Nor is one parsed that was only there while it was opened: its table
    /// of contents would be taken for the other file's.
    #[tokio::test]
    async fn a_container_that_was_there_for_a_moment_is_not_parsed() {
        use duet_vfs::TypedProvider;
        let archive = |name: &str| {
            let fields = format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n", 0, 0, 0, 644, 2);
            [b"!<arch>\n", fields.as_bytes(), b"hi"].concat()
        };
        for swapped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let [folder, other, away] = ["folder", "other", "away"].map(|n| dir.path().join(n));
            for (at, name) in [(&folder, "a/"), (&other, "b/")] {
                std::fs::create_dir(at).unwrap();
                std::fs::write(at.join("x.a"), archive(name)).unwrap();
            }
            let exchange = move |to: &std::path::Path, from: &std::path::Path| {
                if swapped {
                    std::fs::rename(&folder, to).unwrap();
                    std::fs::rename(from, &folder).unwrap();
                }
            };
            let exchange = Arc::new(exchange);
            let back = exchange.clone();
            let (other2, away2) = (other.clone(), away.clone());
            let path = dir.path().join("folder/x.a");
            let path = VPath::local(duet_types::UnixPathBuf::new(path.to_str().unwrap()).unwrap());
            let size = std::fs::metadata(other.join("x.a")).unwrap().len();
            let src = MountSource {
                id: duet_types::MountId::Nested {
                    scheme: duet_types::Scheme::new("ar").unwrap(),
                    parent: Arc::new(path.clone()),
                },
                fs: Arc::new(Meddled {
                    inner: Arc::new(duet_vfs::LocalFs),
                    at: path.clone(),
                    before: Arc::new(move || exchange(&away, &other)),
                    after: Arc::new(move || back(&other2, &away2)),
                }),
                path,
                size,
                spilled: false,
                confidential: false,
                options: Default::default(),
            };
            let limits = crate::ArchiveLimits::DEFAULT;
            let provider = crate::ArchiveProvider::new(crate::ar::ArFormat, limits);
            let opened = TypedProvider::open_index(&provider, &src).await;
            if swapped {
                assert_eq!(opened.unwrap_err().kind(), ErrorKind::Retryable);
            } else {
                assert_eq!(opened.unwrap().member_count(), 1);
            }
        }
    }

    /// A container replaced, or rewritten with its size and modification
    /// time kept, between the check and the open is never handed out; nor
    /// is another file that was only there while it was opened.
    #[tokio::test]
    async fn a_container_swapped_between_the_check_and_the_open_is_refused() {
        use std::os::unix::fs::MetadataExt;
        let ctime = |p: &std::path::Path| {
            let m = std::fs::metadata(p).unwrap();
            (m.ctime(), m.ctime_nsec())
        };
        for how in [
            "renamed over",
            "rewritten",
            "there and back",
            "its folder there and back",
            "nothing",
        ] {
            for confined in [false, true] {
                for regular in [false, true] {
                    // By its path alone that cannot be seen; no format
                    // opens its container that way.
                    if how == "its folder there and back" && !regular {
                        continue;
                    }
                    let what = format!("{how}, confined {confined}, regular {regular}");
                    let dir = tempfile::tempdir().unwrap();
                    let folder = dir.path().join("folder");
                    std::fs::create_dir(&folder).unwrap();
                    let file = folder.join("a.tar");
                    let (other, away) = (dir.path().join("other"), dir.path().join("away"));
                    std::fs::write(&file, b"one").unwrap();
                    let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
                    let evil = |p: &std::path::Path| {
                        std::fs::write(p, b"two").unwrap();
                        let f = std::fs::File::options().write(true).open(p).unwrap();
                        f.set_modified(mtime).unwrap();
                    };
                    evil(&other);
                    let before: Arc<dyn Fn() + Send + Sync> = match how {
                        "renamed over" => {
                            let (file, other) = (file.clone(), other.clone());
                            Arc::new(move || std::fs::rename(&other, &file).unwrap())
                        }
                        "rewritten" => {
                            let file = file.clone();
                            Arc::new(move || {
                                let old = ctime(&file);
                                while ctime(&file) == old {
                                    std::fs::write(&file, b"two").unwrap();
                                    let f = std::fs::File::options().write(true).open(&file);
                                    f.unwrap().set_modified(mtime).unwrap();
                                }
                            })
                        }
                        "there and back" => {
                            let (file, other, away) = (file.clone(), other.clone(), away.clone());
                            Arc::new(move || {
                                std::fs::rename(&file, &away).unwrap();
                                std::fs::rename(&other, &file).unwrap();
                            })
                        }
                        "its folder there and back" => {
                            let (folder, away) = (folder.clone(), away.clone());
                            let other = other.clone();
                            Arc::new(move || {
                                std::fs::rename(&folder, &away).unwrap();
                                std::fs::create_dir(&folder).unwrap();
                                std::fs::rename(&other, folder.join("a.tar")).unwrap();
                            })
                        }
                        _ => Arc::new(|| {}),
                    };
                    let after: Arc<dyn Fn() + Send + Sync> = if how == "there and back" {
                        let (file, away) = (file.clone(), away.clone());
                        let old = ctime(&file);
                        Arc::new(move || {
                            std::fs::rename(&away, &file).unwrap();
                            // Until the kernel's clock shows it.
                            while ctime(&file) == old {
                                std::fs::rename(&file, &away).unwrap();
                                std::fs::rename(&away, &file).unwrap();
                            }
                        })
                    } else if how == "its folder there and back" {
                        let (folder, away) = (folder.clone(), away.clone());
                        Arc::new(move || {
                            std::fs::remove_dir_all(&folder).unwrap();
                            std::fs::rename(&away, &folder).unwrap();
                        })
                    } else {
                        Arc::new(|| {})
                    };
                    let vpath = |p: &std::path::Path| {
                        VPath::local(duet_types::UnixPathBuf::new(p.to_str().unwrap()).unwrap())
                    };
                    let path = vpath(&file);
                    let inner: Arc<dyn FileSystem> = Arc::new(Meddled {
                        inner: Arc::new(duet_vfs::LocalFs),
                        at: path.clone(),
                        before,
                        after,
                    });
                    let identity = ContainerIdentity::of(&inner.stat(&path, true).await.unwrap());
                    let fs: Arc<dyn FileSystem> = Arc::new(VerifyingFs {
                        inner,
                        path: path.clone(),
                        identity,
                        shown: path.clone(),
                        confidential: false,
                    });
                    let fs = if confined {
                        fs.confined(&[vpath(dir.path()).into()]).unwrap()
                    } else {
                        fs
                    };
                    let opened = if regular {
                        fs.open_regular(&path).await.map(|r| r.is_some())
                    } else {
                        fs.open_read(&path).await.map(|_| true)
                    };
                    if how == "nothing" {
                        assert!(opened.unwrap(), "{what}");
                    } else {
                        let e = opened.expect_err(&what);
                        assert_eq!(e.kind(), ErrorKind::Retryable, "{what}: {e}");
                        assert_eq!(e.path(), Some(&path), "{what}");
                    }
                }
            }
        }
    }
}
