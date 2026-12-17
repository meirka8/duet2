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
    /// Everything written to the filesystem containing the path before the
    /// call -- file contents and directory entries alike -- is durable.
    Synced,
    /// The backend cannot do this; fall back to per-path `sync`.
    Unsupported,
}
