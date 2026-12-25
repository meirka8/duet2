// SPDX-License-Identifier: MIT
//! `ArchiveFs` — the read-only `FileSystem` every archive format is served
//! through (T-6.1.2, FR-VFS-02/06).
//!
//! # Capability profile
//!
//! An archive mount claims `CHEAP_STAT` (the index is in memory) plus what
//! the format says its member streams can do given the container's
//! filesystem (`RANDOM_READ`, `CHEAP_SEEK`). It claims nothing that writes:
//! no `RANDOM_WRITE`, `RENAME`, `ATOMIC_REPLACE`, `HARDLINK`, `SYMLINK`
//! (which means "can create one"), `PERMISSIONS`, `TIMESTAMPS`, `XATTR`,
//! `WATCH`. Every mutation is refused with `Fatal` ("read-only archive")
//! after the path is checked, so a missing path is still `NotFound`. An
//! empty `set_meta` patch is the documented no-op. Writing into archives
//! arrives with `STAGED_COMMIT` (T-6.1.10).

use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, EntryKind, ErrorKind, MetaPatch, Metadata, Result, VPath, VfsError};
use duet_vfs::mount::MountSource;
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    Mode, RemoveKind, RenameFlags, VolumeStats, WriteOpts,
};
use futures_core::stream::BoxStream;

use crate::format::{ArchiveFormat, in_archive};
use crate::index::{ArchiveIndex, NodeId};
use crate::solid::budget::IndexCharge;

/// The only capabilities an archive mount may claim besides `CHEAP_STAT`.
const READ_CAPS: Caps = Caps::RANDOM_READ.union(Caps::CHEAP_SEEK);

/// Entries per `read_dir` chunk.
const CHUNK: usize = 1024;

/// One mounted archive.
pub struct ArchiveFs<F: ArchiveFormat> {
    format: Arc<F>,
    src: MountSource,
    index: Arc<ArchiveIndex<F::Locator>>,
    state: F::MountState,
    parent_caps: Caps,
    caps: Caps,
    /// The program's memory the index takes, given back with the mount
    /// (after the index, so the last field).
    _charge: IndexCharge,
}

impl<F: ArchiveFormat> ArchiveFs<F> {
    pub(crate) fn new(
        format: Arc<F>,
        src: MountSource,
        index: Arc<ArchiveIndex<F::Locator>>,
        state: F::MountState,
        charge: IndexCharge,
    ) -> Self {
        let parent = src.fs.caps_for(&src.path);
        let caps = Caps::CHEAP_STAT | (format.member_caps(parent) & READ_CAPS);
        ArchiveFs {
            format,
            src,
            index,
            state,
            parent_caps: parent,
            caps,
            _charge: charge,
        }
    }

    pub fn index(&self) -> &ArchiveIndex<F::Locator> {
        &self.index
    }

    fn err(&self, kind: ErrorKind, msg: impl Into<String>, p: &VPath) -> Box<VfsError> {
        Box::new(VfsError::new(kind, msg).with_path(p.clone()))
    }

    fn lookup(&self, p: &VPath, follow: bool) -> Result<NodeId> {
        self.index
            .lookup(p.inner(), follow)
            .map_err(|e| self.err(e.kind(), e.message(), p))
    }

    fn read_only(&self, p: &VPath) -> Box<VfsError> {
        self.err(
            ErrorKind::Fatal,
            format!(
                "the {} is read-only (no write capability)",
                self.format.describe()
            ),
            p,
        )
    }

    /// A mutation on an existing path: `NotFound` if it is missing, else
    /// refused.
    fn refuse_existing(&self, p: &VPath) -> Result<()> {
        self.lookup(p, false)?;
        Err(self.read_only(p))
    }

    fn entry_metadata(&self, id: NodeId, follow: bool) -> Metadata {
        if follow && let Ok(target) = self.index.follow_link(id) {
            // A dangling link stays a link, as an `lstat` fallback does.
            return self.index.metadata(target);
        }
        self.index.metadata(id)
    }
}

#[async_trait]
impl<F: ArchiveFormat> FileSystem for ArchiveFs<F> {
    fn scheme(&self) -> &'static str {
        self.format.scheme()
    }

    fn caps(&self) -> Caps {
        self.caps
    }

    fn caps_for(&self, p: &VPath) -> Caps {
        // A file member answers for its own stream (a zip mixes stored and
        // deflated members); everything else for the mount. One index
        // lookup per call: cache it if the copy engine starts asking per
        // file.
        match self
            .index
            .lookup(p.inner(), true)
            .ok()
            .and_then(|id| self.index.file(id))
        {
            Some(member) => {
                Caps::CHEAP_STAT
                    | (self.format.member_caps_for(self.parent_caps, member.data) & READ_CAPS)
            }
            None => self.caps,
        }
    }

    fn content_traits(&self, p: &VPath) -> duet_vfs::ContentTraits {
        let path = p.inner();
        let target = match self.index.lookup(path, true) {
            Ok(id) => Some(id),
            // A link that leads nowhere has nothing to read.
            Err(_) if self.index.lookup(path, false).is_ok() => None,
            Err(_) => return duet_vfs::ContentTraits::UNKNOWN,
        };
        let encrypted = target
            .and_then(|id| self.index.file(id))
            .is_some_and(|member| self.format.is_encrypted(member.data));
        duet_vfs::ContentTraits {
            checked_at_end: encrypted,
            confidential: encrypted || self.index.is_confidential() || self.src.confidential,
            encrypted,
            foreign_metadata: true,
        }
    }

    fn read_locality(&self, p: &VPath) -> Option<u64> {
        let id = self.index.lookup(p.inner(), true).ok()?;
        self.format.locality(self.index.file(id)?.data)
    }

    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        let listing = (|| {
            let dir = self.lookup(p, true)?;
            let mut children = self
                .index
                .children(dir)
                .ok_or_else(|| self.err(ErrorKind::Conflict, "not a directory", p))?;
            // Made as they are asked for: a folder can have a million.
            Ok(std::iter::from_fn(move || {
                let entry = |(name, id)| {
                    let meta = if opts.follow_symlinks {
                        self.entry_metadata(id, true)
                    } else {
                        self.index.metadata(id)
                    };
                    DirEntry::new(name, meta)
                };
                let chunk: Vec<_> = children.by_ref().take(CHUNK).map(entry).collect();
                (!chunk.is_empty()).then_some(Ok(chunk))
            }))
        })();
        match listing {
            Ok(chunks) => Box::pin(futures_util::stream::iter(chunks)),
            Err(e) => Box::pin(futures_util::stream::iter([Err(e)])),
        }
    }

    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        let id = self.lookup(p, follow)?;
        Ok(self.index.metadata(id))
    }

    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        self.lookup(p, false)?;
        Err(self.err(ErrorKind::Fatal, "an archive has no volume to report on", p))
    }

    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        let id = self.lookup(p, true)?;
        match self.index.file(id) {
            Some(member) => self
                .format
                .open_member(&self.src, &self.state, member)
                .await
                .map_err(|e| in_archive(self.format.describe(), p, e)),
            None if self.index.kind(id) == EntryKind::Directory => {
                Err(self.err(ErrorKind::Conflict, "is a directory", p))
            }
            None => Err(self.err(
                ErrorKind::Fatal,
                "this archive member has no contents to read (a device, FIFO or socket)",
                p,
            )),
        }
    }

    async fn open_write(&self, p: &VPath, _o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        Err(self.read_only(p))
    }

    async fn create_dir(&self, p: &VPath, _mode: Option<Mode>) -> Result<()> {
        Err(self.read_only(p))
    }

    async fn remove(&self, p: &VPath, _kind: RemoveKind) -> Result<()> {
        self.refuse_existing(p)
    }

    async fn rename(&self, from: &VPath, _to: &VPath, _flags: RenameFlags) -> Result<()> {
        self.refuse_existing(from)
    }

    async fn link(&self, source: &VPath, _dest: &VPath) -> Result<()> {
        self.refuse_existing(source)
    }

    async fn symlink(&self, _target: &str, link_path: &VPath) -> Result<()> {
        Err(self.read_only(link_path))
    }

    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        self.lookup(p, false)?;
        if m.is_empty() {
            return Ok(());
        }
        Err(self.read_only(p))
    }

    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        Err(self.err(
            ErrorKind::Fatal,
            "watching is not supported (Caps::WATCH absent)",
            p,
        ))
    }

    async fn server_side_copy(
        &self,
        _from: &VPath,
        _to: &VPath,
        _on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        Ok(CopyOutcome::Unsupported)
    }
}
