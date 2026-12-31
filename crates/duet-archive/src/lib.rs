// SPDX-License-Identifier: MIT
//! Archives as read-only filesystems (T-6.1.2, FR-VFS-02/06, ADR-008).
//!
//! The framework every archive format plugs into:
//! - [`ArchiveFormat`]: what a format implements -- probe (magic bytes,
//!   then extension), parse headers into an [`IndexBuilder`], open a member
//!   stream;
//! - [`MemberPath`]: the one sanitiser all member names go through
//!   (traversal, absolute and drive-prefixed names, NUL, backslashes,
//!   overlong and over-deep paths), with CP437/UTF-8 decoding;
//! - [`ArchiveLimits`]: caps on members, name bytes, declared size,
//!   compression ratio and path shape, enforced while the index is built;
//! - [`ArchiveIndex`]: the in-memory tree, its duplicate/conflict policy and
//!   in-archive-only symlink resolution;
//! - [`ArchiveFs`]: the read-only [`duet_vfs::FileSystem`] over an index,
//!   with the read-only capability profile;
//! - [`ArchiveProvider`] and [`Formats`]: registration with the mount table
//!   (`duet_vfs::MountTable`), which owns lifetime, nesting and spilling.
//!
//! Formats: [`ar`], [`zip`] (read), [`tar`] (plain, gzip, bzip2, xz,
//! zstd), `sevenz` (7z, read), [`deb`], [`rpm`], [`iso`], [`cab`]. Under way:
//! `rar` (its headers), unpacked by installed programs that `sandbox` shuts
//! off from everything but the archive. Writing into archives comes with
//! T-6.1.10.
//!
//! No `gpui` here (ADR-002); parsing runs on the core runtime.

pub mod ar;
#[cfg(feature = "cab")]
pub mod cab;
pub mod container;
mod cpio;
pub mod deb;
mod format;
mod fs;
pub mod index;
pub mod io;
pub mod iso;
mod limits;
mod links;
pub mod member;
#[cfg(feature = "rar")]
pub mod rar;
mod raw;
mod registry;
pub mod rpm;
#[cfg(feature = "rar")]
pub mod sandbox;
#[cfg(feature = "sevenz")]
pub mod sevenz;
mod sfx;
mod solid;
mod sum;
pub mod tar;
pub mod zip;

pub use format::{ArchiveFormat, ArchiveProvider, ParseMode, Probe};
pub use fs::ArchiveFs;
pub use index::{
    ArchiveIndex, FileMember, IndexBuilder, LookupError, MemberMeta, NodeId, RawKind, RawMember,
    Rejected,
};
pub use limits::ArchiveLimits;
pub use member::{MemberPath, NameEncoding, NameOptions, RejectReason};
pub use registry::{Formats, has_extension};
pub use solid::budget::a_decoder_waits;

/// Registers every built-in format with `table` under `limits`.
pub fn register_builtin(
    table: &duet_vfs::MountTable,
    limits: ArchiveLimits,
) -> duet_types::Result<()> {
    Formats::builtin().register_all(table, limits)
}
