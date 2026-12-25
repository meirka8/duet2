// SPDX-License-Identifier: MIT
//! `duet-types`: `VPath`, `MountId`, `EntryId`, `Metadata`, `Caps`,
//! `MetaPatch`, and the error taxonomy.
//!
//! This is the foundation crate every other Duet crate builds on
//! (design.md §8.1): "no deps beyond std/serde" in spirit — `bitflags` and
//! `thiserror` are the two narrow exceptions, both anticipated by
//! design.md's own §9.1/§9.3 sketches (`bitflags!` for [`Caps`],
//! ergonomic error variants for the taxonomy) and both zero-transitive-
//! weight, compile-time-only proc-macro crates with no runtime footprint.
//!
//! Nothing in this crate touches the filesystem, spawns a thread, or does
//! I/O — it is pure data and parsing, safe to use from any layer
//! (including `duet-ui`, per ADR-002's UI-framework-agnostic core).

mod caps;
mod container;
mod entry;
mod error;
mod meta;
mod mount;
mod numbers;
mod path;
mod pct;
mod size;

pub use caps::Caps;
pub use container::{ContainerMatch, ContainerStamp};
pub use entry::EntryId;
pub use error::{ErrorKind, Result, VfsError, errno};
pub use meta::{EntryKind, FileIdentity, FileKey, MetaPatch, Metadata, Timestamp};
pub use mount::{Authority, MountId, Scheme};
pub use numbers::{Numbers, numbers_last, numbers_on};
pub use path::{MAX_PARSE_NESTING, PathParseError, UnixPathBuf, VPath};
pub use size::write_byte_count;
