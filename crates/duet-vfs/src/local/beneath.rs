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

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use duet_types::{ErrorKind, Result, Timestamp, UnixPathBuf, VPath, VfsError};
use rustix::fs::{self, CWD, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;

use super::pathutil::{local_path, rustix_err};
use super::settle::Numbering;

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
#[derive(Debug, Clone)]
pub struct Roots {
    roots: Vec<Root>,
    /// Shared by the clones of the view.
    watches: Option<Arc<Watches>>,
    /// [`numbers`]; the tests say themselves.
    numbers: fn(&OwnedFd) -> Numbering,
}

/// One root: its path and, when known, the folder it must still be (what
/// the path resolves to).
#[derive(Debug, Clone)]
struct Root {
    path: UnixPathBuf,
    identity: Option<Recorded>,
    /// Set by the first call below this root that was let through; shared
    /// by the clones of the view.
    known: Arc<OnceLock<Known>>,
}

/// The folder a root was when the job was planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Recorded {
    dev: u64,
    ino: u64,
    born: Option<Timestamp>,
    mount: Option<u64>,
    /// [`crate::ConfineRoot::numbers_lent`].
    lent: bool,
}

/// What the first call below a root found out, for the later ones.
#[derive(Debug, Clone, Copy)]
enum Known {
    /// Numbering there are a folder's own. (Not asked again: `fstatfs` can be a
    /// question to a FUSE driver or a server.)
    Own,
    /// They are lent, and there is no watch to be had: compared as at first,
    /// every time.
    Lent,
    Held(Held),
}

/// A folder whose number the kernel cannot change until its watch ends, on a
/// filesystem that otherwise would ([`Watches::hold`]).
#[derive(Debug, Clone, Copy)]
struct Held {
    dev: u64,
    ino: u64,
    watch: i32,
}

/// Keeps the numbers of a view's roots on FAT and exFAT: an inotify watch
/// holds what it watches in the kernel's cache. Unlike an open descriptor it
/// does not keep the drive from being unmounted, say while the job is
/// paused, and it says when that has happened.
///
/// One inotify instance for all of them, made when the first is needed: a
/// user may have only 128, and a job can have hundreds of source folders.
#[derive(Debug, Default)]
struct Watches {
    inotify: OnceLock<Option<OwnedFd>>,
    /// Set once [`Roots::hold_the_others`] has run.
    all_asked: OnceLock<()>,
    ended: Mutex<Ended>,
}

/// The watches that have ended: their folder was removed, or its drive
/// unmounted.
#[derive(Debug, Default)]
struct Ended {
    watches: BTreeSet<i32>,
    /// Events were lost, so any may have.
    all: bool,
}

impl Watches {
    /// Watches the open folder `dir`. `None` when there is no watch to be had
    /// (the user's limit, no `/proc`): the folder is then compared as at
    /// first, every time.
    fn hold(&self, dir: &OwnedFd) -> Option<Held> {
        use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
        let st = fs::fstat(dir).ok()?;
        let inotify = self
            .inotify
            .get_or_init(|| inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).ok())
            .as_ref()?;
        // The end of a watch is told whatever is asked for.
        let flags = WatchFlags::DELETE_SELF | WatchFlags::ONLYDIR;
        let path = format!("/proc/self/fd/{}", dir.as_raw_fd());
        Some(Held {
            dev: st.st_dev,
            ino: st.st_ino,
            watch: inotify::add_watch(inotify, path, flags).ok()?,
        })
    }

    /// Whether `held` still has its number. Asked with the folder that is
    /// compared with it already open: if its drive had been unmounted for
    /// another one before that, the watch ended before that as well.
    fn holds(&self, held: &Held) -> bool {
        use rustix::fs::inotify::{ReadFlags, Reader};
        let mut ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(Some(inotify)) = self.inotify.get() {
            let mut buf = [MaybeUninit::uninit(); 1024];
            let mut events = Reader::new(inotify, &mut buf);
            loop {
                match events.next() {
                    Ok(event) if event.events().contains(ReadFlags::QUEUE_OVERFLOW) => {
                        ended.all = true;
                    }
                    Ok(event) => {
                        ended.watches.insert(event.wd());
                    }
                    Err(Errno::INTR) => {}
                    Err(Errno::AGAIN) => break,
                    Err(_) => {
                        ended.all = true;
                        break;
                    }
                }
            }
        }
        !ended.all && !ended.watches.contains(&held.watch)
    }
}

impl Roots {
    /// No roots: every path by its path (`LocalFs` itself).
    pub const EMPTY: Roots = Roots {
        roots: Vec::new(),
        watches: None,
        numbers,
    };

    /// The local roots among `roots` (others belong to other backends).
    pub fn new(roots: &[crate::ConfineRoot]) -> Roots {
        let mut out: Vec<Root> = roots
            .iter()
            .filter(|r| r.path.mount().is_local())
            .map(|r| Root {
                path: r.path.inner().clone(),
                identity: r.identity.and_then(|id| {
                    Some(Recorded {
                        dev: id.dev?,
                        ino: id.ino?,
                        born: id.born(),
                        mount: id.mount,
                        lent: r.numbers_lent,
                    })
                }),
                known: Arc::default(),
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
        Roots {
            roots: out,
            watches: Some(Arc::default()),
            numbers,
        }
    }

    /// Where `p` is acted on: beneath the deepest root it is strictly
    /// below, or by its path when it is below none (or is a root). A path
    /// in another mount is refused, whatever the roots.
    pub fn resolve(&self, p: &VPath) -> Result<Loc> {
        super::pathutil::check_local(p)?;
        if self.roots.is_empty() {
            return Loc::by_path(p);
        }
        // A root itself is the folder (or entry) the caller named: by its
        // path, even when it is below another root.
        if self.roots.iter().any(|r| r.path == *p.inner()) {
            return Loc::by_path(p);
        }
        let comps: Vec<&str> = p.inner().components().collect();
        let Some((root, depth)) = self
            .roots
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
        let at = self.resolve_beneath(root, folders, name, p)?;
        self.hold_the_others(root);
        Ok(at)
    }

    /// The first time `root` is held, every other root is looked at too, and
    /// held if it passes: a job that reaches its last folder much later must
    /// not find it under another number then. One that does not pass is
    /// refused when the job gets there.
    fn hold_the_others(&self, root: &Root) {
        let (Some(watches), Some(Known::Held(_))) = (&self.watches, root.known.get()) else {
            return;
        };
        if watches.all_asked.set(()).is_err() {
            return;
        }
        for other in &self.roots {
            if let (Some(recorded), None) = (other.identity, other.known.get())
                && let Ok(fd) = open_root(other)
            {
                let p = VPath::local(other.path.clone());
                let known = &other.known;
                let _ = check_root(&fd, recorded, known, Some(watches), self.numbers, &p);
            }
        }
    }

    fn resolve_beneath(&self, root: &Root, folders: &[&str], name: &str, p: &VPath) -> Result<Loc> {
        super::guard::assert_not_ui_thread();
        if folders.contains(&"..") || *name == *".." {
            return Err(refused(p, "the path climbs out of its folder (\"..\")"));
        }
        let root_fd = open_root(root).map_err(|e| match e {
            // A file is in its place: refused like one on the way.
            Errno::NOTDIR => folder_err(p, e),
            other => rustix_err("openat(root)", p, other),
        })?;
        if let Some(recorded) = root.identity {
            let watches = self.watches.as_deref();
            check_root(&root_fd, recorded, &root.known, watches, self.numbers, p)?;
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
}

/// `openat2` turned out not to be there (`ENOSYS`) or to be refused by a
/// sandbox; every later resolution walks instead.
static NO_OPENAT2: AtomicBool = AtomicBool::new(false);

fn open_root(root: &Root) -> std::result::Result<OwnedFd, Errno> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    fs::openat(CWD, root.path.as_str(), flags, Mode::empty())
}

/// The number of the root folder of a FAT or exFAT drive, the one folder
/// there that has a number of its own. Its time of birth is none (FAT) or
/// the time it was mounted (exFAT).
const FAT_ROOT: u64 = 1;

/// What the numbers on the filesystem of `fd` mean.
fn numbers(fd: &OwnedFd) -> Numbering {
    fs::fstatfs(fd).map_or(Numbering::Own, |statfs| {
        super::settle::numbers(statfs.f_type)
    })
}

const REPLACED: &str = "the folder the job works in has been replaced since the job was planned";
const ANOTHER_DRIVE: &str = "the drive with the folder the job works in was taken out since the \
                             job was planned, or the folder was removed; whether this is the \
                             same one cannot be told";
const UNKNOWN: &str = "the drive does not say whether the folder the job works in is still the \
                       one it was planned for";

/// The source of an error that refuses a job's folder for good: it was on FAT
/// or exFAT when the job was planned, and nothing will tell it again, whichever
/// drive is connected. (A folder with a number of its own may just be on a
/// drive that is away, also if a FAT drive is in its place now.)
#[derive(Debug)]
pub struct NeverKnownAgain;

impl std::fmt::Display for NeverKnownAgain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the folder cannot be recognised any more")
    }
}

impl std::error::Error for NeverKnownAgain {
    /// That of every other refusal ([`refused`]).
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        static REFUSAL: std::sync::LazyLock<std::io::Error> =
            std::sync::LazyLock::new(|| Errno::LOOP.into());
        Some(&*REFUSAL)
    }
}

fn refused_for_good(p: &VPath, why: &str) -> Box<VfsError> {
    Box::new(refused(p, why).with_source(NeverKnownAgain))
}

/// For good only if the folder had but a lent number when it was recorded.
fn not_the_one(recorded: &Recorded, p: &VPath, why: &str) -> Box<VfsError> {
    if recorded.lent {
        refused_for_good(p, why)
    } else {
        refused(p, why)
    }
}

/// `Err` unless the opened `root` is the folder the job was planned for.
/// Everything is asked of the descriptor the call then works in; the path
/// is not looked up again.
///
/// Where numbers are only lent the first call decides by
/// [`still_the_folder`] and then keeps the folder's number
/// ([`Watches::hold`]), which from there on is the only thing that counts,
/// for as long as the drive stays mounted. Without that a job on a FAT or
/// exFAT drive stops half way, every remaining item refused, as soon as the
/// kernel drops the folder from its cache and loads it again.
fn check_root(
    root: &OwnedFd,
    recorded: Recorded,
    known: &OnceLock<Known>,
    watches: Option<&Watches>,
    numbers: impl Fn(&OwnedFd) -> Numbering,
    p: &VPath,
) -> Result<()> {
    if let (Some(Known::Held(held)), Some(watches)) = (known.get(), watches) {
        let st = fs::fstat(root).map_err(|e| rustix_err("fstat(root)", p, e))?;
        return if !watches.holds(held) {
            Err(refused_for_good(p, ANOTHER_DRIVE))
        } else if (st.st_dev, st.st_ino) != (held.dev, held.ino) {
            Err(refused(p, REPLACED))
        } else {
            Ok(())
        };
    }
    let numbers = match known.get() {
        Some(Known::Own) => Numbering::Own,
        _ => numbers(root),
    };
    still_the_folder(root, recorded, numbers, p)?;
    if known.get().is_none() {
        // Of two calls at once the second's is dropped: both had the folder
        // open, so both saw one number.
        let _ = known.set(match numbers {
            Numbering::Own => Known::Own,
            Numbering::Lent { .. } => watches
                .and_then(|watches| watches.hold(root))
                .map_or(Known::Lent, Known::Held),
        });
    }
    Ok(())
}

/// `Err` unless the opened `root` is the folder `recorded`.
///
/// Where numbers are an entry's own: the same device and number. Where they
/// are lent, a number says something only as long as the drive stays mounted
/// (the next drive gets the same device number, and its folders are given
/// numbers and may have been made in the same instant, or say 1980 all of
/// them), so it has to be the same mount. There the same number is the same
/// folder, unless its time of birth says otherwise; and another number is if
/// both times of birth are known and equal. FAT keeps them to 10 ms, so
/// folders made in one go can share one.
///
/// Before Linux 6.8 a mount id can come back with the next drive. Another
/// number is then always refused; the same number is accepted.
fn still_the_folder(
    root: &OwnedFd,
    recorded: Recorded,
    numbers: Numbering,
    p: &VPath,
) -> Result<()> {
    let st = fs::fstat(root).map_err(|e| rustix_err("fstat(root)", p, e))?;
    let same_number = st.st_ino == recorded.ino;
    let Numbering::Lent { birth_stays } = numbers else {
        return if recorded.lent {
            // Another kind of drive; that the numbers are equal says nothing.
            Err(refused_for_good(p, ANOTHER_DRIVE))
        } else if same_number && st.st_dev == recorded.dev {
            Ok(())
        } else {
            Err(refused(p, REPLACED))
        };
    };
    let now = super::statx::opened_identity(root).map_err(|e| rustix_err("statx(root)", p, e))?;
    let same_mount = super::statx::same_mount(recorded.mount, now.mount);
    // (Not recorded as lent: it was another kind of drive, whatever the numbers
    // say. Before Linux 6.8 the mount id can be the same as well.)
    if !recorded.lent || same_mount == Some(false) || st.st_dev != recorded.dev {
        return Err(not_the_one(&recorded, p, ANOTHER_DRIVE));
    }
    let same_birth = recorded.born.zip(now.born()).map(|(then, now)| then == now);
    let is_it = if same_number {
        !birth_stays || same_birth != Some(false)
    } else {
        let top = recorded.ino == FAT_ROOT || st.st_ino == FAT_ROOT;
        !top && known_without_its_number(same_mount, same_birth)
    };
    if is_it {
        Ok(())
    } else {
        Err(not_the_one(&recorded, p, UNKNOWN))
    }
}

/// Only if both are known (`None`: not) and the same.
fn known_without_its_number(same_mount: Option<bool>, same_birth: Option<bool>) -> bool {
    same_mount == Some(true) && same_birth == Some(true)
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
            mount: None,
        };
        let recorded = Roots::new(&[crate::ConfineRoot {
            path: vp(&root),
            numbers_lent: false,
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

    const VFAT: Numbering = Numbering::Lent { birth_stays: true };
    const EXFAT: Numbering = Numbering::Lent { birth_stays: false };

    fn opened(path: &Path) -> OwnedFd {
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        fs::openat(CWD, path, flags, Mode::empty()).unwrap()
    }

    /// What a plan records of the folder `fd`.
    fn recorded(fd: &OwnedFd) -> Recorded {
        let is = super::super::statx::opened_identity(fd).unwrap();
        Recorded {
            dev: is.dev.unwrap(),
            ino: is.ino.unwrap(),
            born: Some(
                is.born()
                    .expect("a time of birth (tmpfs, ext4, btrfs, xfs)"),
            ),
            mount: is.mount,
            lent: false,
        }
    }

    /// As recorded on a drive whose numbers mean `numbers`.
    fn planned_on(recorded: Recorded, numbers: Numbering) -> Recorded {
        Recorded {
            lent: numbers != Numbering::Own,
            ..recorded
        }
    }

    /// Whether mount ids are never used again (Linux 6.8).
    fn mounts_are_told_apart(recorded: &Recorded) -> bool {
        super::super::statx::same_mount(recorded.mount, recorded.mount) == Some(true)
    }

    /// Where the kernel lends folders their numbers (FAT, exFAT), and only
    /// there, a folder with another number is still the one recorded: on the
    /// same mount, if both were made at the same known time.
    #[test]
    fn a_folder_that_only_got_another_number_is_known_by_its_mount_and_birth() {
        let base = TempDir::new().unwrap();
        let root = base.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let p = vp(&root.join("x"));
        let is = recorded(&opened(&root));
        let check = |recorded, numbers| {
            let recorded = planned_on(recorded, numbers);
            still_the_folder(&opened(&root), recorded, numbers, &p).map_err(|e| {
                assert_eq!(e.kind(), ErrorKind::Fatal);
                e.to_string()
            })
        };
        // As if the folder had another number when the job was planned.
        let renumbered = Recorded {
            ino: is.ino + 1000,
            ..is
        };
        let other_birth = is.born.map(|t| Timestamp::new(t.secs - 60, t.nanos));
        for numbers in [Numbering::Own, VFAT, EXFAT] {
            assert_eq!(check(is, numbers), Ok(()));
            let elsewhere = Recorded {
                dev: is.dev + 1,
                ..is
            };
            let why = match numbers {
                Numbering::Own => "replaced",
                _ => "taken out",
            };
            assert!(check(elsewhere, numbers).unwrap_err().contains(why));
        }
        assert!(
            check(renumbered, Numbering::Own)
                .unwrap_err()
                .contains("replaced")
        );
        for fat in [VFAT, EXFAT] {
            let refused = |recorded| {
                let e = check(recorded, fat).unwrap_err();
                assert!(e.contains("does not say"), "{e}");
            };
            if mounts_are_told_apart(&is) {
                assert_eq!(check(renumbered, fat), Ok(()));
            } else {
                refused(renumbered);
            }
            for born in [None, other_birth] {
                refused(Recorded { born, ..renumbered });
            }
            // The one folder with a number of its own.
            refused(Recorded {
                ino: FAT_ROOT,
                ..is
            });
            // A time of birth that is not known is no other one.
            assert_eq!(check(Recorded { born: None, ..is }, fat), Ok(()));
        }
        // Its number was given to a folder made since. (exFAT gives a folder
        // another time of birth itself.)
        let made_since = Recorded {
            born: other_birth,
            ..is
        };
        assert!(check(made_since, VFAT).is_err());
        assert_eq!(check(made_since, EXFAT), Ok(()));
        assert_eq!(check(made_since, Numbering::Own), Ok(()));
        assert_eq!(super::super::settle::numbers(0x4d44), VFAT);
        assert_eq!(super::super::settle::numbers(0x2011_bab0), EXFAT);
        assert_eq!(numbers(&opened(&root)), Numbering::Own);
    }

    /// Another stick in the first one's place has its device number, and its
    /// folders can have the same numbers and times of birth: the mount tells.
    #[test]
    fn a_folder_on_another_mount_is_another_where_numbers_are_lent() {
        let base = TempDir::new().unwrap();
        let p = vp(&base.path().join("x"));
        let is = recorded(&opened(base.path()));
        for mount in [None, is.mount.map(|id| id + 1)] {
            let before = Recorded { mount, ..is };
            let check = |numbers| {
                let before = planned_on(before, numbers);
                still_the_folder(&opened(base.path()), before, numbers, &p)
            };
            for fat in [VFAT, EXFAT] {
                let e = check(fat).unwrap_err().to_string();
                assert!(e.contains("taken out"), "{e}");
            }
            assert!(check(Numbering::Own).is_ok());
        }
    }

    /// Whether a folder is refused for good is a matter of the drive the job
    /// was planned on, not of the one that is in its place now.
    #[test]
    fn a_folder_is_given_up_for_good_only_if_its_own_drive_lends_numbers() {
        use std::error::Error;
        let base = TempDir::new().unwrap();
        let p = vp(&base.path().join("x"));
        let is = recorded(&opened(base.path()));
        let elsewhere = Recorded {
            mount: is.mount.map(|id| id + 1),
            dev: is.dev + 1,
            ..is
        };
        for lent in [false, true] {
            for now in [Numbering::Own, VFAT, EXFAT] {
                let recorded = Recorded { lent, ..elsewhere };
                let e = still_the_folder(&opened(base.path()), recorded, now, &p).unwrap_err();
                let for_good = e.source().is_some_and(|why| why.is::<NeverKnownAgain>());
                assert_eq!(for_good, lent, "{now:?}: {e}");
            }
        }
        // Another kind of drive, although device, number and mount id are the
        // same (before Linux 6.8 all three can come back): on either side.
        for fat in [VFAT, EXFAT] {
            let e = still_the_folder(&opened(base.path()), is, fat, &p).unwrap_err();
            let for_good = e.source().is_some_and(|why| why.is::<NeverKnownAgain>());
            assert!(!for_good, "{fat:?}: {e}");
        }
        let recorded = Recorded { lent: true, ..is };
        still_the_folder(&opened(base.path()), recorded, Numbering::Own, &p).unwrap_err();
        still_the_folder(&opened(base.path()), recorded, VFAT, &p).unwrap();
    }

    #[test]
    fn mount_ids_that_can_come_back_do_not_say_that_a_mount_is_the_same() {
        use super::super::statx::same_mount;
        let unique = 1 << 32;
        assert_eq!(same_mount(Some(unique), Some(unique)), Some(true));
        assert_eq!(same_mount(Some(unique), Some(unique + 1)), Some(false));
        assert_eq!(same_mount(Some(41), Some(42)), Some(false));
        assert_eq!(same_mount(Some(41), Some(41)), None);
        assert_eq!(same_mount(None, Some(41)), Some(false));
        assert_eq!(same_mount(None, None), None);
        let answers = [None, Some(false), Some(true)];
        for (mount, birth) in answers.iter().flat_map(|m| answers.map(|b| (*m, b))) {
            assert_eq!(
                known_without_its_number(mount, birth),
                (mount, birth) == (Some(true), Some(true))
            );
        }
    }

    /// The folder is asked about once. From then on it keeps its number, and
    /// one made in the same instant that takes its place is not it; nor is
    /// anything once its watch has ended.
    #[test]
    fn a_folder_let_through_once_is_known_by_its_number_alone() {
        let base = TempDir::new().unwrap();
        let (mine, other) = (base.path().join("mine"), base.path().join("other"));
        for dir in [&mine, &other] {
            std::fs::create_dir(dir).unwrap();
        }
        let is = recorded(&opened(&mine));
        // The other one passes for it at first.
        let passes = Recorded {
            born: None,
            ..recorded(&opened(&other))
        };
        let p = vp(&base.path().join("x"));
        let (known, watches) = (OnceLock::new(), Watches::default());
        let check = |dir: &Path, recorded, numbers| {
            check_root(
                &opened(dir),
                planned_on(recorded, numbers),
                &known,
                Some(&watches),
                |_| numbers,
                &p,
            )
            .map_err(|e| e.to_string())
        };
        assert_eq!(check(&mine, is, VFAT), Ok(()));
        assert!(
            matches!(known.get(), Some(Known::Held(_))),
            "a watch (inotify)"
        );
        assert_eq!(check(&mine, is, VFAT), Ok(()));
        let e = check(&other, passes, VFAT).unwrap_err();
        assert!(e.contains("replaced"), "{e}");
        std::fs::remove_dir(&mine).unwrap();
        let e = check(&other, passes, VFAT).unwrap_err();
        assert!(e.contains("removed"), "{e}");

        // Nothing is kept where numbers are a folder's own, or refused.
        let known = OnceLock::new();
        let check = |recorded, numbers| {
            check_root(
                &opened(&other),
                planned_on(recorded, numbers),
                &known,
                Some(&watches),
                |_| numbers,
                &p,
            )
        };
        assert!(check(is, Numbering::Own).is_err());
        assert!(known.get().is_none());
        assert!(check(passes, Numbering::Own).is_ok());
        assert!(matches!(known.get(), Some(Known::Own)));
    }

    /// What the numbers mean is asked once where they are a folder's own;
    /// where they are lent and cannot be watched, no later call may take them
    /// for its own.
    #[test]
    fn a_filesystem_is_asked_once_what_its_numbers_mean() {
        let base = TempDir::new().unwrap();
        let is = recorded(&opened(base.path()));
        let p = vp(&base.path().join("x"));
        for (lent, asked_again) in [(Numbering::Own, 0), (VFAT, 3)] {
            let (known, asked) = (OnceLock::new(), std::cell::Cell::new(0));
            let check = |recorded| {
                let numbers = |_: &OwnedFd| {
                    asked.set(asked.get() + 1);
                    lent
                };
                let recorded = planned_on(recorded, lent);
                check_root(&opened(base.path()), recorded, &known, None, numbers, &p)
            };
            assert!(check(is).is_ok());
            asked.set(0);
            for _ in 0..2 {
                assert!(check(is).is_ok());
            }
            // The same number on another mount.
            let before = Recorded { mount: None, ..is };
            assert_eq!(check(before).is_err(), lent == VFAT);
            assert_eq!(asked.get(), asked_again, "{lent:?}");
        }
    }

    /// The first call that holds its root holds the other folders of the job
    /// as well, once, and only those it was planned for.
    #[test]
    fn the_first_root_held_holds_the_others() {
        let base = TempDir::new().unwrap();
        let at = |name: &str| base.path().join(name);
        for name in ["first", "other", "replaced"] {
            std::fs::create_dir(at(name)).unwrap();
        }
        let root = |name: &str, mount_is: bool| {
            let is = recorded(&opened(&at(name)));
            crate::ConfineRoot {
                path: vp(&at(name)),
                numbers_lent: true,
                identity: Some(crate::EntryIdentity {
                    dev: Some(is.dev),
                    ino: Some(is.ino),
                    is_dir: None,
                    made: is.born.map(|at| (duet_types::EntryKind::Directory, at)),
                    mount: is.mount.filter(|_| mount_is),
                }),
            }
        };
        let mut roots = Roots::new(&[
            root("first", true),
            root("other", true),
            root("replaced", false),
        ]);
        roots.numbers = |_| VFAT;
        let held = |name: &str| {
            let of = |r: &&Root| r.path.as_str() == at(name).to_str().unwrap();
            let root = roots.roots.iter().find(of).unwrap();
            matches!(root.known.get(), Some(Known::Held(_)))
        };
        assert!(roots.resolve(&vp(&at("replaced").join("x"))).is_err());
        assert!(!held("other"), "nothing was let through yet");
        roots.resolve(&vp(&at("first").join("x"))).unwrap();
        assert!(held("first") && held("other") && !held("replaced"));
        // From then on the other one is known by the number it had.
        std::fs::rename(at("other"), at("moved")).unwrap();
        std::fs::create_dir(at("other")).unwrap();
        assert!(roots.resolve(&vp(&at("other").join("x"))).is_err());
        assert!(roots.resolve(&vp(&at("first").join("x"))).is_ok());
    }

    /// Lost events may have been the end of any watch.
    #[test]
    fn no_folder_counts_as_held_after_events_were_lost() {
        use rustix::fs::inotify::{self, WatchFlags};
        let limit = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events");
        let limit: usize = limit.unwrap().trim().parse().unwrap();
        if limit > 100_000 {
            eprintln!("skipped: the queue is too long to fill");
            return;
        }
        let base = TempDir::new().unwrap();
        let watches = Watches::default();
        let held = watches.hold(&opened(base.path())).expect("a watch");
        assert!(watches.holds(&held));
        let noisy = base.path().join("noisy");
        std::fs::write(&noisy, b"").unwrap();
        let inotify = watches.inotify.get().unwrap().as_ref().unwrap();
        inotify::add_watch(inotify, &noisy, WatchFlags::OPEN | WatchFlags::CLOSE).unwrap();
        for _ in 0..limit / 2 + 10 {
            std::fs::File::open(&noisy).unwrap();
        }
        assert!(!watches.holds(&held));
        assert!(!watches.holds(&held), "nor later");
    }

    /// A user may have 128 inotify instances for all their programs.
    #[test]
    fn hundreds_of_roots_take_one_inotify_instance() {
        let base = TempDir::new().unwrap();
        let watches = Watches::default();
        let held: Vec<Held> = (0..300)
            .map(|i| {
                let dir = base.path().join(i.to_string());
                std::fs::create_dir(&dir).unwrap();
                watches.hold(&opened(&dir)).expect("a watch")
            })
            .collect();
        assert!(held.iter().all(|held| watches.holds(held)));
        std::fs::remove_dir(base.path().join("7")).unwrap();
        for (i, held) in held.iter().enumerate() {
            assert_eq!(watches.holds(held), i != 7, "{i}");
        }
        // One instance for a view, and for its clones; none until needed.
        let roots = Roots::new(&[vp(base.path()).into()]);
        let of = |roots: &Roots| Arc::as_ptr(roots.watches.as_ref().unwrap());
        assert_eq!(of(&roots), of(&roots.clone()));
        assert!(roots.watches.unwrap().inotify.get().is_none());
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
