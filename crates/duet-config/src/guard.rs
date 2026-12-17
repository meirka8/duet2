// SPDX-License-Identifier: MIT
//! The UI-thread guard for config files: `duet-vfs`'s T-3.1.6 guard
//! (`duet_vfs::local::guard`), mirrored here because this crate reads and
//! writes with `std::fs` directly and sits below `duet-vfs`, so the vfs
//! guard never sees its I/O.
//!
//! The shell marks its UI thread once, at startup, after it has loaded
//! every config document it needs synchronously ([`mark_ui_thread`]).
//! From then on every read, write and migration backup in this crate
//! calls [`assert_not_ui_thread`] first, which panics on that thread in a
//! debug build. A release build compiles the check away (`debug_assert!`).

use std::cell::Cell;

thread_local! {
    static IS_UI_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Marks the calling thread as the UI thread: config I/O on it panics in
/// a debug build from now on. Idempotent.
pub fn mark_ui_thread() {
    IS_UI_THREAD.with(|f| f.set(true));
}

/// Clears the calling thread's mark (tests that arm the guard for a
/// stretch of a shared harness thread).
pub fn unmark_ui_thread() {
    IS_UI_THREAD.with(|f| f.set(false));
}

/// `true` if the calling thread is marked as the UI thread.
pub fn is_ui_thread() -> bool {
    IS_UI_THREAD.with(Cell::get)
}

/// Called before every blocking file operation in this crate. Panics in a
/// debug build when the calling thread is marked as the UI thread.
#[inline(always)]
pub(crate) fn assert_not_ui_thread(path: &std::path::Path) {
    debug_assert!(
        !is_ui_thread(),
        "config file I/O on the UI thread ({}): load it before the window \
         opens, or on the core runtime",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Unmark;
    impl Drop for Unmark {
        fn drop(&mut self) {
            unmark_ui_thread();
        }
    }

    #[test]
    fn an_unmarked_thread_reads_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 1\n").unwrap();
        assert!(!is_ui_thread());
        crate::settings::load(&path).unwrap();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "config file I/O on the UI thread")]
    fn a_read_on_the_marked_thread_panics() {
        let _unmark = Unmark;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 1\n").unwrap();
        mark_ui_thread();
        let _ = crate::settings::load(&path);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "config file I/O on the UI thread")]
    fn a_write_on_the_marked_thread_panics() {
        let _unmark = Unmark;
        let dir = tempfile::tempdir().unwrap();
        mark_ui_thread();
        let _ = crate::atomic_write(&dir.path().join("x.toml"), "x");
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "config file I/O on the UI thread")]
    fn a_mask_history_read_on_the_marked_thread_panics() {
        let _unmark = Unmark;
        let dir = tempfile::tempdir().unwrap();
        mark_ui_thread();
        let _ = crate::mask_history::load(&dir.path().join("mask_history.toml"));
    }

    #[test]
    fn unmarking_clears_the_flag() {
        let _unmark = Unmark;
        mark_ui_thread();
        assert!(is_ui_thread());
        unmark_ui_thread();
        assert!(!is_ui_thread());
    }
}
