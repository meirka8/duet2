//! `MountProvider` — how a container format (zip, tar, 7z, ...; later a
//! plugin packer, T-8.1.5) turns a file in one filesystem into a nested
//! filesystem of its own.
//!
//! Formats normally implement [`TypedProvider`], which names its index type;
//! a blanket impl turns it into the object-safe [`MountProvider`] the table
//! stores, doing the one downcast in one place.

use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, MountId, Result, VPath, VfsError};
use zeroize::{Zeroize, Zeroizing};

use crate::FileSystem;

/// The parsed table of contents of a container: whatever a provider builds
/// by reading the archive's directory (a zip's central directory, a tar's
/// seek index). Opaque to the mount table, which keeps the most recently
/// torn-down ones in a small LRU (`MountTableConfig::index_cache`) so that
/// leaving an archive and entering it again does not parse it again.
///
/// An index outlives its mount, so it must be plain data: it must not hold
/// the source filesystem, an open reader, a secret, or anything else the
/// teardown is meant to release.
pub type ParsedIndex = Arc<dyn Any + Send + Sync>;

/// A cooperative cancellation flag for opening a mount. Cloning shares it.
/// Providers check it between steps of a long parse (and a
/// [`super::BlockingSource`] user checks it between reads); the table
/// checks it between spill chunks. A cancelled open fails with
/// `ErrorKind::Retryable`.
#[derive(Clone, Default, Debug)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// `Err(Retryable "cancelled")` once cancelled, for `?` in loops.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Box::new(VfsError::new(
                ErrorKind::Retryable,
                "opening the archive was cancelled",
            )))
        } else {
            Ok(())
        }
    }
}

/// Secret bytes (an archive password), held in a [`Zeroizing`] buffer
/// wiped when dropped. `Debug` does not print them.
///
/// Built so no unwiped copy is left behind: [`Secret::from_slice`] copies
/// into an exactly-sized allocation (no growth, so no reallocation leaves a
/// stale copy), and [`Secret::take`] wipes the caller's `Vec` -- its whole
/// capacity, spare bytes included -- after copying. A provider that
/// derives a key from the secret (PBKDF2/AES key schedules) must hold the
/// derived key in `zeroize::Zeroizing` too.
pub struct Secret {
    bytes: Zeroizing<Box<[u8]>>,
    /// See [`Secret::serial`].
    serial: u64,
}

impl Secret {
    /// Copies `bytes` into a new secret. The caller wipes its own copy.
    pub fn from_slice(bytes: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Secret {
            bytes: Zeroizing::new(Box::from(bytes)),
            serial: NEXT.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Moves the content of `bytes` into a new secret and wipes `bytes`,
    /// including its spare capacity; `bytes` is left empty.
    pub fn take(bytes: &mut Vec<u8>) -> Self {
        let secret = Self::from_slice(bytes);
        bytes.zeroize();
        secret
    }

    pub fn expose(&self) -> &[u8] {
        &self.bytes
    }

    /// Which secret this is: unique per one built, the same for a
    /// [`Self::duplicate`]. Names it in [`SecretSource::reject`] without
    /// the bytes; says nothing about them.
    pub fn serial(&self) -> u64 {
        self.serial
    }

    /// Another copy of the same secret (same [`Self::serial`]), for a
    /// source that hands one out and keeps one.
    pub fn duplicate(&self) -> Secret {
        Secret {
            bytes: Zeroizing::new(Box::from(self.expose())),
            serial: self.serial,
        }
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Supplies secrets for encrypted containers, typically by asking the user
/// (the UI's password dialog) or the session password cache.
#[async_trait]
pub trait SecretSource: Send + Sync {
    /// A secret for `mount`. `attempt` counts from 0; it grows after each
    /// `BadPassword`. `None` means there is no (other) one, or the user
    /// declined: the provider then fails with `ErrorKind::NeedsPassword`,
    /// or `BadPassword` if an earlier attempt was wrong. Providers give up
    /// after a few attempts whatever the source says. Build the result with
    /// [`Secret::take`] from the buffer the password was typed into, so
    /// that buffer is wiped too.
    async fn secret(&self, mount: &MountId, attempt: u32) -> Option<Secret>;

    /// The secret with this [`Secret::serial`] passed `mount`'s quick
    /// check, but the data it decrypted then failed its integrity check:
    /// it is wrong, or the file is damaged. A source that remembers
    /// secrets drops it (and only it), so the next open asks again. Called
    /// from inside a read: must not block.
    fn reject(&self, mount: &MountId, serial: u64) {
        let _ = (mount, serial);
    }

    /// Forgets every remembered secret. Called by the table's shutdown.
    fn clear(&self) {}
}

/// Per-open options: how to get a secret and how to cancel.
#[derive(Clone, Default)]
pub struct MountOptions {
    /// Where an encrypted container's provider gets its password, for as
    /// long as the mount lives. `None`: the table's own source
    /// ([`super::MountTable::set_secret_source`]); without one, encrypted
    /// data fails with `ErrorKind::NeedsPassword`.
    pub secrets: Option<Arc<dyn SecretSource>>,
    /// Cancels the open (parse and spill).
    pub cancel: CancelToken,
    /// Where the provider may keep private scratch files (decompressed
    /// data it caches). Filled in by the mount table from its spill area;
    /// `None` when the table has none (no cache directory), and whatever
    /// the caller put here is replaced.
    pub scratch: Option<super::scratch::ScratchSpace>,
}

impl fmt::Debug for MountOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MountOptions")
            .field("secrets", &self.secrets.is_some())
            .field("cancel", &self.cancel.is_cancelled())
            .field("scratch", &self.scratch.is_some())
            .finish()
    }
}

/// Where the bytes of a container live when a provider is asked to mount
/// it, and the options of this open.
#[derive(Clone)]
pub struct MountSource {
    /// The nested mount being created (`zip:file:///home/u/a.zip!/`'s
    /// mount), canonical. Paths the new filesystem is called with carry
    /// this id.
    pub id: MountId,
    /// The filesystem that holds the container file: the parent mount's
    /// backend, or the local filesystem when the container was spilled.
    pub fs: Arc<dyn FileSystem>,
    /// The container file inside [`Self::fs`].
    pub path: VPath,
    /// The container's size in bytes, as `stat` reported it when the mount
    /// was opened.
    pub size: u64,
    /// `true` when the parent could not seek cheaply and the table copied
    /// the container into its spill directory first; [`Self::fs`] and
    /// [`Self::path`] then name that local copy.
    pub spilled: bool,
    /// The container is encrypted content, or is inside an archive that is
    /// (`ContentTraits::confidential`); so is everything in it.
    pub confidential: bool,
    /// Secrets and cancellation for this open.
    pub options: MountOptions,
}

impl fmt::Debug for MountSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MountSource")
            .field("id", &self.id)
            .field("fs", &self.fs.scheme())
            .field("path", &self.path)
            .field("size", &self.size)
            .field("spilled", &self.spilled)
            .field("confidential", &self.confidential)
            .field("options", &self.options)
            .finish()
    }
}

/// A container format that can be opened as a directory, as the mount
/// table stores it. Implement [`TypedProvider`] instead; this trait is its
/// object-safe face.
///
/// The table owns everything about a mount's lifetime: reference counts,
/// teardown, the index cache, the nesting cap, and spilling a parent that
/// cannot seek. A provider only parses and serves.
///
/// Archive formats register from `duet-archive` (ADR-008, Phase 6 B4); the
/// plugin packer (T-8.1.5) registers through the same trait. Schemes must
/// be valid URI schemes (a letter first): the 7z provider is `sevenz`.
#[async_trait]
pub trait MountProvider: Send + Sync {
    /// The scheme of the mounts this provider creates (`"zip"`).
    fn scheme(&self) -> &'static str;

    /// See [`TypedProvider::required_parent_caps`].
    fn required_parent_caps(&self) -> Caps;

    /// Parses the container's table of contents.
    async fn open_index(&self, src: &MountSource) -> Result<ParsedIndex>;

    /// Whether `index` is one this provider produces (a cached index from a
    /// provider since replaced is not).
    fn accepts_index(&self, index: &ParsedIndex) -> bool;

    /// See [`TypedProvider::revalidate`].
    async fn revalidate(&self, src: &MountSource, index: &ParsedIndex) -> Result<bool>;

    /// Builds the filesystem that serves `src` from `index`.
    fn instantiate(&self, src: MountSource, index: ParsedIndex) -> Result<Arc<dyn FileSystem>>;
}

/// A container format, with its index type named.
#[async_trait]
pub trait TypedProvider: Send + Sync {
    /// The parsed table of contents. Plain data (see [`ParsedIndex`]).
    type Index: Send + Sync + 'static;

    /// The scheme of the mounts this provider creates (`"zip"`, `"sevenz"`).
    /// Matches the `scheme()` of the filesystems it instantiates.
    fn scheme(&self) -> &'static str;

    /// What the provider needs from the filesystem holding the container.
    /// `RANDOM_READ`/`CHEAP_SEEK` the parent lacks are made up for by a
    /// local spill copy; any other missing capability makes the open fail
    /// with `Fatal`. The default asks for `RANDOM_READ | CHEAP_SEEK`, which
    /// every directory-at-the-end format (zip, 7z, iso) needs; a stream
    /// format (`tar`) returns `Caps::empty()` and reads forward only.
    fn required_parent_caps(&self) -> Caps {
        Caps::RANDOM_READ | Caps::CHEAP_SEEK
    }

    /// Parses the container's table of contents: the expensive step, whose
    /// result the table caches across teardown. Untrusted input: enforce
    /// member-count, size and ratio limits here and fail with `Fatal`
    /// rather than allocating without bound. Honour
    /// `src.options.cancel`. An encrypted container asks
    /// `src.options.secrets` and fails with `NeedsPassword` /
    /// `BadPassword`.
    async fn open_index(&self, src: &MountSource) -> Result<Arc<Self::Index>>;

    /// A cheap re-check before a cached index is reused for an unchanged
    /// (same size, mtime, device and inode) container: re-read an anchor
    /// such as a zip's end-of-central-directory record and compare.
    /// `Ok(false)` makes the table parse again. The default trusts the
    /// fingerprint.
    async fn revalidate(&self, src: &MountSource, index: &Arc<Self::Index>) -> Result<bool> {
        let _ = (src, index);
        Ok(true)
    }

    /// Builds the filesystem serving `src` from `index`. Should be cheap.
    fn instantiate(&self, src: MountSource, index: Arc<Self::Index>)
    -> Result<Arc<dyn FileSystem>>;
}

fn foreign_index(scheme: &str) -> Box<VfsError> {
    Box::new(VfsError::new(
        ErrorKind::Fatal,
        format!("'{scheme}:' provider was handed an index it did not produce"),
    ))
}

#[async_trait]
impl<T: TypedProvider> MountProvider for T {
    fn scheme(&self) -> &'static str {
        TypedProvider::scheme(self)
    }

    fn required_parent_caps(&self) -> Caps {
        TypedProvider::required_parent_caps(self)
    }

    async fn open_index(&self, src: &MountSource) -> Result<ParsedIndex> {
        let index = TypedProvider::open_index(self, src).await?;
        Ok(index as ParsedIndex)
    }

    fn accepts_index(&self, index: &ParsedIndex) -> bool {
        index.is::<T::Index>()
    }

    async fn revalidate(&self, src: &MountSource, index: &ParsedIndex) -> Result<bool> {
        match index.clone().downcast::<T::Index>() {
            Ok(typed) => TypedProvider::revalidate(self, src, &typed).await,
            Err(_) => Ok(false),
        }
    }

    fn instantiate(&self, src: MountSource, index: ParsedIndex) -> Result<Arc<dyn FileSystem>> {
        let typed = index
            .downcast::<T::Index>()
            .map_err(|_| foreign_index(TypedProvider::scheme(self)))?;
        TypedProvider::instantiate(self, src, typed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_wipes_the_source_including_spare_capacity() {
        let mut typed = Vec::with_capacity(64);
        typed.extend_from_slice(b"hunter2");
        let cap = typed.capacity();
        let secret = Secret::take(&mut typed);
        assert_eq!(secret.expose(), b"hunter2");
        assert!(typed.is_empty());
        assert_eq!(typed.capacity(), cap, "wiped in place, not reallocated");
        let spare = typed.spare_capacity_mut();
        // SAFETY: `zeroize` wrote zeros over the whole capacity, so every
        // byte of the spare capacity is initialised.
        let spare: &[u8] =
            unsafe { std::slice::from_raw_parts(spare.as_ptr().cast::<u8>(), spare.len()) };
        assert!(spare.iter().all(|&b| b == 0), "old bytes left behind");
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
    }
}
