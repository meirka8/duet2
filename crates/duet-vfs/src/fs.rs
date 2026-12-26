//! The `FileSystem` trait (design.md §9.1) — the central abstraction every
//! Duet backend (local, archive, remote) implements, and the only thing
//! anything above `duet-vfs` addresses files through.

use async_trait::async_trait;
use duet_types::{Caps, EntryKind, MetaPatch, Metadata, Result, Timestamp, VPath};
use futures_core::stream::BoxStream;

use crate::{AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry};
use crate::{
    ListOpts, Mode, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle, VolumeStats, WriteOpts,
};

/// What [`FileSystem::device_of`] reports: the filesystem a path is on
/// (`st_dev`) and, where the backend can tell, which *mount* of it (Linux's
/// mount id). Two bind mounts of one filesystem share `dev` and differ in
/// `mount_id`. `None` in either field: the backend cannot say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeviceIdentity {
    pub dev: Option<u64>,
    pub mount_id: Option<u64>,
}

/// What tells a drive from others however often it is mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveId {
    /// The ID its filesystem was made with. FAT's and exFAT's have only 32 bits,
    /// and a copy of a drive has the same.
    pub uuid: String,
    /// Of its device, in bytes.
    pub size: u64,
}

/// What [`FileSystem::drive_of`] reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drive {
    /// Not a drive of this computer.
    None,
    Is(OnDrive),
}

/// What is known of the drive a path is on: all of the same one, whatever is
/// mounted there meanwhile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnDrive {
    pub mount: DeviceIdentity,
    /// As [`FileSystem::journal_is_certain`].
    pub journal_is_certain: bool,
    /// `None`: it has none, or that cannot be told now.
    pub id: Option<DriveId>,
    /// Counts up whenever a device is plugged in, until the next boot (Linux
    /// 5.15). A drive that was pulled out can stay mounted, and the next one can
    /// get its device number: this one it does not get.
    pub attached: Option<u64>,
}

/// What [`FileSystem::entry_identity`] reports: which entry a path names,
/// the path itself and not what a symlink there points at -- `st_dev` and
/// `st_ino`. Two paths with the same identity are one entry (two hard
/// links, or two names a filesystem folds together). `None` in either
/// field: the backend cannot say.
///
/// On FAT and exFAT an entry has no number of its own: the kernel gives it
/// one when it loads it, so a number seen again names the same entry, but
/// an entry evicted from the cache comes back with another number. To find
/// that two paths are *not* one entry there, the first has to answer the
/// same number before and after the second is asked.
#[derive(Debug, Clone, Copy, Default)]
pub struct EntryIdentity {
    pub dev: Option<u64>,
    pub ino: Option<u64>,
    /// Whether the entry is a directory (a symlink to one is not); `None`:
    /// the backend did not say.
    pub is_dir: Option<bool>,
    /// What kind of entry it is and when it was made, if the backend says.
    /// Two entries can have been made at the same time, and exFAT sets a
    /// folder's anew when an entry is renamed in it.
    pub made: Option<(EntryKind, Timestamp)>,
    /// The mount it is on ([`DeviceIdentity::mount_id`]), where the backend
    /// was asked for it: in a [`ConfineRoot`], and nowhere else.
    pub mount: Option<u64>,
}

impl EntryIdentity {
    /// When it was made, if that says anything ([`known_birth`]).
    pub fn born(&self) -> Option<Timestamp> {
        known_birth(self.made.map(|(_, at)| at))
    }
}

/// `made` and `mount` are not compared: one of the two identities may come
/// from a call that did not ask for them.
impl PartialEq for EntryIdentity {
    fn eq(&self, other: &Self) -> bool {
        (self.dev, self.ino, self.is_dir) == (other.dev, other.ino, other.is_dir)
    }
}

impl Eq for EntryIdentity {}

/// `born` unless it says nothing. A filesystem without times of birth, or a
/// folder without one (the root folder of a FAT drive), gives the epoch; FAT
/// and exFAT give the first days of 1980 for a folder made by something that
/// had no clock, as many cameras do. Any number of drives share those.
pub fn known_birth(born: Option<Timestamp>) -> Option<Timestamp> {
    /// 1980-01-02T00:00:00Z.
    const FIRST: i64 = 315_619_200;
    born.filter(|t| t.secs >= FIRST)
}

/// What [`FileSystem::file_identity`] reports: device, number, and time of birth
/// if there is one, since numbers are used again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub created: Option<Timestamp>,
}

/// One of the roots of [`FileSystem::confined`]: a folder a job's paths
/// were listed from or write into, and, when known, the folder its path
/// must still resolve to ([`EntryIdentity`] of the path with symlinks
/// followed, recorded when the job was planned). A root whose path now
/// resolves to another folder fails every call below it. With
/// [`EntryIdentity::made`] and [`EntryIdentity::mount`] a folder on FAT or
/// exFAT is known again after the kernel gave it another number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfineRoot {
    pub path: VPath,
    pub identity: Option<EntryIdentity>,
    /// What [`FileSystem::numbers_are_lent`] answered when `identity` was
    /// recorded. Such a folder is never known again on another mount, and a
    /// refusal then says so ([`crate::local::NeverKnownAgain`]), whatever is
    /// in its place now.
    pub numbers_lent: bool,
}

impl From<VPath> for ConfineRoot {
    /// A root with no recorded identity: its path is trusted as it is.
    fn from(path: VPath) -> Self {
        ConfineRoot {
            path,
            identity: None,
            numbers_lent: false,
        }
    }
}

/// What [`FileSystem::hold_off_writers`] found.
pub enum Writers {
    /// No program has the file open for writing, or mapped so that it could
    /// write, and none can open it so until the hold is dropped.
    HeldOff(Box<dyn WriterHold>),
    /// Some program has.
    Present,
    /// It cannot be told of this file (it is another user's, say, or not a
    /// regular file).
    Unknown,
    /// It cannot be told of any file on this filesystem.
    Unsupported,
}

/// See [`Writers::HeldOff`]. A program that opens the file for writing waits
/// for as long as this lives: keep it for a few calls, never while reading.
pub trait WriterHold: Send + Sync {
    /// The file that is held, as [`FileSystem::entry_identity`] would report
    /// it. Its path can name another one by now.
    fn entry(&self) -> EntryIdentity;

    /// Whether no program has tried to open the file for writing since. One
    /// that has waits, and will write once the hold is dropped.
    fn is_undisturbed(&self) -> bool;
}

/// What is to be known of an entry besides its [`Metadata`]
/// ([`FileSystem::content_traits`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContentTraits {
    /// Whether the content is genuine is only known once a stream of it
    /// was read to its end (an encrypted archive member: wrong password,
    /// tampering). The mount table reads such a file through before it
    /// opens it as a container in place.
    pub checked_at_end: bool,
    /// The content is stored encrypted, or is inside something that is: a
    /// decrypted copy must not be kept longer than it is in use.
    pub confidential: bool,
    /// This file itself is stored encrypted: reading it takes a password,
    /// which may have been given already. Known without one, so that files
    /// can be counted before the user is asked.
    pub encrypted: bool,
    /// Owner, mode and times are what somebody else recorded, perhaps on
    /// another machine (an archive member): a copy does not take on the
    /// owner, and its mode only as far as the user's umask lets a new file
    /// have it.
    pub foreign_metadata: bool,
}

impl ContentTraits {
    /// The cautious answer, where nothing is known.
    pub const UNKNOWN: ContentTraits = ContentTraits {
        checked_at_end: true,
        confidential: true,
        encrypted: true,
        foreign_metadata: true,
    };
}

/// A mounted filesystem backend: local disk, an archive opened as a
/// directory, or a remote protocol (SFTP/FTP/WebDAV/S3/SMB).
///
/// Every method that touches the backing store is `async` (via
/// `#[async_trait]`, not native async-fn-in-trait — see the crate-level
/// object-safety note) or returns an already-boxed stream, which is what
/// keeps `dyn FileSystem` usable: the runtime mount table is `MountId ->
/// Arc<dyn FileSystem>` (design.md §9.1), so this trait *must* support
/// `Arc<dyn FileSystem>`/`Box<dyn FileSystem>` construction. Native
/// async-fn-in-trait desugars each `async fn` to a method returning `->
/// impl Future`, and `impl Trait` return types cannot be part of a trait
/// object's vtable (the concrete future type varies per implementor and
/// has no fixed size) — such a trait fails to be object-safe and `dyn
/// FileSystem` would not compile. `#[async_trait]` sidesteps this by
/// desugaring instead to `fn(...) -> Pin<Box<dyn Future<Output = ...> +
/// Send + '_>>`, a concrete, sized, object-safe return type, at the cost of
/// one heap allocation per call — an acceptable trade here since every
/// method already does I/O (µs-to-ms scale) that dwarfs a single `Box::new`
/// (ns scale).
///
/// # Error semantics, generally
///
/// Every fallible method returns `duet_types::Result<T>` = `Result<T,
/// VfsError>`, where `VfsError::kind()` is one of the
/// [`duet_types::ErrorKind`] buckets. Each method's doc comment below lists
/// which buckets it can legitimately return and why; a `VfsError` should
/// always carry `.with_path(...)` set to the operand path so callers (in
/// particular the ops engine's conflict/retry UI) can report *which* path
/// failed without re-deriving it from context.
#[async_trait]
pub trait FileSystem: Send + Sync {
    /// This backend's URI scheme (`"file"`, `"zip"`, `"sftp"`, ...),
    /// matching the scheme a mounted [`VPath`] under it would display.
    /// Infallible, never returns an error.
    fn scheme(&self) -> &'static str;

    /// The capabilities this backend advertises. Infallible: a backend that
    /// genuinely doesn't know some capability in advance (rare) should
    /// advertise the pessimistic answer (capability absent) rather than
    /// making this fallible — callers degrade strategy on missing caps
    /// rather than erroring (design.md §9.1: "capability-driven strategy,
    /// not capability-driven refusal").
    fn caps(&self) -> Caps;

    /// The capabilities that apply to `p`. A backend whose answer does not
    /// depend on the path keeps the provided body ([`Self::caps`]); the
    /// router ([`crate::mount::Vfs`]) overrides it to ask the backend
    /// serving `p`, since it spans backends that differ. Callers that may
    /// be handed the router ask this rather than `caps()`.
    fn caps_for(&self, p: &VPath) -> Caps {
        let _ = p;
        self.caps()
    }

    /// What a caller must know before it opens `p` as a container and
    /// reads it piecemeal, keeps a copy of it, or gives one its metadata.
    /// Does no I/O and is cheap enough to ask for every file of a job; `p`
    /// is followed if it is a symlink. The provided body
    /// ([`ContentTraits::default`]) is right for a backend that serves
    /// plain files. A wrapper must forward it.
    fn content_traits(&self, p: &VPath) -> ContentTraits {
        let _ = p;
        ContentTraits::default()
    }

    /// Where `p`'s content sits relative to other files in this backend, as
    /// an ordering key: reading files in increasing key order avoids
    /// re-reading shared data. A solid 7z block or a tar stream returns the
    /// offset of the data `p` must be decompressed from, so a job copying
    /// many members out reads each block once. `None` (the provided body)
    /// means order does not matter.
    fn read_locality(&self, p: &VPath) -> Option<u64> {
        let _ = p;
        None
    }

    /// A view of this backend that will not follow a symbolic link in any
    /// folder between one of `roots` and an entry below it (the
    /// symlink-swap guard; design.md §9.3, `docs/crash-safety.md`).
    ///
    /// A job is planned from listings: the folders between the folder a
    /// source was listed in and the source were real folders then. If one
    /// of them is replaced by a symlink before a step's system call runs,
    /// a call made by full path follows it and acts outside the tree. In
    /// the view this returns, every path strictly below a root (the
    /// deepest one, when roots nest) is resolved relative to that root
    /// without following a symlink in any folder on the way, and the call
    /// then acts on the entry's name relative to the folder so opened. A
    /// symlink (or anything but a folder) in place of such a folder fails
    /// the call with `Fatal`, and nothing is touched.
    ///
    /// The last component of a path keeps the meaning it has here (a
    /// `remove` of a symlink removes the link, a `stat` with `follow`
    /// follows it), and a root is resolved by its path, symlinks and all:
    /// it is the folder the user chose -- unless the root carries an
    /// identity, in which case a root that now resolves to another folder
    /// (replaced, or swapped for a symlink) fails every call below it too.
    /// Below a root, a symlink in the last component of a read or of a mode
    /// change is refused rather than followed: a job copies links as links
    /// and never reads or `chmod`s one, so one there was swapped in. A path
    /// that is a root, or is below none, is resolved as by `self`. Roots of
    /// other backends are ignored.
    ///
    /// `None` (the provided body): the backend cannot resolve this way and
    /// the caller goes on with `self`. A backend with no symlinks, or one
    /// that resolves its own paths without following any (an archive),
    /// has nothing to add.
    fn confined(&self, roots: &[ConfineRoot]) -> Option<std::sync::Arc<dyn FileSystem>> {
        let _ = roots;
        None
    }

    /// Streams a directory's contents in chunks, so the panel can render
    /// the first chunk before the last arrives (design.md §9.1).
    ///
    /// Returns a stream rather than a single `Result<Vec<DirEntry>>` so a
    /// hundred-thousand-entry directory doesn't force the caller to wait
    /// for the whole listing (or the backend to buffer it all) before
    /// anything is visible; each yielded `Result` is one chunk, and a chunk
    /// erroring does not necessarily mean prior chunks were invalid.
    ///
    /// # Errors (per yielded item)
    /// - `NotFound` — `p` does not exist, or vanished mid-listing.
    /// - `Permission` — `p` exists but isn't readable/searchable.
    /// - `Conflict` — `p` exists but is not a directory (`ENOTDIR`).
    /// - `Retryable` — transient I/O (network blip on a remote backend).
    /// - `Fatal` — anything else (e.g. a `d_type`/protocol response the
    ///   backend can't parse).
    ///
    /// A terminal error ends the stream; it does not resume on its own.
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>>;

    /// Fetches metadata for a single path.
    ///
    /// `follow`: if `true`, and `p` is a symlink, returns metadata for the
    /// link's *target* (`stat` semantics); if `false`, returns metadata for
    /// the link itself (`lstat` semantics).
    ///
    /// # Errors
    /// - `NotFound` — `p` does not exist (or, with `follow: true`, its
    ///   target doesn't).
    /// - `Permission` — a directory component of `p` is not searchable.
    /// - `Fatal` — a symlink loop (`ELOOP`) with `follow: true`, or any
    ///   other unclassified failure.
    /// - `Retryable` — transient I/O.
    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata>;

    /// [`Self::stat`] with symlinks followed, for a caller that has to know
    /// whether a file changed just now: never from what the system
    /// remembers of a file on a server (NFS and SMB, for some seconds).
    /// Extended attributes and the like may be left out.
    ///
    /// The provided implementation is `stat`, for a backend that asks its
    /// server each time.
    ///
    /// # Errors
    /// As for [`Self::stat`].
    async fn stat_fresh(&self, p: &VPath) -> Result<Metadata> {
        self.stat(p, true).await
    }

    /// Free/total space for the volume containing `p` (T-4.2.7's per-panel
    /// free-space indicator).
    ///
    /// # Errors
    /// - `NotFound` — `p` does not exist.
    /// - `Permission` — a directory component of `p` is not searchable.
    /// - `Fatal` — the backend has no meaningful concept of "volume" (an
    ///   archive or a backend where the question doesn't apply), or any
    ///   other unclassified failure.
    /// - `Retryable` — transient I/O.
    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats>;

    /// Opens `p` for reading, returning a seekable async reader.
    ///
    /// # Errors
    /// - `NotFound` — `p` does not exist.
    /// - `Permission` — `p` exists but is not readable.
    /// - `Conflict` — `p` is a directory (`EISDIR`); use `read_dir`
    ///   instead.
    /// - `Retryable` / `Fatal` — as for any I/O.
    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>>;

    /// [`Self::open_read`] for a path that may be anything (a file the
    /// user points at, not one just listed as regular): `None` unless `p`,
    /// followed if it is a symlink, is a regular file. A directory, FIFO,
    /// socket or device is neither read nor waited for.
    ///
    /// The provided implementation asks `stat` first. A backend whose
    /// `open_read` can block on something swapped in between the two (a
    /// FIFO) must close that gap, as `LocalFs` does.
    ///
    /// # Errors
    /// As for [`Self::open_read`], without the `Conflict`.
    async fn open_regular(&self, p: &VPath) -> Result<Option<Box<dyn AsyncReadSeek>>> {
        if !self.stat(p, true).await?.kind.is_file() {
            return Ok(None);
        }
        self.open_read(p).await.map(Some)
    }

    /// [`Self::open_regular`], with the metadata of the very file that was
    /// opened: its size, times, device and number, for a caller that has to
    /// know which one it reads. (Extended attributes and the like may be
    /// missing.)
    ///
    /// The provided implementation has only the path to go by: it looks
    /// there before and after the open, opens anew if that is not the same
    /// file at rest, and after a few times fails with `Retryable`. The
    /// ctime it leaves to the caller, since some backends' moves by itself.
    /// A backend with descriptors asks those, as `LocalFs` does.
    ///
    /// # Errors
    /// As for [`Self::open_regular`].
    async fn open_regular_with_metadata(
        &self,
        p: &VPath,
    ) -> Result<Option<(Box<dyn AsyncReadSeek>, Metadata)>> {
        let which = |m: &Metadata| (m.size, m.modified, m.dev, m.ino);
        let mut before = self.stat(p, true).await?;
        for _ in 0..5 {
            let Some(r) = self.open_regular(p).await? else {
                return Ok(None);
            };
            let after = self.stat(p, true).await?;
            if which(&before) == which(&after) {
                return Ok(Some((r, after)));
            }
            before = after;
        }
        Err(Box::new(
            duet_types::VfsError::new(
                duet_types::ErrorKind::Retryable,
                "the file kept changing while it was being opened",
            )
            .with_path(p.clone()),
        ))
    }

    /// Whether a program has the regular file `p` open for writing, and if not
    /// a hold that keeps it so ([`Writers`]). `p` itself is meant, not what a
    /// symlink there points at. Never waits for another program.
    ///
    /// For a caller about to destroy the file because it was copied: what is
    /// written after that is lost. Only programs on this machine are known.
    ///
    /// The provided implementation knows nothing
    /// ([`Writers::Unsupported`]).
    ///
    /// # Errors
    /// - `NotFound` — `p` does not exist.
    /// - `Fatal` — a folder on the way to `p` is not what it was
    ///   ([`Self::confined`]), or any other failure.
    async fn hold_off_writers(&self, p: &VPath) -> Result<Writers> {
        let _ = p;
        Ok(Writers::Unsupported)
    }

    /// Opens `p` for writing per `o`, returning a handle that separates
    /// writing from publishing (see [`AsyncWriteCommit`]'s doc comment for
    /// the full write-then-commit contract).
    ///
    /// # Errors
    /// - `NotFound` — `o.create` is `false` and `p` does not exist, or `p`'s
    ///   parent directory does not exist.
    /// - `Conflict` — `o.fail_if_exists` is `true` and `p` already exists.
    /// - `Permission` — `p` (or its parent, for creation) is not writable.
    /// - `Space` — the backend can detect up front that there isn't room
    ///   (some backends only discover this later, on `commit` or even on
    ///   individual writes — see [`AsyncWriteCommit::commit`]).
    /// - `Retryable` / `Fatal` — as for any I/O.
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>>;

    /// Creates a directory at `p`. Non-recursive: the parent must already
    /// exist (mirrors `mkdirat`, not `mkdir -p`; recursive creation is a
    /// caller-side loop over path components, since only the caller knows
    /// whether creating missing ancestors is desired or a bug).
    ///
    /// # Errors
    /// - `Conflict` — `p` already exists (`EEXIST`).
    /// - `NotFound` — `p`'s parent does not exist.
    /// - `Permission` — parent is not writable.
    /// - `Space` — `ENOSPC`/`EDQUOT`.
    /// - `Fatal` — the backend doesn't support directories at all (rare;
    ///   e.g. some flat object-store backends), or any other failure.
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()>;

    /// Removes the entry at `p`, per `kind` — see [`RemoveKind`] for the
    /// file/empty-dir/recursive distinction and its own error notes.
    ///
    /// # Errors
    /// - `NotFound` — `p` does not exist.
    /// - `Permission` — `p` (or, for `Recursive`, some descendant) is not
    ///   writable/removable.
    /// - `Conflict` — kind/target mismatch (`RemoveKind::File` on a
    ///   directory, `RemoveKind::EmptyDir` on a non-empty one).
    /// - `CrossMount` — `Recursive`, and something is mounted at `p` or in it.
    /// - `Retryable` / `Fatal` — as for any I/O.
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()>;

    /// Renames/moves `from` to `to` within this backend, per `flags` — see
    /// [`RenameFlags`].
    ///
    /// This is **not** expected to work across mounts/backends (a caller
    /// asking to move `file:///a` to `sftp://host/b` must go through
    /// copy-then-remove at the ops-engine layer, not through this method);
    /// within a single local backend it is also not guaranteed to work
    /// across filesystems (`EXDEV`) — design.md §9.3's move algorithm
    /// handles that by falling back to copy+verify+unlink at the engine
    /// layer when this method fails, so implementations should let `EXDEV`
    /// surface rather than silently emulating cross-device rename
    /// themselves.
    ///
    /// # Errors
    /// - `NotFound` — `from` does not exist.
    /// - `Conflict` — `to` exists and `RenameFlags::NO_REPLACE` was set, or
    ///   `to` is a non-empty directory and `from` isn't, or similar
    ///   structural conflicts.
    /// - `Permission` — either path's parent is not writable.
    /// - `Fatal` — cross-device rename (`EXDEV`; see above — the caller is
    ///   expected to retry via copy+remove, this is not this method's job),
    ///   `RENAME_EXCHANGE` requested on a backend that can't support atomic
    ///   exchange, or any other unclassified failure.
    /// - `Retryable` — transient I/O.
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()>;

    /// Creates a new hard link at `dest` pointing at `source`'s inode
    /// (T-5.1.7: `Step::Link`'s only real backend, both for an explicit
    /// user "create hardlink" operation and for a job's own hardlink-graph
    /// preservation — see `duet_ops::planner`'s `HardlinkGraph`). Only
    /// meaningful when `caps()` includes `Caps::HARDLINK`; a backend
    /// without any hardlink concept (most archive/remote backends) should
    /// return `Err(ErrorKind::Fatal)` rather than silently duplicating the
    /// content, since a caller relying on `Caps::HARDLINK` to decide
    /// whether to even attempt this should never reach here in the first
    /// place — this error path exists for a caller that skipped that
    /// check, not as a real fallback.
    ///
    /// Like `rename`, not expected to work across filesystems (`EXDEV`
    /// surfaces as `Fatal`, same as `rename`'s own doc comment) — a
    /// hardlink is definitionally same-filesystem, so there is no
    /// meaningful cross-device fallback for a caller to fall back to here.
    ///
    /// # Errors
    /// - `NotFound` — `source` does not exist, or `dest`'s parent does not.
    /// - `Conflict` — `dest` already exists.
    /// - `Permission` — `dest`'s parent is not writable, or (rare, some
    ///   filesystems) the backend refuses to hardlink `source`'s kind of
    ///   entry (e.g. a directory — hardlinking directories is disallowed
    ///   on every mainstream Linux filesystem today).
    /// - `Fatal` — cross-device (`EXDEV`), or any other unclassified
    ///   failure.
    /// - `Retryable` — transient I/O.
    async fn link(&self, source: &VPath, dest: &VPath) -> Result<()>;

    /// Creates a symbolic link at `link_path` whose stored target is
    /// `target` (T-5.2.7's "create symlink" operation, `Step::Symlink`'s
    /// only real backend). Only meaningful when `caps()` includes
    /// `Caps::SYMLINK`.
    ///
    /// # `target` is a raw string, not a [`VPath`] — and deliberately so
    ///
    /// This is the one place in this trait where a "what does it point at"
    /// operand is *not* a `VPath`, and the difference from
    /// [`FileSystem::link`] directly above is the reason. `link(source,
    /// dest)` takes two real, already-resolved paths because a hardlink is
    /// definitionally two directory entries for one existing inode —
    /// `source` must exist, within this backend, right now. A symlink's
    /// target is the opposite: an arbitrary byte string stored verbatim
    /// inside the link itself, never resolved, dereferenced, or required to
    /// exist at creation time (`symlinkat`'s own contract). Deliberately
    /// dangling links, relative targets like `../sibling`, and targets
    /// naming a path that doesn't belong to this backend's path space at
    /// all are all ordinary, valid symlinks a file manager must be able to
    /// create. Typing `target` as `VPath` would assert a resolvability
    /// this operation never has, so it stays `&str` and is passed through
    /// untouched. `link_path` — the new link's own location — *is* a real
    /// `VPath`, like every other "where do I create this" operand here.
    ///
    /// A backend without any symlink concept (most archive/remote backends)
    /// should return `Err(ErrorKind::Fatal)` rather than approximating one,
    /// mirroring [`FileSystem::link`]'s own precedent for the equivalent
    /// case: `caps()` stays the authority a caller consults before ever
    /// calling this, so this error path exists for a caller that skipped
    /// that check, not as a real fallback. No default body is provided
    /// (matching `link`, and every other capability-gated method on this
    /// trait) precisely so each implementor is forced to make that choice
    /// explicitly rather than `Caps::SYMLINK` and this method being able to
    /// silently drift out of agreement with each other.
    ///
    /// # Errors
    /// - `NotFound` — `link_path`'s parent directory does not exist. Note
    ///   there is deliberately no `NotFound` for `target`: it is never
    ///   checked, and a target that doesn't exist is a normal (dangling)
    ///   symlink, not a failure.
    /// - `Conflict` — `link_path` already exists.
    /// - `Permission` — `link_path`'s parent is not writable.
    /// - `Fatal` — `Caps::SYMLINK` absent, or any other unclassified
    ///   failure.
    /// - `Retryable` — transient I/O.
    async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()>;

    /// Applies a metadata patch to `p`. Only fields set in `m` are changed
    /// (see [`MetaPatch`]'s own doc comment); an empty patch
    /// (`MetaPatch::is_empty()`) is a valid no-op call, not an error.
    ///
    /// Implementations should apply fields in the order design.md §9.3
    /// specifies for the ops engine's own metadata-copy step (mode, then
    /// xattrs/ACL/SELinux label, then timestamps last, since writing
    /// xattrs perturbs ctime) whenever `m` sets more than one category, so
    /// backend behavior matches what the engine assumes when it calls this
    /// as one of several `SetMeta` steps.
    ///
    /// # Errors
    /// - `NotFound` — `p` does not exist.
    /// - `Permission` — `p` is not writable, or the caller lacks privilege
    ///   for the specific field being changed (e.g. `chown` without
    ///   `CAP_CHOWN`).
    /// - `Fatal` — the backend doesn't support a field the patch sets
    ///   (e.g. xattrs on a backend with no xattr concept); there is no
    ///   `ErrorKind::Unsupported`, so this is the correct bucket — callers
    ///   that want capability-aware behavior should consult `caps()`
    ///   before calling rather than relying on this error.
    /// - `Retryable` — transient I/O.
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()>;

    /// Subscribes to change events under `p`. Only meaningful when
    /// `caps()` includes `Caps::WATCH`; a backend without push-based
    /// watching should return `Err(ErrorKind::Fatal)` immediately rather
    /// than returning a stream that never yields, so callers can tell
    /// "unsupported" apart from "supported but currently quiet" —
    /// `duet-index`'s polling fallback (design.md §9.2) is what callers
    /// should use instead when this errors.
    ///
    /// # Errors
    /// - `NotFound` — `p` does not exist at subscribe time.
    /// - `Permission` — `p` is not readable/searchable.
    /// - `Fatal` — `Caps::WATCH` absent, or the underlying watch mechanism
    ///   failed to initialize (e.g. inotify instance/watch limits
    ///   exhausted).
    ///
    /// Once subscribed, a terminal item is always
    /// [`ChangeEvent::Overflow`] or the stream simply ending (backend
    /// dropped the subscription, e.g. the watched mount was unmounted) —
    /// there is no separate error type yielded mid-stream, by design: a
    /// watch that can fail per-item would need a resync protocol this
    /// trait doesn't define.
    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>>;

    /// Attempts a backend-accelerated same-filesystem copy (reflink,
    /// server-side copy API, etc.). Returns `Ok(CopyOutcome::Unsupported)`
    /// — not an error — when this backend/path pair can't accelerate the
    /// copy; see [`CopyOutcome`]'s doc comment.
    ///
    /// `on_progress` serves two purposes at once, not two separate
    /// callbacks, because every call site that needs one also needs the
    /// other at exactly the same cadence: it is both this copy's *only*
    /// incremental progress signal (the caller has no other way to learn
    /// how many bytes of an in-flight accelerated copy have actually
    /// landed — this is one opaque call from the caller's point of view)
    /// and its cancellation check. `bytes` is the number of real bytes
    /// transferred since the *previous* call to `on_progress` (not a
    /// running total) — `0` is a valid, meaningful call too ("still here,
    /// nothing new to report since last time, but still checking whether
    /// to cancel"), not an error or a no-op to be skipped. Return `true` to
    /// cancel.
    ///
    /// Called periodically for backends whose acceleration isn't a single
    /// atomic syscall (T-5.1.4's copy-strategy ladder: `LocalFs` chains
    /// `FICLONE` → `copy_file_range` → a sparse-aware buffered copy, and
    /// the last two rungs can each run for a genuinely long time on a large
    /// file, and can each report real incremental byte counts as they go).
    /// Returning `true` may produce `Ok(CopyOutcome::Interrupted)` instead
    /// of completing — see that variant's own doc comment for what state
    /// the destination is left in. A backend whose acceleration really is
    /// one atomic syscall (or that has no acceleration to offer at all) is
    /// free to never call `on_progress`, or to call it once with the whole
    /// size and ignore its return value (there is nothing left to
    /// interrupt by the time an atomic syscall has already completed) —
    /// see `LocalFs`'s `FICLONE` rung for exactly that case.
    ///
    /// # Errors
    /// Only for genuine failures, never for "can't accelerate":
    /// - `NotFound` — `from` does not exist.
    /// - `Conflict` — `to` already exists (this method does not implement
    ///   any overwrite policy; callers that want overwrite semantics
    ///   should `remove`/`open_write` instead, or pre-check).
    /// - `Permission` — `from` not readable or `to`'s parent not writable.
    /// - `Space` — accelerated copy still consumes destination space
    ///   (except a true reflink, which the backend should attempt first
    ///   internally when available) and can hit `ENOSPC`/`EDQUOT`.
    /// - `Retryable` / `Fatal` — as for any I/O.
    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome>;

    /// Makes `p` durable: for a file, its content and metadata; for a
    /// directory, its entries (which is what makes a `rename`/`create`
    /// *inside* it survive power loss, as opposed to merely being visible).
    /// Does not follow a symlink in the last component, except one to a
    /// directory: a destination folder that is a link is flushed where its
    /// entries really are.
    ///
    /// This is the primitive behind design.md §9.3's "copy, verify,
    /// `fsync`, then unlink source. Never unlink before the destination is
    /// durable": [`Self::server_side_copy`] is free to leave the bytes it
    /// wrote in the page cache (`LocalFs`'s does, exactly like `cp`), so a
    /// caller that is about to destroy the only other copy calls this
    /// first.
    ///
    /// The provided implementation does nothing and reports success, which
    /// is correct only for a backend with no volatile state of its own to
    /// flush (`NullFs`, in-memory test doubles). A backend that persists
    /// data overrides it.
    ///
    /// # Errors
    /// - `NotFound` — `p` does not exist.
    /// - `Permission` — `p` cannot be opened for reading.
    /// - `Space` / `Fatal` — the flush itself failed (`ENOSPC`, `EIO`): the
    ///   data is *not* known to be durable and the caller must not proceed
    ///   as if it were.
    async fn sync(&self, p: &VPath) -> Result<()> {
        let _ = p;
        Ok(())
    }

    /// Makes an entry that was just given its final name -- a staged copy
    /// renamed into place, a hard link, a symlink, a new folder -- durable
    /// under that name, and says so only if the flushes can be believed.
    /// This, not [`Self::sync`] of the folder alone, is what a caller asks
    /// before it destroys the other copy.
    ///
    /// The provided implementation flushes the entry itself (not a
    /// symlink, which has nothing of its own to flush), then the folder it
    /// is in, then asks [`Self::confirm_flushed`]. The entry comes first
    /// because some filesystems (FAT) keep a file's size and first block in
    /// its directory entry and write them there only when the *file* is
    /// flushed: after a rename the folder's own flush stores an empty one.
    /// For a symlink, every other one in the same folder is durable as well
    /// afterwards.
    /// A backend whose filesystem does not need all of that may do less.
    ///
    /// The folders above are not covered: a caller that created those
    /// asks for each of them as well.
    ///
    /// # Errors
    /// As for [`Self::sync`] and [`Self::confirm_flushed`]: the entry is
    /// not known to be durable.
    async fn sync_published(&self, p: &VPath) -> Result<()> {
        if !self.stat(p, false).await?.kind.is_symlink() {
            self.sync(p).await?;
        }
        if let Some(parent) = p.parent() {
            self.sync(&parent).await?;
        }
        self.confirm_flushed(p).await
    }

    /// Whether flushes that just reported success on the filesystem `p` is
    /// on (a folder, or a file in it) can be believed. Called *after* them.
    ///
    /// It is a separate question because a kernel may answer it
    /// differently: an `fsync` whose transaction was already committed --
    /// or given up -- on behalf of another thread's `fsync` has nothing
    /// left to wait for, and on `ext4` (Linux 6.6 to 6.18 at least) returns
    /// success for a rename that was thrown away with that transaction.
    /// Only the first `fsync` gets the error. What does stay visible is
    /// that the filesystem accepts no more changes.
    ///
    /// The provided implementation reports success, which is right for a
    /// backend whose `sync` never misreports.
    ///
    /// # Errors
    /// Any: nothing flushed since the last successful call is known to be
    /// durable, whatever the flushes said.
    async fn confirm_flushed(&self, p: &VPath) -> Result<()> {
        let _ = p;
        Ok(())
    }

    /// Whether, on the filesystem the folder `dir` is on, an entry is a
    /// name and nothing else, so that a file flushed *before* it got its
    /// final name needs only its folder flushed after. `false` (the
    /// provided answer, and the safe one): the file has to be flushed once
    /// more under its final name, as [`Self::sync_published`] does. Lets a
    /// caller that flushes many entries together do no more than needed.
    async fn entry_is_only_a_name(&self, dir: &VPath) -> bool {
        let _ = dir;
        false
    }

    /// Whether the filesystem `p` is on is certain to keep a journal, or to
    /// write nothing in place (btrfs, F2FS), so that it takes no further
    /// change once it failed to write one of its own blocks, and is
    /// consistent when it is mounted again after a power cut. `false`: that is
    /// not so (FAT, NTFS, `ext4` made without a journal), or cannot be told.
    ///
    /// Without that, a write that failed once can leave something missing
    /// that no later flush speaks of, and after a cut the list of used blocks
    /// can be out of date, so that new files are written over finished ones:
    /// `duet_ops` then keeps the sources of a move (`duet_ops`'s `drives`).
    /// The provided implementation answers `false`, the safe one.
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        let _ = p;
        false
    }

    /// The drive `p` is on (a symlink is followed), by what still names it after
    /// it was mounted again. Answered from what the system knows already: the
    /// drive itself is not asked. The provided implementation says that it is
    /// none, which is right for whatever is not on this computer.
    ///
    /// # Errors
    /// `p` cannot be looked at.
    async fn drive_of(&self, p: &VPath) -> Result<Drive> {
        let _ = p;
        Ok(Drive::None)
    }

    /// The first of `folders` in which something is mounted, a drive or another
    /// folder (a bind mount), or which is itself where something is mounted: its
    /// index, and the mount's path from that folder, which is empty for the
    /// folder itself. Deleting such a folder with all in it is refused before
    /// anything is gone.
    ///
    /// `None`: none that is known of (the provided answer). It is no promise,
    /// [`RemoveKind::Recursive`] keeps off other mounts whatever this says.
    ///
    /// # Errors
    /// If it cannot be told: then nothing says that the folders can go.
    async fn mount_inside(&self, folders: &[VPath]) -> Result<Option<(usize, String)>> {
        let _ = folders;
        Ok(None)
    }

    /// Makes everything written so far to the filesystem containing `p`
    /// durable at once -- every file's content and every directory entry --
    /// the way `syncfs(2)` does. One call stands in for a `sync` per file
    /// and per directory, which is what lets the ops engine make a window
    /// of a few hundred small copies durable for roughly the price of one
    /// flush (`duet_ops`'s batched durability; `docs/crash-safety.md`).
    ///
    /// Only the filesystem that contains `p` is flushed: a caller whose
    /// paths may span several filesystems (a mount point inside the
    /// destination tree) calls this once per filesystem.
    ///
    /// The provided implementation returns
    /// [`SyncFsOutcome::Unsupported`], and the caller falls back to
    /// [`Self::sync`] per path. A backend overrides it only if a
    /// successful return really means durable *and* a failed writeback
    /// since the data was written is reported -- a flush that can lose an
    /// error is worse than none, because the caller then publishes a file
    /// it believes is safe.
    ///
    /// # Errors
    /// - `NotFound` / `Permission` — `p` cannot be opened.
    /// - `Space` / `Fatal` — the flush, or an earlier writeback on that
    ///   filesystem, failed (`ENOSPC`, `EIO`). Nothing written since the
    ///   last successful flush is known to be durable, and the error cannot
    ///   be attributed to a file: the caller treats every path it was
    ///   about to vouch for as not durable.
    async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
        let _ = p;
        Ok(SyncFsOutcome::Unsupported)
    }

    /// Writes out everything the kernel still has for the drive `p` is on, also
    /// its lists of what is used, and has the drive empty its cache: so that it can
    /// be unplugged. Can take as long as the drive needs for what any program has
    /// written to it.
    ///
    /// Unlike [`Self::sync_fs`] it is done on every filesystem, as well as that one
    /// can, and proves nothing about a single file.
    ///
    /// # Errors
    /// `p` cannot be opened, or something could not be written.
    async fn flush_drive(&self, p: &VPath) -> Result<()> {
        match self.sync_fs(p).await? {
            SyncFsOutcome::Synced { .. } => Ok(()),
            SyncFsOutcome::Unsupported => self.sync(p).await,
        }
    }

    /// Opens `p` (a regular file just written) for a later, authoritative
    /// check of its content's durability -- see [`SyncHandle`]. `Ok(None)`
    /// when the backend has no such handle (the provided implementation),
    /// or cannot spare one right now (`LocalFs` caps how many it keeps
    /// open): the caller then uses [`Self::sync`] on the path, which is
    /// right unless the file's in-memory state was evicted or its error
    /// already reported to someone else in between.
    ///
    /// # Errors
    /// As for opening `p` for reading.
    async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn SyncHandle>>> {
        let _ = p;
        Ok(None)
    }

    /// Whether [`Self::sync_handle`] hands out handles at all. When it
    /// does, an `Ok(None)` from it means "not now" (the backend's cap on
    /// open handles is reached), which a caller batching files uses to
    /// cut its batch rather than check many files by path. The provided
    /// implementation: `false`.
    fn sync_handles_supported(&self) -> bool {
        false
    }

    /// How much written data the backend still holds unflushed, all
    /// filesystems together, if it can tell (`LocalFs`: the kernel's
    /// `Dirty` + `Writeback`). A whole-filesystem flush has to write all of
    /// it that is on the flushed filesystem, so a caller with little data
    /// of its own skips [`Self::sync_fs`] when this is large. `None` (the
    /// provided implementation): unknown.
    fn pending_writeback_bytes(&self) -> Option<u64> {
        None
    }

    /// An upper bound on the written data the backend still holds
    /// unflushed, all filesystems together, for a progress display that
    /// must never claim more on disk than is (`LocalFs`: `Dirty` +
    /// `Writeback` + `WritebackTmp`, the last being FUSE writeback-cache
    /// pages). Kept apart from [`Self::pending_writeback_bytes`] so the
    /// display cannot move that one's flush decision. The provided
    /// implementation returns `pending_writeback_bytes`.
    fn pending_writeback_upper_bound(&self) -> Option<u64> {
        self.pending_writeback_bytes()
    }

    /// Which filesystem, and which mount of it, `p` (followed if it is a
    /// symlink) is on -- for a caller that only needs to know whether a
    /// folder is still where it was (`duet_ops`'s device guard checks this
    /// before every step of a copy or move). Meant to be much cheaper than
    /// [`Self::stat`]: `LocalFs` answers it with one bare `statx`, no
    /// extended attributes. The provided implementation takes `dev` from
    /// `stat` and reports no mount id.
    ///
    /// # Errors
    /// As for [`Self::stat`]; `NotFound` when `p` does not exist.
    async fn device_of(&self, p: &VPath) -> Result<DeviceIdentity> {
        Ok(DeviceIdentity {
            dev: self.stat(p, true).await?.dev,
            mount_id: None,
        })
    }

    /// Which entry `p` itself is (a symlink is not followed) -- for a
    /// caller that needs to tell whether two names are one entry, on every
    /// file a job publishes (`duet_ops` records each one so that it never
    /// overwrites its own output). Meant to be much cheaper than
    /// [`Self::stat`]: `LocalFs` answers it with one bare `statx`, no
    /// extended attributes, ACL or SELinux label. The provided
    /// implementation takes both fields from `stat(p, false)`.
    ///
    /// # Errors
    /// As for [`Self::stat`]; `NotFound` when `p` does not exist.
    async fn entry_identity(&self, p: &VPath) -> Result<EntryIdentity> {
        let meta = self.stat(p, false).await?;
        Ok(EntryIdentity {
            dev: meta.dev,
            ino: meta.ino,
            is_dir: Some(meta.is_dir()),
            made: meta.created.map(|created| (meta.kind, created)),
            mount: None,
        })
    }

    /// Which regular file `p` itself is (a symlink is not followed), so that
    /// it can be recognised for as long as the drive is mounted: `None` if it is
    /// something else, or the backend cannot say. Asked for every file a job
    /// flushes; `LocalFs` answers it with one bare `statx`. The provided
    /// implementation takes it from `stat(p, false)`.
    ///
    /// # Errors
    /// As for [`Self::stat`].
    async fn file_identity(&self, p: &VPath) -> Result<Option<FileIdentity>> {
        let meta = self.stat(p, false).await?;
        Ok(match (meta.kind.is_file(), meta.dev, meta.ino) {
            (true, Some(dev), Some(ino)) => Some(FileIdentity {
                dev,
                ino,
                created: meta.created,
            }),
            _ => None,
        })
    }

    /// Whether the filesystem `p` is on (symlinks followed) only lends its
    /// entries their numbers, as FAT and exFAT do
    /// ([`duet_types::Numbers::Lent`]). The provided implementation answers
    /// `false`: not known to.
    async fn numbers_are_lent(&self, _p: &VPath) -> bool {
        false
    }

    /// Whether entries in the folder `p` may be replaced by swapping
    /// another entry in with [`RenameFlags::EXCHANGE`] and then deciding
    /// what to do with the one that came out -- `duet_ops`'s parallel
    /// overwrite. `duet_ops` asks it of the destination's folder, never of
    /// the destination (a symlink there would answer for the filesystem
    /// it points into). Both must hold on the filesystem `p` is on:
    ///
    /// - `rename` with `RenameFlags::EXCHANGE` swaps two existing entries
    ///   atomically;
    /// - [`Self::entry_identity`] names an entry by numbers that do not
    ///   change while it exists. vfat and exFAT number an inode when it is
    ///   loaded, so one evicted and loaded again comes back with another
    ///   number; a backend without inode numbers cannot name it at all.
    ///
    /// `duet_ops` reads a second answer from it: `true` also means that two
    /// different numbers are two entries, and it then reads no folder to see
    /// whether two names are one entry. So the second condition has to be
    /// certain even where nothing is swapped.
    ///
    /// The provided implementation answers `false`, which is always safe:
    /// the caller then replaces one entry per folder at a time, and compares
    /// names as well as numbers.
    async fn exchange_replace_supported(&self, _p: &VPath) -> bool {
        false
    }

    /// Whether the folder `p` can go on without a name that was made in it
    /// through another mount of the same storage: a network filesystem or a
    /// FUSE driver, which may remember what was in the folder. `duet_ops`
    /// then makes sure in another way that two folders are not one.
    ///
    /// The provided implementation answers `true`, which is always safe.
    async fn may_miss_new_names(&self, _p: &VPath) -> bool {
        true
    }
}
