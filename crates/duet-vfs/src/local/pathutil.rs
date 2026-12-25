//! Path/error plumbing shared by every `local` submodule: `VPath` <-> real
//! OS path conversion, and classifying `rustix` errors into `VfsError`.
//!
//! Grows incrementally as later `T-3.1.x` submodules need more (temp
//! -sibling naming for T-3.1.4, xattr helpers for T-3.1.5, ...) rather than
//! speculatively up front, so nothing here sits unused/untested between
//! commits.

use std::ffi::OsStr;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use duet_types::{ErrorKind, Result, VPath, VfsError};

/// The real absolute OS path a local `VPath` addresses: the **only** way
/// from a [`VPath`] to a path a system call may be given
/// (`scripts/check-local-path.sh` enforces it).
///
/// A path in any other mount is refused, in release builds too. Its inner
/// path is a path *inside* that mount: taken for a local one,
/// `zip:file:///a.zip!/etc/hosts` would act on the real `/etc/hosts`.
/// `LocalFs` resolves every path it is given through this.
///
/// For a local path the mapping is direct and lossless: `UnixPathBuf` is
/// already `/`-separated absolute text, which is exactly what a `Path` on
/// Linux is. (A name that is not UTF-8 never gets into a `VPath` intact in
/// the first place; code that must handle one keeps the OS `Path` it came
/// from.)
///
/// # Errors
/// [`ErrorKind::Fatal`] for a path that is not in the `file:` mount.
pub fn local_path(p: &VPath) -> Result<PathBuf> {
    check_local(p)?;
    Ok(PathBuf::from(p.inner().as_str()))
}

/// Whether the local folders `a` and `b` are one, told by their paths alone,
/// for a drive that does not number its files. They are if they have one path
/// once every symlink is resolved, and are not if those paths are on one mount
/// and differ in more than case. `None`: it cannot be told (a folder can be at
/// two paths of different mounts, by a bind mount). Blocks on the filesystem.
///
/// `Some(false)` is no strict proof: a driver can show one folder under two
/// names that are no symlinks (DOS short names, a driver that follows links
/// itself), and those count as two.
pub fn same_folder(a: &VPath, b: &VPath) -> Option<bool> {
    super::guard::assert_not_ui_thread();
    let real = |p: &VPath| std::fs::canonicalize(local_path(p).ok()?).ok();
    let (a, b) = (real(a)?, real(b)?);
    if a == b {
        return Some(true);
    }
    let mount = |p: &PathBuf| super::statx::device_of(rustix::fs::CWD, p).ok()?.1;
    let folded = |p: &PathBuf| Some(p.to_str()?.to_lowercase());
    let two = mount(&a)? == mount(&b)? && folded(&a)? != folded(&b)?;
    two.then_some(false)
}

/// [`local_path`]'s refusal alone, for a call that must refuse a foreign
/// path before it does (or declines) anything else.
///
/// # Errors
/// [`ErrorKind::Fatal`] for a path that is not in the `file:` mount.
pub fn check_local(p: &VPath) -> Result<()> {
    if p.mount().is_local() {
        return Ok(());
    }
    Err(Box::new(
        VfsError::new(ErrorKind::Fatal, "not a local path; nothing was done")
            .with_path(p.clone())
            // No drive was asked for anything.
            .with_source(std::io::Error::from(rustix::io::Errno::XDEV)),
    ))
}

/// Classifies a `rustix::io::Errno` into a `VfsError`, attaching `path` and
/// a human-readable message that includes which syscall failed (so error
/// text in logs/the conflict UI says *what* failed, not just *that* it
/// did).
pub fn rustix_err(op: &str, path: &VPath, err: rustix::io::Errno) -> Box<VfsError> {
    let kind = ErrorKind::from_errno(err.raw_os_error());
    Box::new(
        VfsError::new(kind, format!("{op}: {err}"))
            .with_path(path.clone())
            .with_source(std::io::Error::from(err)),
    )
}

/// Classifies a `std::io::Error` into a `VfsError` with a path attached and
/// the syscall name in the message, mirroring [`rustix_err`] for the
/// (fewer, in `local`) call sites that go through `std::fs`/`std::io`
/// rather than a raw `rustix` call directly.
pub fn io_err(op: &str, path: &VPath, err: std::io::Error) -> Box<VfsError> {
    let kind = ErrorKind::from_io_error(&err);
    Box::new(
        VfsError::new(kind, format!("{op}: {err}"))
            .with_path(path.clone())
            .with_source(err),
    )
}

/// Splits an absolute [`Path`] into `(parent, file_name)`. `None` for the
/// root path or any path with no file-name component — every `LocalFs`
/// mutation needs a parent to operate `*at`-relative to (T-3.1.3's
/// no-path-re-resolution discipline).
#[cfg(test)]
pub fn split_parent(path: &Path) -> Option<(&Path, &OsStr)> {
    let parent = path.parent()?;
    let name = path.file_name()?;
    Some((parent, name))
}

/// A short, collision-avoidant suffix for `.duet-partial-<rand>-<name>`
/// sibling files (T-3.1.4). Not cryptographically strong -- a colliding
/// name just fails the `O_EXCL` create it's used with (see
/// `local::rw::open_write`), so weakness here is not a safety hole, only a
/// (vanishingly unlikely) retry cost that isn't even implemented because
/// it's never been observed to matter.
fn random_suffix() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tid = format!("{:?}", std::thread::current().id());
    let pid = std::process::id();
    // FNV-1a-ish mix -- collision-avoidance only, not a cryptographic
    // requirement (see doc comment above).
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in nanos
        .to_le_bytes()
        .iter()
        .chain(tid.as_bytes())
        .chain(pid.to_le_bytes().iter())
    {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    format!("{h:016x}")
}

/// Builds the `.duet-partial-<rand>-<name>` sibling name for
/// `dest_file_name`, per design.md §9.3's journal contract
/// (`docs/crash-safety.md`): a crash-visible marker name, distinguishable
/// at a glance from a real file, sitting next to the real destination so
/// both survive/vanish together under the same directory's durability.
pub fn partial_sibling_name(dest_file_name: &OsStr) -> std::ffi::OsString {
    let mut s = std::ffi::OsString::from(".duet-partial-");
    s.push(random_suffix());
    s.push("-");
    s.push(dest_file_name);
    s
}

/// `true` if `name` looks like one of our own `.duet-partial-*` sibling
/// files. `#[cfg(test)]`-only today (used to assert no stray partial is
/// left behind after a successful commit) -- a future stale-partial sweep
/// is the anticipated non-test consumer, not yet built, so this stays
/// test-only rather than shipping unreachable `pub` API.
#[cfg(test)]
pub fn is_partial_name(name: &str) -> bool {
    name.starts_with(".duet-partial-")
}

#[cfg(test)]
mod tests {
    use super::*;
    use duet_types::UnixPathBuf;

    #[test]
    fn local_path_maps_local_vpath_directly() {
        let vp = VPath::local(UnixPathBuf::new("/a/b/c").unwrap());
        assert_eq!(local_path(&vp).unwrap(), PathBuf::from("/a/b/c"));
    }

    #[test]
    fn folders_are_told_apart_only_if_their_paths_prove_it() {
        let temp = tempfile::TempDir::new().unwrap();
        let at = |name: &str| {
            let path = temp.path().join(name);
            VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap())
        };
        for name in ["a", "A", "b"] {
            std::fs::create_dir(temp.path().join(name)).unwrap();
        }
        std::os::unix::fs::symlink("a", temp.path().join("link")).unwrap();
        // (Before Linux 5.8 there is no mount id, and so no proof.)
        let known = super::super::statx::device_of(rustix::fs::CWD, temp.path())
            .unwrap()
            .1
            .is_some();
        let two = known.then_some(false);
        assert_eq!(same_folder(&at("a"), &at("b")), two);
        assert_eq!(same_folder(&at("a"), &at("link")), Some(true));
        assert_eq!(same_folder(&at("a"), &at("A")), None);
        assert_eq!(same_folder(&at("a"), &at("missing")), None);
        let proc = VPath::local(UnixPathBuf::new("/proc").unwrap());
        assert_eq!(same_folder(&at("a"), &proc), None);
    }

    #[test]
    fn local_path_refuses_every_other_mount() {
        for text in [
            "zip:file:///a.zip!/etc/hosts",
            "zip:file:///a.zip!/",
            "tar:zip:file:///a.zip!/b.tar!/etc/hosts",
            "sftp://host/etc/hosts",
            // `file:` with a host is another machine's file.
            "file://host/etc/hosts",
        ] {
            let p: VPath = text.parse().unwrap();
            let err = local_path(&p).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Fatal, "{text}");
            assert_eq!(err.path(), Some(&p), "{text}");
            assert!(err.to_string().contains("not a local path"), "{err}");
        }
    }

    #[test]
    fn rustix_err_classifies_and_attaches_path() {
        let vp = VPath::local(UnixPathBuf::new("/missing").unwrap());
        let err = rustix_err("openat", &vp, rustix::io::Errno::NOENT);
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert_eq!(err.path(), Some(&vp));
    }

    #[test]
    fn io_err_classifies_and_attaches_path() {
        let vp = VPath::local(UnixPathBuf::new("/missing").unwrap());
        let err = io_err(
            "open",
            &vp,
            std::io::Error::from(std::io::ErrorKind::NotFound),
        );
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert_eq!(err.path(), Some(&vp));
    }

    #[test]
    fn split_parent_splits_a_normal_path() {
        let (parent, name) = split_parent(Path::new("/a/b/c.txt")).unwrap();
        assert_eq!(parent, Path::new("/a/b"));
        assert_eq!(name, OsStr::new("c.txt"));
    }

    #[test]
    fn split_parent_is_none_for_root() {
        assert!(split_parent(Path::new("/")).is_none());
    }

    #[test]
    fn partial_sibling_name_embeds_the_real_name_and_marker() {
        let name = partial_sibling_name(OsStr::new("report.pdf"));
        let name = name.to_str().unwrap();
        assert!(name.starts_with(".duet-partial-"));
        assert!(name.ends_with("-report.pdf"));
        assert!(is_partial_name(name));
    }

    #[test]
    fn partial_sibling_names_are_distinct_across_calls() {
        let a = partial_sibling_name(OsStr::new("x"));
        let b = partial_sibling_name(OsStr::new("x"));
        assert_ne!(a, b);
    }

    #[test]
    fn is_partial_name_rejects_ordinary_names() {
        assert!(!is_partial_name("report.pdf"));
        assert!(!is_partial_name(".hidden"));
    }
}
