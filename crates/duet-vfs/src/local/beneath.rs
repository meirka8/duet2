//! Where a `LocalFs` call acts, and resolving it beneath a root without
//! following a symlink on the way (the symlink-swap guard).
//!
//! # The problem
//!
//! A job is planned from a listing: the planner (or a flat listing such as
//! the branch view) saw `/p/sub/x`, with `sub` a real folder. If `sub` is
//! replaced by a symbolic link to `/elsewhere` before the job's system
//! call runs, a call made by full path (`unlinkat(AT_FDCWD,
//! "/p/sub/x")`) follows the link and acts on `/elsewhere/x`. A job can
//! wait in the queue, at a prompt or behind a pause for as long as the
//! user likes, so this window is not milliseconds.
//!
//! # The guard
//!
//! [`crate::FileSystem::confined`] hands out a view of `LocalFs` that
//! knows the folders a job works in (its *roots*: the folders its sources
//! were listed in, its destination folder). For a path strictly below a
//! root, the folder that holds the entry is opened relative to the root
//! with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
//! RESOLVE_NO_MAGICLINKS)` -- where the kernel has no `openat2` (before
//! 5.6, or a sandbox that refuses it), one `openat(O_PATH | O_DIRECTORY |
//! O_NOFOLLOW)` per folder -- and the call then acts on the entry's name
//! relative to that descriptor (`unlinkat(dir, name)`, `renameat2`,
//! `mkdirat`, ...). A symlink, or anything but a folder, in place of a
//! folder between the root and the entry fails the call with
//! [`ErrorKind::Fatal`] and touches nothing.
//!
//! The last component keeps exactly the meaning it has without the guard
//! (`unlinkat` removes a symlink there, `stat(follow: true)` follows one),
//! and the root itself is opened by its path, symlinks and all: the user
//! chose that folder, as it is now. A path that is the root itself, or is
//! below no root, is resolved by its path as before.
//!
//! Calls the kernel only offers by path (extended attributes,
//! `statvfs`) are made through `/proc/self/fd/<dir>/<name>`, which names
//! the opened folder and so cannot be redirected either.
//!
//! # What it does not cover
//!
//! - A root swapped for a symlink: it is opened by path. The device
//!   anchors (`duet-ops`'s `anchor` module) notice a destination folder
//!   that moved to another drive, not one that moved on the same drive.
//! - Between resolving the folder and acting in it, the folder itself can
//!   be renamed away (it is the same folder, wherever it now is): the
//!   call acts in the folder that was listed, which may now sit outside
//!   the root. Nothing outside that folder is touched.
//! - Without `/proc` mounted, the by-path-only calls of a confined path
//!   fail rather than fall back to the unguarded path.

use std::ffi::OsStr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use duet_types::{ErrorKind, Result, UnixPathBuf, VPath, VfsError};
use rustix::fs::{self, CWD, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;

use super::pathutil::{local_path, rustix_err};

/// Where one `LocalFs` call acts: an entry name relative to an open folder
/// descriptor, or (unguarded) an absolute path.
#[derive(Debug, Clone)]
pub struct Loc {
    /// The folder `name` is in; `None`: `name` is an absolute path.
    dir: Option<Arc<OwnedFd>>,
    name: PathBuf,
}

impl Loc {
    /// `p` by its absolute path, as `LocalFs` resolves it without a guard.
    ///
    /// # Errors
    /// `Fatal` for a path in any mount but `file:` ([`local_path`]).
    pub fn by_path(p: &VPath) -> Result<Loc> {
        Ok(Loc {
            dir: None,
            name: local_path(p)?,
        })
    }

    /// The descriptor the `*at` calls take: the folder, or `AT_FDCWD`.
    pub fn dirfd(&self) -> BorrowedFd<'_> {
        match &self.dir {
            Some(fd) => fd.as_fd(),
            None => CWD,
        }
    }

    /// What the `*at` calls resolve relative to [`Self::dirfd`]: the
    /// entry's name, or its absolute path.
    pub fn name(&self) -> &Path {
        &self.name
    }

    /// `true` when the entry is named relative to an opened folder: a job's
    /// path below one of its roots.
    pub fn is_beneath(&self) -> bool {
        self.dir.is_some()
    }

    /// A path for the calls the kernel only offers by path: the absolute
    /// path, or `/proc/self/fd/<dir>/<name>` for an entry beneath a root
    /// (the folder that was opened, wherever it now is). Such a path names
    /// this `Loc`'s descriptor: use it only while the `Loc` is alive.
    pub fn path(&self) -> PathBuf {
        match &self.dir {
            Some(fd) => {
                let mut p = PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
                p.push(&self.name);
                p
            }
            None => self.name.clone(),
        }
    }

    /// The entry's folder and the entry's name in it, as `(folder, name)`:
    /// the opened folder for an entry beneath a root, or the parent opened
    /// by path (`O_RDONLY | O_DIRECTORY`, following symlinks as a full-path
    /// call would). `None` for the filesystem root, which has no parent.
    pub fn split(&self, p: &VPath) -> Result<Option<(Arc<OwnedFd>, PathBuf)>> {
        if let Some(fd) = &self.dir {
            return Ok(Some((Arc::clone(fd), self.name.clone())));
        }
        let (Some(parent), Some(name)) = (self.name.parent(), self.name.file_name()) else {
            return Ok(None);
        };
        let fd = fs::openat(
            CWD,
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| rustix_err("openat(parent)", p, e))?;
        Ok(Some((Arc::new(fd), PathBuf::from(name))))
    }
}

/// The roots of a confined view, as local paths. Built once per view.
#[derive(Debug, Clone, Default)]
pub struct Roots(Vec<Root>);

/// One root: its path and, when known, the folder it must still be
/// (`st_dev`, `st_ino` of what the path resolves to).
#[derive(Debug, Clone)]
struct Root {
    path: UnixPathBuf,
    identity: Option<(u64, u64)>,
}

impl Roots {
    /// No roots: every path by its path (`LocalFs` itself).
    pub const EMPTY: Roots = Roots(Vec::new());

    /// The local roots among `roots` (others belong to other backends).
    pub fn new(roots: &[crate::ConfineRoot]) -> Roots {
        let mut out: Vec<Root> = roots
            .iter()
            .filter(|r| r.path.mount().is_local())
            .map(|r| Root {
                path: r.path.inner().clone(),
                identity: r.identity.and_then(|id| id.dev.zip(id.ino)),
            })
            .collect();
        out.sort_by(|a, b| (a.path.as_str(), a.identity).cmp(&(b.path.as_str(), b.identity)));
        // One entry per path; an identity, when any of its entries has
        // one, is kept.
        out.dedup_by(|later, kept| {
            if later.path == kept.path {
                kept.identity = kept.identity.or(later.identity);
                true
            } else {
                false
            }
        });
        Roots(out)
    }

    /// Where `p` is acted on: beneath the deepest root it is strictly
    /// below, or by its path when it is below none (or is a root). A path
    /// in another mount is refused, whatever the roots.
    pub fn resolve(&self, p: &VPath) -> Result<Loc> {
        super::pathutil::check_local(p)?;
        if self.0.is_empty() {
            return Loc::by_path(p);
        }
        // A root itself is the folder (or entry) the caller named: by its
        // path, even when it is below another root.
        if self.0.iter().any(|r| r.path == *p.inner()) {
            return Loc::by_path(p);
        }
        let comps: Vec<&str> = p.inner().components().collect();
        let Some((root, depth)) = self
            .0
            .iter()
            .filter_map(|r| {
                let rc: Vec<&str> = r.path.components().collect();
                (rc.len() < comps.len() && comps[..rc.len()] == rc[..]).then_some((r, rc.len()))
            })
            .max_by_key(|(_, depth)| *depth)
        else {
            return Loc::by_path(p);
        };
        let below = &comps[depth..];
        let (name, folders) = below.split_last().expect("strictly below the root");
        resolve_beneath(root, folders, name, p)
    }
}

/// `openat2` turned out not to be there (`ENOSYS`) or to be refused by a
/// sandbox; every later resolution walks instead.
static NO_OPENAT2: AtomicBool = AtomicBool::new(false);

fn resolve_beneath(root: &Root, folders: &[&str], name: &str, p: &VPath) -> Result<Loc> {
    super::guard::assert_not_ui_thread();
    if folders.contains(&"..") || *name == *".." {
        return Err(refused(p, "the path climbs out of its folder (\"..\")"));
    }
    let root_fd = fs::openat(
        CWD,
        root.path.as_str(),
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| rustix_err("openat(root)", p, e))?;
    if let Some((dev, ino)) = root.identity {
        let st = fs::fstat(&root_fd).map_err(|e| rustix_err("fstat(root)", p, e))?;
        if (st.st_dev, st.st_ino) != (dev, ino) {
            return Err(refused(
                p,
                "the folder the job works in has been replaced since the job \
                 was planned",
            ));
        }
    }
    let dir = if folders.is_empty() {
        root_fd
    } else {
        open_folders(&root_fd, folders).map_err(|e| folder_err(p, e))?
    };
    Ok(Loc {
        dir: Some(Arc::new(dir)),
        name: PathBuf::from(OsStr::from_bytes(name.as_bytes())),
    })
}

/// Opens `folders` (relative to `root`, no `..`) as an `O_PATH` folder
/// descriptor without following a symlink in any of them.
fn open_folders(root: &OwnedFd, folders: &[&str]) -> std::result::Result<OwnedFd, Errno> {
    if !NO_OPENAT2.load(Ordering::Relaxed) {
        let rel = folders.join("/");
        match fs::openat2(
            root,
            rel.as_str(),
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        ) {
            Err(Errno::NOSYS | Errno::PERM | Errno::TOOBIG) => {
                NO_OPENAT2.store(true, Ordering::Relaxed);
            }
            // `EAGAIN`: a concurrent rename anywhere on the system made the
            // kernel's lookup unsure; walking is as safe and never asks
            // to be retried.
            Err(Errno::AGAIN) => {}
            other => return other,
        }
    }
    walk_folders(root, folders)
}

/// The fallback: one `openat(O_PATH | O_DIRECTORY | O_NOFOLLOW)` per
/// folder. `O_NOFOLLOW` with `O_PATH` would open a symlink itself, and
/// `O_DIRECTORY` then refuses it (`ENOTDIR`); the `fstat` makes certain.
fn walk_folders(root: &OwnedFd, folders: &[&str]) -> std::result::Result<OwnedFd, Errno> {
    let mut cur: Option<OwnedFd> = None;
    for folder in folders {
        let at: BorrowedFd<'_> = cur.as_ref().map_or(root.as_fd(), |fd| fd.as_fd());
        let next = fs::openat(
            at,
            *folder,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let st = fs::fstat(&next)?;
        if fs::FileType::from_raw_mode(st.st_mode) != fs::FileType::Directory {
            return Err(Errno::LOOP);
        }
        cur = Some(next);
    }
    match cur {
        Some(fd) => Ok(fd),
        // Not `dup`, which a program started meanwhile would inherit.
        None => rustix::io::fcntl_dupfd_cloexec(root, 0),
    }
}

/// Opens the folders by walking, whatever `openat2` would say: for tests
/// of the fallback.
#[cfg(test)]
pub fn walk_for_test(root: &OwnedFd, folders: &[&str]) -> std::result::Result<OwnedFd, Errno> {
    walk_folders(root, folders)
}

fn folder_err(p: &VPath, e: Errno) -> Box<VfsError> {
    match e {
        // `RESOLVE_NO_SYMLINKS` (and the walk) answer a symlink with
        // `ELOOP`; `O_DIRECTORY` answers anything else that is not a
        // folder with `ENOTDIR`; `RESOLVE_BENEATH` answers an escape with
        // `EXDEV`.
        Errno::LOOP | Errno::NOTDIR | Errno::XDEV => refused(
            p,
            "a folder on the way to it is a symbolic link or a file, not a folder \
             (it may have been replaced since it was listed)",
        ),
        other => rustix_err("openat2(beneath)", p, other),
    }
}

/// The error of a job's call refused because the entry it was to read or
/// change is now a symbolic link (one the plan never named: a job plans
/// links as links, and never reads or changes the mode of one).
pub fn refused_symlink(p: &VPath) -> Box<VfsError> {
    refused(
        p,
        "it is now a symbolic link (replaced since it was listed), so it \
         was not followed",
    )
}

/// For a job's read opened `O_NONBLOCK` (so a FIFO swapped in for a listed
/// file cannot block it): refuses anything but a regular file, then makes
/// the descriptor blocking again for the copy.
pub fn regular_file_blocking(fd: &OwnedFd, p: &VPath) -> Result<()> {
    let st = fs::fstat(fd).map_err(|e| rustix_err("fstat", p, e))?;
    if fs::FileType::from_raw_mode(st.st_mode) != fs::FileType::RegularFile {
        return Err(refused(
            p,
            "it is no longer a regular file (replaced since it was listed)",
        ));
    }
    let flags = fs::fcntl_getfl(fd).map_err(|e| rustix_err("fcntl", p, e))?;
    fs::fcntl_setfl(fd, flags - OFlags::NONBLOCK).map_err(|e| rustix_err("fcntl", p, e))
}

/// Its source is an `ELOOP`: a caller that has to know whether the drive itself
/// failed (`duet_ops`) can tell from it that it was not asked for anything.
fn refused(p: &VPath, why: &str) -> Box<VfsError> {
    Box::new(
        VfsError::new(
            ErrorKind::Fatal,
            format!("refused: {why}; nothing was done"),
        )
        .with_path(p.clone())
        .with_source(std::io::Error::from(Errno::LOOP)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn vp(p: &Path) -> VPath {
        VPath::local(UnixPathBuf::new(p.to_str().unwrap()).unwrap())
    }

    /// Programs Duet starts must not inherit a folder of a job.
    #[test]
    fn no_folder_is_left_open_for_programs_started_meanwhile() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("a")).unwrap();
        let root = fs::open(
            dir.path(),
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        for folders in [&[][..], &["a"]] {
            let fd = walk_for_test(&root, folders).unwrap();
            let flags = rustix::io::fcntl_getfd(&fd).unwrap();
            assert!(flags.contains(rustix::io::FdFlags::CLOEXEC), "{folders:?}");
        }
    }

    #[test]
    fn the_deepest_root_is_used_and_paths_below_none_go_by_path() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b/c")).unwrap();
        let roots = Roots::new(&[vp(dir.path()).into(), vp(&dir.path().join("a/b")).into()]);
        let loc = roots.resolve(&vp(&dir.path().join("a/b/c/x"))).unwrap();
        assert!(loc.is_beneath());
        assert_eq!(loc.name(), Path::new("x"));
        // The root itself, and anything outside: by path.
        assert!(!roots.resolve(&vp(dir.path())).unwrap().is_beneath());
        assert!(
            !roots
                .resolve(&vp(Path::new("/etc/passwd")))
                .unwrap()
                .is_beneath()
        );
        // A prefix that is not a whole component is not "below".
        let sibling = PathBuf::from(format!("{}x/y", dir.path().display()));
        assert!(!roots.resolve(&vp(&sibling)).unwrap().is_beneath());
    }

    #[test]
    fn a_symlinked_folder_is_refused_but_a_symlinked_root_and_last_component_are_not() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("sub")).unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("rootlink")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", dir.path().join("real/last")).unwrap();
        let roots = Roots::new(&[
            vp(dir.path()).into(),
            vp(&dir.path().join("rootlink")).into(),
        ]);

        let err = roots.resolve(&vp(&dir.path().join("sub/x"))).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Fatal);
        assert!(err.to_string().contains("refused"), "{err}");

        let loc = roots
            .resolve(&vp(&dir.path().join("rootlink/real/f")))
            .unwrap();
        assert!(loc.is_beneath());
        let loc = roots.resolve(&vp(&dir.path().join("real/last"))).unwrap();
        assert_eq!(loc.name(), Path::new("last"));
        assert!(loc.path().starts_with("/proc/self/fd/"));
    }

    #[test]
    fn a_folder_replaced_by_a_file_or_a_dotdot_is_refused() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("file"), b"x").unwrap();
        let roots = Roots::new(&[vp(dir.path()).into()]);
        let err = roots.resolve(&vp(&dir.path().join("file/x"))).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Fatal);
        let dotdot = VPath::local(
            UnixPathBuf::new(&format!("{}/a/../../etc/x", dir.path().display())).unwrap(),
        );
        assert_eq!(roots.resolve(&dotdot).unwrap_err().kind(), ErrorKind::Fatal);
        // A missing folder is just missing.
        let err = roots.resolve(&vp(&dir.path().join("nope/x"))).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    /// A root with a recorded identity that now resolves to another
    /// folder (here: swapped for a symlink to one) refuses every path
    /// below it; the same root without an identity is followed.
    #[test]
    fn a_root_that_is_no_longer_the_folder_recorded_is_refused() {
        use std::os::unix::fs::MetadataExt;
        let base = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let root = base.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let meta = std::fs::metadata(&root).unwrap();
        let identity = crate::EntryIdentity {
            dev: Some(meta.dev()),
            ino: Some(meta.ino()),
            is_dir: Some(true),
            made: None,
        };
        let recorded = Roots::new(&[crate::ConfineRoot {
            path: vp(&root),
            identity: Some(identity),
        }]);
        assert!(recorded.resolve(&vp(&root.join("x"))).unwrap().is_beneath());
        std::fs::rename(&root, base.path().join("root.old")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &root).unwrap();
        let err = recorded.resolve(&vp(&root.join("x"))).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Fatal);
        assert!(err.to_string().contains("replaced"), "{err}");
        let trusted = Roots::new(&[vp(&root).into()]);
        assert!(trusted.resolve(&vp(&root.join("x"))).unwrap().is_beneath());
    }

    #[test]
    fn the_walk_fallback_refuses_a_symlinked_folder_too() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("a/link")).unwrap();
        let root = fs::openat(
            CWD,
            dir.path(),
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        assert!(walk_for_test(&root, &["a", "b"]).is_ok());
        let err = walk_for_test(&root, &["a", "link"]).unwrap_err();
        assert!(matches!(err, Errno::LOOP | Errno::NOTDIR), "{err:?}");
    }
}
