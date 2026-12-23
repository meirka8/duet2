// SPDX-License-Identifier: MIT
//! Clipboard, DnD, trash, mounts, D-Bus, polkit helper client, portals.
//!
//! Phase 2 (T-2.1.1) skeleton: this crate compiles as an empty workspace
//! member. Trait and type definitions land in their own dedicated Phase 2
//! tasks (see documentation/task.md) -- this file is intentionally close to
//! empty until then.
//!
//! T-5.3.1 is the first tenant: [`trash`], the full freedesktop trash-spec
//! implementation (design.md §9.10, FR-CFG-07) `duet_ops::deleter` calls
//! into to decide where a trashed file's content and `.trashinfo` sidecar
//! actually go. T-5.3.2 phase 1 adds the read side to the same module:
//! `trash::list_trash_entries` enumerates what's already there, for
//! `duet_ops::trash_restore`'s restore/purge planners. T-5.3.3 adds
//! [`clipboard`]: the file clipboard's wire formats (`text/uri-list` and
//! the GNOME/KDE cut markers), encode and decode only -- the transport is
//! `duet-ui`'s, through the vendored gpui's data device. T-5.1.8 adds
//! [`access`]: `rm`'s "is this file write-protected?" check, which a
//! permanent delete asks about before it removes anything. T-6.1.14 adds
//! [`mounts`]: the drive list behind the drive bar (udisks2 over zbus,
//! `/proc/self/mountinfo`, GVFS) with mount, unmount and eject.

pub mod access;
pub mod clipboard;
pub mod mounts;
pub mod trash;
