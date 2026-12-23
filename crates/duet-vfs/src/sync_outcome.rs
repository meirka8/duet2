// SPDX-License-Identifier: MIT
//! `SyncFsOutcome` — the result of
//! [`FileSystem::sync_fs`](crate::FileSystem::sync_fs).

/// Outcome of a whole-filesystem flush request.
///
/// `Unsupported` is a normal `Ok` result, not an error: the backend has no
/// whole-filesystem flush it can vouch for (a remote or archive backend, or
/// a local filesystem whose `syncfs(2)` is not known to report writeback
/// errors). The caller then makes each path durable on its own with
/// [`FileSystem::sync`](crate::FileSystem::sync). A flush that was
/// attempted and failed is `Err`, never `Unsupported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncFsOutcome {
    /// The filesystem containing the path has been flushed: every directory
    /// entry made before the call is durable, and so is file content
    /// *unless* its writeback failed and some other caller (another
    /// program's `syncfs`, an earlier flush) has already been told -- a
    /// whole-filesystem flush reports each writeback error once, to
    /// whoever asks first. A caller that must vouch for one file's content
    /// asks that file ([`SyncHandle::sync_data`]) afterwards; the flush
    /// has made that cheap.
    Synced {
        /// `st_dev` of the filesystem that was flushed, as the descriptor
        /// the flush went through saw it; `None` if the backend cannot say.
        device: Option<u64>,
    },
    /// The backend cannot do this; fall back to per-path `sync`.
    Unsupported,
}

/// An open handle on a file whose content a caller is about to vouch for,
/// from [`FileSystem::sync_handle`](crate::FileSystem::sync_handle).
///
/// Held from just after the file is written until its durability is
/// decided. Two things make that the authoritative check, where a path
/// opened later is not: a writeback error on the file is reported to every
/// descriptor that was open when it happened, whoever else hears of it
/// first; and an open descriptor keeps the file's in-memory state (where
/// that error is recorded) from being evicted in between.
///
/// Both methods block: call them from a thread that may.
pub trait SyncHandle: Send + Sync {
    /// Asks for writeback of the file's dirty content to start, without
    /// waiting for it. Best effort: a failure here is reported by
    /// [`Self::sync_data`].
    fn start_writeback(&self);

    /// Waits until the file's content is durable (`fdatasync(2)`). `Err`
    /// if it is not -- including a writeback that failed since the handle
    /// was opened, or before and unreported.
    fn sync_data(&self) -> duet_types::Result<()>;

    /// How much of the file's content the kernel still holds unwritten
    /// (dirty or under writeback), for a progress display. **Never a
    /// durability answer**: a page written back is not yet known durable,
    /// and only [`Self::sync_data`] says so. Does not block for long (one
    /// `cachestat(2)` on Linux 6.5+), but call it off the UI thread like
    /// the rest. The default, for a backend that cannot tell, is
    /// [`PendingBytes::Unsupported`].
    fn pending_bytes(&self) -> PendingBytes {
        PendingBytes::Unsupported
    }
}

/// The answer of [`SyncHandle::pending_bytes`]. Non-exhaustive: a caller
/// treats an answer it does not know as "cannot tell".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PendingBytes {
    /// Bytes of the file's content still dirty or under writeback.
    Bytes(u64),
    /// The backend or the kernel cannot tell (`ENOSYS`: older than 6.5).
    Unsupported,
    /// The kernel refused to tell (`EPERM`: the caller does not own the
    /// file nor may write it -- e.g. files made by the privileged helper).
    Refused,
}
