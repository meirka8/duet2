// SPDX-License-Identifier: MIT
//! `ArchiveFormat` — what one format implements — and `ArchiveProvider`,
//! which turns any format into the mount table's `TypedProvider`.
//!
//! A format only parses (headers into [`IndexBuilder`] calls) and opens
//! member streams. Everything else is the framework's: the sanitiser and
//! limits (in the builder), the tree, lookup and symlink resolution, the
//! read-only [`FileSystem`](duet_vfs::FileSystem) ([`crate::ArchiveFs`]),
//! and registration with the mount table.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, Result, VPath, VfsError};
use duet_vfs::mount::{BlockingSource, MountSource, ctime_drifts};
use duet_vfs::{AsyncReadSeek, FileSystem, TypedProvider};

use crate::container::{ContainerIdentity, VerifyingFs};
use crate::fs::ArchiveFs;
use crate::index::{ArchiveIndex, FileMember, IndexBuilder};
use crate::limits::ArchiveLimits;
use crate::member::NameOptions;

/// How sure a format is that some bytes are its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Probe {
    No,
    /// Only the file name's extension matches.
    Extension,
    /// The magic bytes match.
    Magic,
    /// The magic bytes match and the format is a specialisation of a more
    /// general one with the same magic (a `.deb` is an `ar` archive): it
    /// wins over the general format.
    Specific,
}

/// How a format reads its headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseMode {
    /// [`ArchiveFormat::parse`], on the async reader.
    Async,
    /// [`ArchiveFormat::parse_blocking`], on the runtime's blocking pool
    /// over a synchronous `Read + Seek` ([`BlockingSource`]): for formats
    /// built on blocking codec libraries (zip, 7z).
    Blocking,
}

fn no_parser(scheme: &str, which: &str) -> Box<VfsError> {
    Box::new(VfsError::new(
        ErrorKind::Fatal,
        format!("the '{scheme}:' format has no {which} parser (ArchiveFormat::parse_mode)"),
    ))
}

/// One archive format.
#[async_trait]
pub trait ArchiveFormat: Send + Sync + 'static {
    /// Where a file member's bytes are (an offset, a block number).
    type Locator: Clone + Send + Sync + fmt::Debug + 'static;

    /// Per-mount state kept by the mounted filesystem and handed to every
    /// [`Self::open_member`]: a solid 7z or `tar.gz` decoder that persists
    /// between members, so reading them in order is not O(n²). Built by
    /// [`Self::mount_state`]; `()` for formats that need none. Unlike the
    /// index it is not cached across teardown, so it may hold readers.
    ///
    /// **It is shared by concurrent `open_member` calls** (hence `Send +
    /// Sync`): a shared decoder must sit behind `Arc<Mutex<…>>`, and a
    /// stream must check the decoder is positioned at *its* member before
    /// reading (or take a decoder of its own), or two concurrent reads can
    /// return one member's bytes as another's. The first solid-format PR
    /// must include a concurrent-read test.
    type MountState: Default + Send + Sync + 'static;

    /// The mount scheme (`"ar"`); a valid URI scheme, unique per format.
    fn scheme(&self) -> &'static str;

    /// A human name for messages ("ar archive").
    fn describe(&self) -> &'static str;

    /// How many leading bytes [`Self::probe`] needs.
    fn probe_len(&self) -> usize;

    /// Whether `head` (the first [`Self::probe_len`] bytes, fewer for a
    /// shorter file) and the file name look like this format.
    fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe;

    /// How member names are encoded and separated.
    fn name_options(&self) -> NameOptions {
        NameOptions::UNIX
    }

    /// What the format needs from the container's filesystem (see
    /// `TypedProvider::required_parent_caps`).
    fn required_parent_caps(&self) -> Caps {
        Caps::RANDOM_READ | Caps::CHEAP_SEEK
    }

    /// Which of [`Self::parse`] / [`Self::parse_blocking`] the format
    /// implements.
    fn parse_mode(&self) -> ParseMode {
        ParseMode::Async
    }

    /// Reads the container's headers into `out`. Untrusted input: read
    /// nothing a header asks for without bounding it by the container size
    /// or `out.limits()`, and fail with `Fatal` on corruption. Check
    /// `src.options.cancel` between members.
    async fn parse(&self, src: &MountSource, out: &mut IndexBuilder<Self::Locator>) -> Result<()> {
        let _ = (src, out);
        Err(no_parser(self.scheme(), "async"))
    }

    /// [`Self::parse`] for [`ParseMode::Blocking`] formats: runs on the
    /// blocking pool, reading `input` (the container) synchronously. The
    /// same rules apply; `input` fails every read once the open is
    /// cancelled. Map `io::Error`s with [`BlockingSource::io_error`].
    fn parse_blocking(
        &self,
        src: &MountSource,
        input: &mut BlockingSource,
        out: &mut IndexBuilder<Self::Locator>,
    ) -> Result<()> {
        let _ = (src, input, out);
        Err(no_parser(self.scheme(), "blocking"))
    }

    /// Memory `index` holds through its locators beyond their own size:
    /// tables they point to, counting a shared one once.
    fn locator_bytes(&self, index: &ArchiveIndex<Self::Locator>) -> u64 {
        let _ = index;
        0
    }

    /// The state a new mount of `index` starts with (see
    /// [`Self::MountState`]). Runs when the mount is created, on the open
    /// path: no I/O here; build decoders lazily in `open_member`.
    fn mount_state(
        &self,
        src: &MountSource,
        index: &ArchiveIndex<Self::Locator>,
    ) -> Result<Self::MountState> {
        let _ = (src, index);
        Ok(Self::MountState::default())
    }

    /// A cheap re-check of a cached index for an unchanged container.
    async fn revalidate(&self, src: &MountSource) -> Result<bool> {
        let _ = src;
        Ok(true)
    }

    /// The read capabilities of member streams, given the container
    /// filesystem's caps: `RANDOM_READ` if they seek, `CHEAP_SEEK` if a
    /// seek costs no re-decompression.
    /// This is what the mount claims as a whole (`caps()`): what every
    /// member stream can do.
    fn member_caps(&self, parent: Caps) -> Caps;

    /// The read capabilities of one member's stream, for formats that mix
    /// storage methods (a zip with stored and deflated members). Defaults
    /// to [`Self::member_caps`].
    fn member_caps_for(&self, parent: Caps, data: &Self::Locator) -> Caps {
        let _ = data;
        self.member_caps(parent)
    }

    /// Whether a member is stored encrypted. Its stream then only vouches
    /// for what it returned when it was read to its end
    /// (`duet_vfs::ContentTraits`). No default: an encrypted member taken
    /// for a plain one is parsed unchecked and its copies are kept.
    fn is_encrypted(&self, data: &Self::Locator) -> bool;

    /// A stream of one file member's bytes, exactly `member.size` long.
    async fn open_member(
        &self,
        src: &MountSource,
        state: &Self::MountState,
        member: FileMember<'_, Self::Locator>,
    ) -> Result<Box<dyn AsyncReadSeek>>;

    /// A read-order key for a member (its offset in the container).
    fn locality(&self, data: &Self::Locator) -> Option<u64> {
        let _ = data;
        None
    }
}

/// A format as the mount table's provider.
pub struct ArchiveProvider<F: ArchiveFormat> {
    format: Arc<F>,
    limits: ArchiveLimits,
}

impl<F: ArchiveFormat> ArchiveProvider<F> {
    pub fn new(format: F, limits: ArchiveLimits) -> Self {
        ArchiveProvider {
            format: Arc::new(format),
            limits,
        }
    }

    pub fn format(&self) -> &F {
        &self.format
    }
}

/// The container as the user knows it: the nested mount's parent path,
/// not the spill copy [`MountSource::path`] names when the container was
/// spilled.
pub(crate) fn user_path(src: &MountSource) -> VPath {
    src.id.parent().cloned().unwrap_or_else(|| src.path.clone())
}

/// Prefixes a format's error with what was being opened, and names `path`
/// (the container, or the member being read).
pub(crate) fn in_archive(describe: &str, path: &VPath, e: Box<VfsError>) -> Box<VfsError> {
    if matches!(
        e.kind(),
        ErrorKind::NeedsPassword | ErrorKind::BadPassword | ErrorKind::Retryable
    ) {
        // Kept as they are (the UI reacts to the kind), with the path the
        // user opened added when the format did not name one.
        if e.path().is_some() {
            return e;
        }
        return Box::new((*e).with_path(path.clone()));
    }
    let path = path.clone();
    let kind = e.kind();
    let message = format!("{describe}: {}", e.message());
    Box::new(VfsError::new(kind, message).with_path(path).with_source(*e))
}

#[async_trait]
impl<F: ArchiveFormat> TypedProvider for ArchiveProvider<F> {
    type Index = ArchiveIndex<F::Locator>;

    fn scheme(&self) -> &'static str {
        self.format.scheme()
    }

    fn required_parent_caps(&self) -> Caps {
        self.format.required_parent_caps()
    }

    async fn open_index(&self, src: &MountSource) -> Result<Arc<Self::Index>> {
        src.options.cancel.check()?;
        let describe = self.format.describe();
        let shown = user_path(src);
        // What member reads will check the container against. Taken before
        // parsing: a change during the parse is a change after it too. A
        // spill copy is private and never rewritten.
        let mut drifts = false;
        let mut identity = None;
        let mut checked = src.clone();
        if !src.spilled {
            let meta = src.fs.stat(&src.path, true).await?;
            drifts = ctime_drifts(src.fs.as_ref(), &src.path, &meta).await?;
            let found = ContainerIdentity::of(&meta);
            identity = Some(found);
            checked.fs = Arc::new(VerifyingFs {
                inner: src.fs.clone(),
                path: src.path.clone(),
                identity: ContainerIdentity {
                    changed: found.changed.filter(|_| !drifts),
                    ..found
                },
                shown: shown.clone(),
                confidential: src.confidential,
            });
        }
        let src = &checked;
        let mut builder = IndexBuilder::new(self.limits, self.format.name_options(), src.size)
            .for_background(src.options.background);
        if src.confidential {
            builder.mark_confidential();
        }
        match self.format.parse_mode() {
            ParseMode::Async => self
                .format
                .parse(src, &mut builder)
                .await
                .map_err(|e| in_archive(describe, &shown, e))?,
            ParseMode::Blocking => {
                let format = self.format.clone();
                let owned = src.clone();
                builder = BlockingSource::run(src, move |input| {
                    format.parse_blocking(&owned, input, &mut builder)?;
                    Ok(builder)
                })
                .await
                .map_err(|e| in_archive(describe, &shown, e))?;
            }
        }
        let mut index = builder
            .finish()
            .map_err(|e| in_archive(describe, &shown, e))?;
        if drifts && let Some(identity) = &mut identity {
            // Still? (See `ctime_drifts`.)
            let now = src.fs.stat(&src.path, true).await?;
            if ctime_drifts(src.fs.as_ref(), &src.path, &now).await? {
                identity.changed = None;
            }
        }
        index.set_container(identity);
        index
            .measured(self.format.locator_bytes(&index))
            .map_err(|e| in_archive(describe, &shown, e))?;
        Ok(Arc::new(index))
    }

    async fn revalidate(&self, src: &MountSource, _index: &Arc<Self::Index>) -> Result<bool> {
        self.format.revalidate(src).await
    }

    fn hidden_members(&self, index: &Self::Index) -> u64 {
        index.rejected_total()
    }

    fn index_bytes(&self, index: &Self::Index) -> u64 {
        index.bytes()
    }

    fn index_confidential(&self, index: &Self::Index) -> bool {
        index.is_confidential()
    }

    fn instantiate(
        &self,
        mut src: MountSource,
        index: Arc<Self::Index>,
    ) -> Result<Arc<dyn FileSystem>> {
        // Every format reopens the container through `src.fs` for member
        // reads: wrapped, each reopen checks it is still the indexed file.
        if let (false, Some(identity)) = (src.spilled, index.container()) {
            src.fs = Arc::new(VerifyingFs {
                inner: src.fs.clone(),
                path: src.path.clone(),
                identity,
                shown: user_path(&src),
                confidential: src.confidential,
            });
        }
        let charge = index
            .mount_charge()
            .map_err(|e| in_archive(self.format.describe(), &user_path(&src), e))?;
        let state = self
            .format
            .mount_state(&src, &index)
            .map_err(|e| in_archive(self.format.describe(), &user_path(&src), e))?;
        Ok(Arc::new(ArchiveFs::new(
            self.format.clone(),
            src,
            index,
            state,
            charge,
        )))
    }
}

#[cfg(all(test, feature = "sevenz"))]
mod tests {
    use duet_types::{MountId, Scheme, UnixPathBuf};
    use duet_vfs::memfs::MemFs;
    use duet_vfs::mount::MountOptions;

    use super::*;

    /// What a mount of an empty archive takes its memory from: its list
    /// (as read, and when it comes from the cache), and its decoders.
    async fn budgets<F: ArchiveFormat + Clone>(
        format: F,
        archive: &[u8],
        background: bool,
        decoders: impl Fn(&F::MountState) -> bool,
    ) -> [bool; 3] {
        let fs = MemFs::new();
        fs.put("/a", archive);
        let path = VPath::local(UnixPathBuf::new("/a").unwrap());
        let src = MountSource {
            id: MountId::Nested {
                scheme: Scheme::new(format.scheme()).unwrap(),
                parent: Arc::new(path.clone()),
            },
            fs: Arc::new(fs),
            path,
            size: archive.len() as u64,
            spilled: false,
            confidential: false,
            options: MountOptions {
                background,
                ..MountOptions::default()
            },
        };
        let provider = ArchiveProvider::new(format.clone(), ArchiveLimits::DEFAULT);
        let index = provider.open_index(&src).await.unwrap();
        let state = format.mount_state(&src, &index).unwrap();
        [
            index.mount_charge().unwrap().is_background(),
            index.mount_charge().unwrap().is_background(),
            decoders(&state),
        ]
    }

    #[tokio::test]
    async fn background_mounts_take_their_memory_elsewhere() {
        let mut none = b"7z\xbc\xaf\x27\x1c\0\x04".to_vec();
        none.extend(crc32fast::hash(&[0; 20]).to_le_bytes());
        none.extend([0; 20]);
        for background in [false, true] {
            let tar = crate::tar::TarFormat::default();
            let tar = budgets(tar, &[0; 1024], background, |s| {
                s.decoder_memory().is_background()
            });
            let sevenz = crate::sevenz::SevenZFormat::default();
            let sevenz = budgets(sevenz, &none, background, |s| {
                s.decoder_memory().is_background()
            });
            assert_eq!(
                (tar.await, sevenz.await),
                ([background; 3], [background; 3])
            );
        }
    }
}
