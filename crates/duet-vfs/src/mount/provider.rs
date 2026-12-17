//! `MountProvider` — how a container format (zip, tar, 7z, ...; later a
//! plugin packer, T-8.1.5) turns a file in one filesystem into a nested
//! filesystem of its own.

use std::any::Any;
use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, MountId, Result, VPath};

use crate::FileSystem;

/// The parsed table of contents of a container: whatever a provider builds
/// by reading the archive's directory (a zip's central directory, a tar's
/// seek index). Opaque to the mount table, which keeps the most recently
/// torn-down ones in a small LRU (`MountTableConfig::index_cache`) so that
/// leaving an archive and entering it again does not parse it again. A
/// provider gets its own value back in [`MountProvider::instantiate`] and
/// downcasts it with [`Arc::downcast`].
///
/// An index outlives its mount, so it must be plain data: it must not hold
/// the source filesystem, an open reader or anything else the teardown is
/// meant to release.
pub type ParsedIndex = Arc<dyn Any + Send + Sync>;

/// Where the bytes of a container live when a provider is asked to mount
/// it.
#[derive(Clone)]
pub struct MountSource {
    /// The nested mount being created (`zip:file:///home/u/a.zip!/`'s
    /// mount). Paths the new filesystem is called with carry this id.
    pub id: MountId,
    /// The filesystem that holds the container file: the parent mount's
    /// backend, or the local filesystem when the container was spilled.
    pub fs: Arc<dyn FileSystem>,
    /// The container file inside [`Self::fs`]. Equal to the parent
    /// location in `id` unless [`Self::spilled`].
    pub path: VPath,
    /// The container's size in bytes, as `stat` reported it when the mount
    /// was opened.
    pub size: u64,
    /// `true` when the parent could not seek (`Caps::RANDOM_READ` absent)
    /// and the table copied the container into its spill directory first;
    /// [`Self::fs`]/[`Self::path`] then name that local copy.
    pub spilled: bool,
}

impl std::fmt::Debug for MountSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountSource")
            .field("id", &self.id)
            .field("fs", &self.fs.scheme())
            .field("path", &self.path)
            .field("size", &self.size)
            .field("spilled", &self.spilled)
            .finish()
    }
}

/// A container format that can be opened as a directory.
///
/// Providers register with the mount table by scheme
/// (`MountTable::register_provider`); the table calls them when a path
/// under `<scheme>:<parent>!/...` is first used and owns everything about
/// the result's lifetime: reference counts, teardown, the index cache, the
/// nesting cap, and spilling a parent that cannot seek. A provider only
/// parses and serves.
///
/// Archive formats register from `duet-archive` (ADR-008, Phase 6 B4);
/// the plugin packer (T-8.1.5) registers through the same trait.
#[async_trait]
pub trait MountProvider: Send + Sync {
    /// The scheme of the mounts this provider creates (`"zip"`). Matches
    /// the `scheme()` of the filesystems it instantiates.
    fn scheme(&self) -> &'static str;

    /// What the provider needs from the filesystem holding the container.
    /// When the parent's `caps_for` the container path lacks any of these
    /// and they include `Caps::RANDOM_READ`, the table copies the container
    /// to a local spill file and mounts that instead. The provided default
    /// asks for `RANDOM_READ`, which every directory-at-the-end format
    /// (zip, 7z, iso) needs; a pure stream format (`tar`) may return
    /// `Caps::empty()` and read forward only.
    fn required_parent_caps(&self) -> Caps {
        Caps::RANDOM_READ
    }

    /// Parses the container's table of contents. The expensive step, and
    /// the one whose result the table caches across teardown. Untrusted
    /// input: a provider enforces its own member-count, size and ratio
    /// limits here and fails with `ErrorKind::Fatal` rather than
    /// allocating without bound.
    async fn open_index(&self, src: &MountSource) -> Result<ParsedIndex>;

    /// Builds the filesystem that serves `src` from `index` (fresh from
    /// [`Self::open_index`], or a cached one whose source has not changed
    /// size or modification time since). Should be cheap.
    fn instantiate(&self, src: MountSource, index: ParsedIndex) -> Result<Arc<dyn FileSystem>>;
}
