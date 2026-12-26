// SPDX-License-Identifier: MIT
//! Crash points for the data-safety suite (T-10.2.1, design.md §14.4).
//!
//! `docs/crash-safety.md` enumerates, per step kind, every point at which a
//! `SIGKILL` can land. Proving the invariant at each of those points needs
//! the kill to land *exactly* there, which a parent process timing a
//! `kill(2)` from outside cannot do. A crash point is the deterministic
//! alternative: a named call site that, when the running process was asked
//! to die there, sends itself a real `SIGKILL` -- no unwinding, no `Drop`,
//! no buffered-writer flush, exactly what the kernel leaves behind for any
//! other `kill -9`.
//!
//! # Zero cost, zero surface in a normal build
//!
//! Everything here is behind the `failpoints` Cargo feature. Without it
//! [`hit`] is an empty `#[inline(always)]` function, so the call sites
//! compile to nothing and a release binary contains no code that could
//! make it kill itself. Only `duet-ops`'s own test builds turn the feature
//! on (through its self dev-dependency).
//!
//! # Selecting a crash point
//!
//! With the feature on, the `DUET_FAILPOINT` environment variable, read
//! once per process, selects at most one point:
//!
//! ```text
//! DUET_FAILPOINT = <name> [ "@" <key> ] [ "#" <nth> ]
//! ```
//!
//! - `name` is the call site's name, e.g. `step.after_effect`.
//! - `key`, when given, must equal the call site's `key` argument -- by
//!   convention the step index for executor and journal points, a phase or
//!   `0` for backend points. Omitted, any key matches.
//! - `nth` (1-based, default 1) is which matching hit kills; earlier ones
//!   pass through. This is what lands a kill after the *n*-th unlink of a
//!   recursive delete.
//!
//! # Holding instead of killing
//!
//! With `DUET_FAILPOINT_HOLD=<dir>` also set, the selected point does not
//! kill: it creates `<dir>/reached` and blocks that thread until
//! `<dir>/release` exists (at most five minutes), then carries on. That is
//! how a root-only test freezes the process at a point while it does
//! something to the device underneath it.
//!
//! # Panicking instead
//!
//! With `DUET_FAILPOINT_PANIC` set, the selected point panics: a mistake in the
//! code there, which ends a step or a thread and not the process.

/// The system calls `local` acts as if the filesystem refused, below a
/// folder of one of these names: a mount of a filesystem without them needs
/// root, and the fallbacks are worth testing without.
#[cfg(any(test, feature = "failpoints"))]
#[derive(Debug, Clone, Copy, Default)]
pub struct Refused {
    /// Every flag of `renameat2` (`EINVAL`), as ntfs-3g does: below
    /// [`NO_RENAME_FLAGS`] or [`NO_FLAGS_NO_LINKS`].
    pub flags: bool,
    /// `linkat` made in place of a flagged rename (`ENOSYS`): below
    /// [`NO_FLAGS_NO_LINKS`].
    pub links: bool,
    /// Nothing, but inode numbers look like this to such a rename: below
    /// [`NO_FLAGS_OWN_NUMBERS`], [`NO_FLAGS_ONE_NUMBER`] or
    /// [`NO_FLAGS_CHANGING_NUMBERS`].
    pub numbers: Numbers,
}

/// See [`Refused::flags`].
#[cfg(any(test, feature = "failpoints"))]
pub const NO_RENAME_FLAGS: &str = "duet-no-rename-flags";

/// See [`Refused::links`].
#[cfg(any(test, feature = "failpoints"))]
pub const NO_FLAGS_NO_LINKS: &str = "duet-no-flags-no-links";

/// The inode numbers a driver gives.
#[cfg(any(test, feature = "failpoints"))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Numbers {
    #[default]
    PerFile,
    /// Every name its own, as libfuse does it unless the driver opts out
    /// (sshfs).
    PerName,
    /// All files the same.
    One,
    /// Another at every look.
    Changing,
}

/// See [`Refused::numbers`].
#[cfg(any(test, feature = "failpoints"))]
pub const NO_FLAGS_OWN_NUMBERS: &str = "duet-no-flags-own-numbers";

/// See [`Refused::numbers`].
#[cfg(any(test, feature = "failpoints"))]
pub const NO_FLAGS_ONE_NUMBER: &str = "duet-no-flags-one-number";

/// See [`Refused::numbers`].
#[cfg(any(test, feature = "failpoints"))]
pub const NO_FLAGS_CHANGING_NUMBERS: &str = "duet-no-flags-changing-numbers";

/// What is refused at `p`: decided by its folders' names, so tests that
/// share a process do not meet.
#[cfg(any(test, feature = "failpoints"))]
pub fn refused_calls(p: &duet_types::VPath) -> Refused {
    let path = crate::local::local_path(p).ok();
    let below = |folder: &str| {
        path.as_ref()
            .is_some_and(|p| p.iter().any(|name| name == folder))
    };
    let links = below(NO_FLAGS_NO_LINKS);
    let numbers = if below(NO_FLAGS_OWN_NUMBERS) {
        Numbers::PerName
    } else if below(NO_FLAGS_ONE_NUMBER) {
        Numbers::One
    } else if below(NO_FLAGS_CHANGING_NUMBERS) {
        Numbers::Changing
    } else {
        Numbers::PerFile
    };
    Refused {
        flags: links || numbers != Numbers::PerFile || below(NO_RENAME_FLAGS),
        links,
        numbers,
    }
}

/// Below a folder of this name [`late_error`] answers as a drive that says only at
/// the close that it could not keep what was written.
#[cfg(any(test, feature = "failpoints"))]
pub const LATE_ERRORS: &str = "duet-late-errors";

/// The same for a drive that says it to an `fsync` of the open file, and not at the
/// close: [`late_error_at_fsync`].
#[cfg(any(test, feature = "failpoints"))]
pub const LATE_AT_FSYNC: &str = "duet-late-at-fsync";

/// For a file below [`LATE_ERRORS`] with `lost-<errno>` in its name: that error.
///
/// # Errors
/// That one.
#[cfg(any(test, feature = "failpoints"))]
pub fn late_error(p: &duet_types::VPath) -> std::io::Result<()> {
    late_error_below(LATE_ERRORS, p)
}

/// [`late_error`] for a file below [`LATE_AT_FSYNC`].
///
/// # Errors
/// That one.
#[cfg(any(test, feature = "failpoints"))]
pub fn late_error_at_fsync(p: &duet_types::VPath) -> std::io::Result<()> {
    late_error_below(LATE_AT_FSYNC, p)
}

/// Whether `p` is on a drive as [`LATE_AT_FSYNC`] stands for.
#[cfg(any(test, feature = "failpoints"))]
pub fn is_told_at_fsync(p: &duet_types::VPath) -> bool {
    crate::local::local_path(p).is_ok_and(|path| path.iter().any(|name| name == LATE_AT_FSYNC))
}

#[cfg(any(test, feature = "failpoints"))]
fn late_error_below(folder: &str, p: &duet_types::VPath) -> std::io::Result<()> {
    let Ok(path) = crate::local::local_path(p) else {
        return Ok(());
    };
    if !path.iter().any(|name| name == folder) {
        return Ok(());
    }
    let errno = match path.to_str().and_then(|path| path.split_once("lost-")) {
        Some((_, why)) if why.starts_with("EIO") => libc::EIO,
        Some((_, why)) if why.starts_with("ENOSPC") => libc::ENOSPC,
        Some((_, why)) if why.starts_with("EDQUOT") => libc::EDQUOT,
        Some((_, why)) if why.starts_with("EINTR") => libc::EINTR,
        _ => return Ok(()),
    };
    Err(std::io::Error::from_raw_os_error(errno))
}

/// Marks a crash point. A no-op unless the crate was built with the
/// `failpoints` feature *and* `DUET_FAILPOINT` selects this `name`/`key`;
/// in that case the process `SIGKILL`s itself and this never returns.
#[cfg(not(feature = "failpoints"))]
#[inline(always)]
pub fn hit(_name: &'static str, _key: u64) {}

/// Marks a crash point. A no-op unless the crate was built with the
/// `failpoints` feature *and* `DUET_FAILPOINT` selects this `name`/`key`;
/// in that case the process `SIGKILL`s itself and this never returns.
#[cfg(feature = "failpoints")]
pub fn hit(name: &'static str, key: u64) {
    imp::hit(name, key);
}

#[cfg(feature = "failpoints")]
mod imp {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Spec {
        name: String,
        key: Option<u64>,
        nth: u64,
        seen: AtomicU64,
    }

    /// Parses `name[@key][#nth]`. A malformed spec panics rather than
    /// being ignored: a crash-injection run that silently injects nothing
    /// would report a pass it has not earned.
    fn parse(raw: &str) -> Spec {
        let (rest, nth) = match raw.rsplit_once('#') {
            Some((rest, nth)) => (
                rest,
                nth.parse::<u64>()
                    .unwrap_or_else(|_| panic!("DUET_FAILPOINT: bad hit count in {raw:?}")),
            ),
            None => (raw, 1),
        };
        assert!(nth >= 1, "DUET_FAILPOINT: hit count is 1-based in {raw:?}");
        let (name, key) = match rest.split_once('@') {
            Some((name, key)) => (
                name,
                Some(
                    key.parse::<u64>()
                        .unwrap_or_else(|_| panic!("DUET_FAILPOINT: bad key in {raw:?}")),
                ),
            ),
            None => (rest, None),
        };
        assert!(!name.is_empty(), "DUET_FAILPOINT: empty name in {raw:?}");
        Spec {
            name: name.to_string(),
            key,
            nth,
            seen: AtomicU64::new(0),
        }
    }

    fn spec() -> Option<&'static Spec> {
        static SPEC: OnceLock<Option<Spec>> = OnceLock::new();
        SPEC.get_or_init(|| {
            std::env::var("DUET_FAILPOINT")
                .ok()
                .filter(|raw| !raw.is_empty())
                .map(|raw| parse(&raw))
        })
        .as_ref()
    }

    pub(super) fn hit(name: &'static str, key: u64) {
        let Some(spec) = spec() else {
            return;
        };
        if spec.name != name || spec.key.is_some_and(|wanted| wanted != key) {
            return;
        }
        if spec.seen.fetch_add(1, Ordering::SeqCst) + 1 != spec.nth {
            return;
        }
        if let Some(dir) = std::env::var_os("DUET_FAILPOINT_HOLD") {
            let dir = std::path::PathBuf::from(dir);
            std::fs::write(dir.join("reached"), b"").expect("DUET_FAILPOINT_HOLD: write marker");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
            while !dir.join("release").exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            return;
        }
        if std::env::var_os("DUET_FAILPOINT_PANIC").is_some() {
            panic!("the test asked for it at {name}");
        }
        // A real SIGKILL to ourselves: the kernel tears the process down
        // with whatever is in the page cache and nothing else -- no
        // destructor, no flush, no journal record this thread had not yet
        // handed to `write(2)`.
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
        // Signal delivery is asynchronous with respect to this thread's
        // next instruction; never let it take one more step of real work.
        loop {
            std::thread::park();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::parse;

        #[test]
        fn parses_a_bare_name() {
            let spec = parse("step.after_effect");
            assert_eq!(spec.name, "step.after_effect");
            assert_eq!(spec.key, None);
            assert_eq!(spec.nth, 1);
        }

        #[test]
        fn parses_key_and_hit_count() {
            let spec = parse("vfs.remove_recursive.unlinked@0#3");
            assert_eq!(spec.name, "vfs.remove_recursive.unlinked");
            assert_eq!(spec.key, Some(0));
            assert_eq!(spec.nth, 3);
        }

        #[test]
        #[should_panic(expected = "bad key")]
        fn rejects_a_non_numeric_key() {
            parse("step.after_effect@two");
        }
    }
}
