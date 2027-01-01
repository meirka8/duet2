// SPDX-License-Identifier: MIT
//! FileSystem trait, registry, mount table, path resolution.
//!
//! T-2.2.2 (design.md §9.1): the `FileSystem` trait plus its supporting
//! types (`ListOpts`/`ListFields`, `WriteOpts`/`Mode`, `DirEntry`,
//! `RemoveKind`, `RenameFlags`, `ChangeEvent`, `CopyOutcome`,
//! `AsyncReadSeek`, `AsyncWriteCommit`) and a trivial `NullFs`
//! implementation proving the trait shape is usable. T-6.1.1: the mount
//! table, mount providers and the router ([`mount`]).
//!
//! Feature `test-backends` adds [`memfs::MemFs`], an in-memory backend for
//! tests elsewhere in the workspace (it stands in for a remote until
//! Phase 7). Feature `conformance` adds [`conformance`], the read-only
//! conformance suite backend crates run against themselves (T-6.1.2).

mod copy;
mod dir_entry;
mod fs;
mod given_up;
mod io;
mod list_opts;
mod null;
mod ops;
mod sync_outcome;
mod volume_stats;
mod watch;
mod write_opts;

pub mod archive;
#[cfg(any(test, feature = "conformance"))]
pub mod conformance;
pub mod failpoint;
pub mod local;
#[cfg(any(test, feature = "test-backends"))]
pub mod memfs;
pub mod mount;
#[cfg(test)]
mod overrides;
pub mod remote;
pub mod unfinished;
pub mod walk;

pub use copy::CopyOutcome;
pub use dir_entry::DirEntry;
pub use fs::{
    ConfineRoot, ContentTraits, DeviceIdentity, EntryIdentity, FileIdentity, FileSystem,
    WriterHold, Writers, known_birth,
};
pub use given_up::{go_on, until_given_up};
pub use io::{AsyncReadSeek, AsyncWriteCommit, CommitOutcome};
pub use list_opts::{ListFields, ListOpts};
pub use local::LocalFs;
pub use mount::{MountLease, MountProvider, MountTable, MountTableConfig, TypedProvider, Vfs};
pub use null::NullFs;
pub use ops::{RemoveKind, RenameFlags};
pub use sync_outcome::{PendingBytes, SyncFsOutcome, SyncHandle};
pub use volume_stats::VolumeStats;
pub use watch::ChangeEvent;
pub use write_opts::{Mode, WriteOpts};
