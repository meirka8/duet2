// SPDX-License-Identifier: MIT
//! The mount table and the router (T-6.1.1, FR-VFS-01/05, design.md §9.1).
//!
//! - [`MountTable`] maps each [`duet_types::MountId`] to the filesystem
//!   serving it. Roots (`file:`, a remote host) are registered; nested
//!   mounts (`zip:` on a file in another mount) are opened by the
//!   [`MountProvider`] registered for their scheme, kept open by
//!   [`MountLease`]s, torn down at the last one, and nested at most
//!   `vfs.max_nesting` deep.
//! - [`Vfs`] is a [`crate::FileSystem`] that routes every call to the
//!   backend of its path's mount, opening nested mounts on demand.
//!
//! Paths need no registry to be written or read: a nested [`duet_types::VPath`]
//! carries its whole chain (`zip:sftp://host/srv/a.zip!/docs/x.txt`), so
//! display and parsing live in `duet-types` and round-trip without a live
//! table.

mod blocking;
mod busy;
mod canon;
mod drift;
mod errand;
mod leased;
mod pinned;
mod provider;
mod router;
mod scratch;
mod secrets;
mod spill;
mod sums;
mod table;
mod verify;

pub use blocking::{BlockingSource, Cancelled};
pub use busy::{BusyGuard, BusyMount};
pub use canon::{canonical_mount, canonical_path};
pub use drift::{container_stamp, ctime_drifts};
pub use errand::{Waiting, Working, not_read, set_out, why_not_read};
pub use pinned::ArchiveChanged;
pub use provider::{
    CancelToken, MountOptions, MountProvider, MountSource, OpenPhase, OpenProgress,
    OpenProgressSnapshot, ParsedIndex, Secret, SecretSource, TypedProvider,
};
pub use router::Vfs;
pub use scratch::{ScratchFile, ScratchSpace};
pub use secrets::PasswordCache;
pub use spill::{
    CacheDirProblem, CacheDirRefused, default_spill_root, host_tag as spill_host_tag,
    sweep_stale as sweep_stale_spills,
};
pub use table::{
    DEFAULT_INDEX_CACHE, DEFAULT_INDEX_CACHE_BYTES, DEFAULT_MAX_NESTING, LiveMount, MountLease,
    MountTable, MountTableConfig,
};
