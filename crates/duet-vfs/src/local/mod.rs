// SPDX-License-Identifier: MIT
//! Local FileSystem backend(s). Populated starting Phase 3 (local) / Phase 6 (archive) / Phase 7 (remote).
//!
//! # Architecture note: blocking-in-async, guarded rather than offloaded
//!
//! Every `FileSystem` method is `async` (via `#[async_trait]`), but the
//! actual syscalls this module issues (`getdents64`, `statx`, `openat`,
//! ...) are ordinary blocking Linux syscalls, called *inline* inside the
//! `async fn`/`Stream::poll` bodies rather than dispatched to a background
//! thread pool from within this crate. That dispatch — "which executor
//! thread is a `LocalFs` call allowed to run on" — is a decision that
//! belongs to whatever runs the ops engine/index layer above `duet-vfs`
//! (a later task), not to the backend itself, which has no opinion on the
//! host application's executor.
//!
//! What this module *does* own is making "never on the UI thread"
//! (NFR-02, T-3.1.6) a checked invariant rather than an unenforced
//! convention: every blocking call site in this module calls
//! [`guard::assert_not_ui_thread`] first, which `debug_assert!`s that the
//! calling thread hasn't been flagged via [`guard::mark_ui_thread`] (a call
//! the shell layer is expected to make, once, on GPUI's actual UI thread —
//! nothing in `duet-vfs` calls it itself). See `guard`'s module doc comment
//! for the full mechanism and the zero-release-overhead argument.

mod beneath;
mod cachestat;
mod close;
mod fs;
mod guard;
mod meta;
mod norepl;
mod pathutil;
mod probe;
mod readdir;
mod rw;
mod settle;
mod statx;
mod submount;
mod traverse;
mod umask;
mod writers;

pub use beneath::NeverKnownAgain;
pub(crate) use close::kept_so_far;
pub use close::{close_written, flush_written, was_not_kept};
pub use fs::{LocalFs, raise_open_file_limit};
pub use guard::{assert_not_ui_thread, is_ui_thread, mark_ui_thread, unmark_ui_thread};
pub use norepl::{SCRATCH as LINK_NUMBERS_SCRATCH, set_aside_for};
#[cfg(test)]
pub(crate) use pathutil::partial_sibling_name;
pub use pathutil::{local_path, same_folder};
pub use probe::{FsKind, FsProps, births_change, changes_may_bypass_inotify, is_damaged};
pub use settle::{device_has_name, device_label, device_uuid, ext_has_a_journal, is_a_link};
pub use statx::{device_is_mounted, mount_exists};
pub use umask::umask;
