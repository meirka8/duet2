// SPDX-License-Identifier: MIT
//! Crash-safe file I/O primitives shared by every config-file kind.
//!
//! A config save must never leave `settings.toml` half-written if the
//! process is killed mid-write (NFR-08's data-safety posture applies here
//! too, even though the blast radius of a corrupted *config* file is much
//! smaller than user data). [`atomic_write`] gets there by:
//!
//! 1. Opening the parent directory once, and doing every subsequent
//!    filesystem operation `*at`-relative to that one directory file
//!    descriptor (`openat`, `renameat2`) rather than re-resolving the full
//!    path each time.
//! 2. Writing the new content to a sibling temp file, then `fsync`-ing it
//!    (data reaches disk before anything references it by its final name).
//! 3. `renameat2`-ing the temp file over the target. `rename(2)` within a
//!    single directory is atomic on Linux: a reader always sees either the
//!    fully-old or fully-new file, never a partial write.
//! 4. `fsync`-ing the directory itself, so the rename's directory-entry
//!    update is durable too (without this, a crash right after the rename
//!    can -- on some filesystems -- lose the rename despite the file
//!    content itself being safely on disk).

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use rustix::fd::AsFd;
use rustix::fs::{Mode, OFlags, RenameFlags, Stat};

use crate::error::{ConfigError, Result};

/// Reads a file to a `String`, mapping I/O failures to [`ConfigError::Read`].
pub fn read_to_string(path: &Path) -> Result<String> {
    crate::guard::assert_not_ui_thread(path);
    std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })
}

/// Atomically overwrites (or creates) `path` with `contents`.
///
/// See the module docs for the write-temp / fsync / renameat2 / fsync-dir
/// sequence this performs. Three details on top of it:
///
/// - **Symlinks are kept.** When `path` is a symlink (a dotfiles repo
///   linking `settings.toml`, say) the link is followed to the real file,
///   and the temp file is written in *that* file's directory and renamed
///   over it, so the link still points at the new content instead of
///   being replaced by a regular file. A link is followed only if every
///   link on the way is owned by the effective user or root (as a package
///   manager's are), and, for root, only if the final file exists and is
///   root's: otherwise nothing is written, so a link planted by someone else
///   cannot redirect the write. No link is ever replaced.
/// - **A file its owner made read-only is not replaced**, although the
///   folder would allow it.
/// - **A file with a second name** (a hard link) loses that: the other name
///   keeps the old content.
/// - **The existing file's permission bits and access list are kept** (and
///   its owner and group, where the process may set them; without the group or
///   the list nobody but the owner gets what they allowed): the temp file gets them before the
///   rename, so a `0600` file stays `0600`. Setuid, setgid and sticky
///   bits are not carried over.
/// - **No temp file is left behind** on any error after it was created;
///   after a successful write, temp files of this name left by a process
///   that no longer runs are removed.
///
/// The target's parent directory is created if it does not exist --
/// including the directories a dangling symlink points into.
pub fn atomic_write(path: &Path, contents: &str) -> Result<()> {
    write(path, contents, false, Expect::Anything)?.durable()
}

/// What has to be at a path for a write to go on ([`atomic_write_over`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Expect<'a> {
    Anything,
    /// A file with this text.
    Text(&'a str),
    /// No file.
    Nothing,
}

/// What became of a write.
#[derive(Debug)]
pub(crate) enum Written {
    /// Something else than expected is there, as it was.
    Not,
    /// The new content is in place.
    Durably,
    /// So it is, but the folder could not be synced: a crash now may bring the
    /// old file back.
    ButNotSynced(ConfigError),
    /// So it is, but what somebody else wrote could not be put back, and is
    /// under another name.
    ButKept(ConfigError),
}

impl Written {
    fn durable(self) -> Result<()> {
        match self {
            Self::Not | Self::Durably => Ok(()),
            Self::ButNotSynced(err) | Self::ButKept(err) => Err(err),
        }
    }
}

/// [`atomic_write`], unless something else than `expected` is there:
/// [`Written::Not`] then. It is looked at once the new content is on the disk,
/// right before that and the file change places, and once more after: a file
/// that another program put there in between is put back, and so is one whose
/// mode or owner was changed. (Where the filesystem can't exchange two files
/// that one is lost, as is what a program writes *into* the old file after it
/// was looked at.) A file that was not there is never replaced.
pub(crate) fn atomic_write_over(
    path: &Path,
    contents: &str,
    expected: Expect<'_>,
) -> Result<Written> {
    write(path, contents, false, expected)
}

/// [`atomic_write`] for a file only its owner may read: it has the mode
/// `0600` from the start, the temp file too, whatever the old file had.
pub fn atomic_write_private(path: &Path, contents: &str) -> Result<()> {
    write(path, contents, true, Expect::Anything)?.durable()
}

/// Test code to run between the steps of a write, on this thread.
#[cfg(test)]
pub(crate) mod before {
    use std::cell::RefCell;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Point {
        /// The temp file is there, still empty.
        Created,
        /// The new content is synced, and the old file not looked at yet.
        Look,
        /// It was.
        Rename,
        /// An empty file is about to be read again.
        ReadAgain,
        /// The new file is in place, and what was there is looked at.
        SwapBack,
        /// It can't be swapped back, as nothing is in its place.
        NothingThere,
        /// What was there is back.
        Back,
        /// The folder is about to be synced.
        Sync,
        /// Other Duets may save again.
        Unlocked,
        /// The kept files were listed, and are about to be again.
        KeptAgain,
    }

    type Hook = Box<dyn FnMut()>;

    thread_local! {
        static HOOK: RefCell<Option<(Point, Hook)>> = const { RefCell::new(None) };
        static NEXT: RefCell<Option<(Point, Hook)>> = const { RefCell::new(None) };
        /// As on a filesystem that can't exchange two files.
        pub(super) static NO_EXCHANGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// No file can be opened, as none are left to the process.
        pub(super) static NO_FILES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// No access list can be set.
        pub(super) static NO_ACCESS_LIST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// No file can be given a group.
        pub(super) static NO_GROUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// What came out can't be put back.
        pub(crate) static NO_WAY_BACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    pub(crate) fn set(at: Point, hook: impl FnMut() + 'static) {
        HOOK.with(|now| *now.borrow_mut() = Some((at, Box::new(hook))));
    }

    /// Something else once the code that runs now is through.
    pub(crate) fn and_then(at: Point, hook: impl FnMut() + 'static) {
        NEXT.with(|next| *next.borrow_mut() = Some((at, Box::new(hook))));
    }

    pub(crate) fn clear() {
        NEXT.with(|next| *next.borrow_mut() = None);
        HOOK.with(|now| *now.borrow_mut() = None);
    }

    pub(crate) fn run(point: Point) {
        HOOK.with(|now| {
            if let Some((at, hook)) = now.borrow_mut().as_mut()
                && *at == point
            {
                hook();
            }
        });
        if let Some(next) = NEXT.take() {
            HOOK.set(Some(next));
        }
    }
}

/// Whether the file `name` in `dir`, itself and no link, has this `text`.
fn has_text(
    dir: &rustix::fd::OwnedFd,
    name: &std::ffi::OsStr,
    text: &str,
) -> std::io::Result<bool> {
    #[cfg(test)]
    if before::NO_FILES.get() {
        return Err(rustix::io::Errno::MFILE.into());
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match rustix::fs::openat(dir, name, flags, Mode::empty()) {
        Ok(file) => std::fs::File::from(file),
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if !file.metadata()?.is_file() {
        return Ok(false);
    }
    let mut now = Vec::new();
    // (No more than tells: it can be anything by now.)
    file.take(text.len() as u64 + 1).read_to_end(&mut now)?;
    Ok(now == text.as_bytes())
}

/// The file `name` in `dir`, itself and no link. While the descriptor is open
/// no other file can get its inode's number.
fn pin(
    dir: &rustix::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> std::io::Result<(rustix::fd::OwnedFd, Stat)> {
    #[cfg(test)]
    if before::NO_FILES.get() {
        return Err(rustix::io::Errno::MFILE.into());
    }
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = rustix::fs::openat(dir, name, flags, Mode::empty())?;
    let stat = rustix::fs::fstat(&file)?;
    Ok((file, stat))
}

/// Whether who may do what with a file is the same.
fn same_access(one: &Stat, other: &Stat) -> bool {
    let of = |stat: &Stat| (stat.st_mode & 0o7777, stat.st_uid, stat.st_gid);
    of(one) == of(other)
}

/// Not every filesystem can exchange two files or refuse to replace one.
fn is_unsupported(err: rustix::io::Errno) -> bool {
    use rustix::io::Errno;
    // (`NOTSUP` is the same.)
    [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP].contains(&err)
}

/// Whether nothing was written into a file since `then`.
fn is_untouched(now: &Stat, then: &Stat) -> bool {
    let of = |stat: &Stat| {
        let written = (stat.st_mtime, stat.st_mtime_nsec);
        (stat.st_dev, stat.st_ino, stat.st_size, written)
    };
    of(now) == of(then)
}

/// How [`exchange`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exchanged {
    /// The new file is in place.
    Yes,
    /// Something else is there, as it was.
    No,
    /// The same two, but a file that is, or may be, of somebody else is left
    /// under the other name.
    YesAndKept,
    NoAndKept,
}

/// The file `new` takes the place of `name`, which had the text `old` and was
/// `was` and `list` when it was looked at. If that is something else by the
/// moment they change places, it stays or comes back.
///
/// Once they have, a file of somebody else may be at `new`: only what is known
/// to be Duet's or to be done with is removed there.
///
/// # Errors
/// Nothing was exchanged, and `new` is what it was.
fn exchange(
    dir: &rustix::fd::OwnedFd,
    new: &std::ffi::OsStr,
    name: &std::ffi::OsStr,
    (old, was, list): (&str, &Stat, &Access),
    contents: &str,
) -> std::io::Result<Exchanged> {
    use rustix::io::Errno;
    let swap = || rustix::fs::renameat_with(dir, new, dir, name, RenameFlags::EXCHANGE);
    #[cfg(test)]
    let swap = || match before::NO_EXCHANGE.get() {
        true => Err(Errno::INVAL),
        false => swap(),
    };
    // (What can't be removed stays under its name, which says what it is.)
    let remove = || {
        let _ = rustix::fs::unlinkat(dir, new, rustix::fs::AtFlags::empty());
    };
    let (_ours, ours) = pin(dir, new)?;
    match swap() {
        Ok(()) => {}
        Err(Errno::NOENT) => {
            remove();
            return Ok(Exchanged::No);
        }
        Err(err) if is_unsupported(err) => {
            rustix::fs::renameat(dir, new, dir, name)?;
            return Ok(Exchanged::Yes);
        }
        Err(err) => return Err(err.into()),
    }
    // The old file has the name of the new one now.
    let came_out = pin(dir, new);
    let same = came_out
        .as_ref()
        .is_ok_and(|(_, now)| same_access(now, was))
        && access_of(dir, new) == *list;
    if same && has_text(dir, new, old).unwrap_or(false) {
        remove();
        return Ok(Exchanged::Yes);
    }
    #[cfg(test)]
    before::run(before::Point::SwapBack);
    let back = || {
        #[cfg(test)]
        if before::NO_WAY_BACK.get() {
            return Err(Errno::IO);
        }
        const TRIES: usize = 8;
        for _ in 0..TRIES {
            match swap() {
                Err(Errno::NOENT) => {}
                other => return other,
            }
            #[cfg(test)]
            before::run(before::Point::NothingThere);
            // Duet's file was removed meanwhile, say. But a newer one can be
            // there by now, which is not to be written over.
            let flags = RenameFlags::NOREPLACE;
            match rustix::fs::renameat_with(dir, new, dir, name, flags) {
                Err(Errno::EXIST) => {}
                other => return other,
            }
        }
        Err(Errno::EXIST)
    };
    match back() {
        Ok(()) => {}
        // It was taken away meanwhile: there is nothing to keep.
        Err(Errno::NOENT) => return Ok(Exchanged::No),
        // (What is in place can be a newer one of theirs.)
        Err(_) if has_text(dir, name, contents).unwrap_or(false) => {
            return Ok(Exchanged::YesAndKept);
        }
        Err(_) => return Ok(Exchanged::NoAndKept),
    }
    #[cfg(test)]
    before::run(before::Point::Back);
    // Theirs again. Unless they put a still newer one there meanwhile, which
    // came out now instead of Duet's, or wrote into Duet's: what is in it
    // decides, and only if that can't be read, whether it was written to.
    let now = match pin(dir, new) {
        Ok((_, now)) => now,
        Err(err) if is_missing(&err) => return Ok(Exchanged::No),
        Err(_) => return Ok(Exchanged::NoAndKept),
    };
    if has_text(dir, new, contents).unwrap_or_else(|_| is_untouched(&now, &ours)) {
        remove();
        return Ok(Exchanged::No);
    }
    match back() {
        Ok(()) => {}
        Err(Errno::NOENT) => return Ok(Exchanged::No),
        Err(_) => return Ok(Exchanged::NoAndKept),
    }
    // Written into Duet's file: whoever did saw nothing of the one that came out
    // first, which had been put there by somebody else.
    if (now.st_dev, now.st_ino) == (ours.st_dev, ours.st_ino) {
        return Ok(match pin(dir, new) {
            // It was removed before it could come out again.
            Err(err) if is_missing(&err) => Exchanged::No,
            _ => Exchanged::NoAndKept,
        });
    }
    // The older one of theirs is done with. Not if a third one came.
    match (&came_out, pin(dir, new)) {
        (Ok((_, theirs)), Ok((_, now))) if is_untouched(&now, theirs) => remove(),
        (_, Err(err)) if is_missing(&err) => {}
        _ => return Ok(Exchanged::NoAndKept),
    }
    Ok(Exchanged::No)
}

fn is_missing(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound
}

/// What is behind the name of a file in that of one that is kept for the user.
const KEPT: &str = ".kept-";

/// The files beside `path`, or beside what it leads to, that a save left as they
/// may be of somebody else ([`exchange`]), in the order of their names. If there
/// are any this takes a moment: they are looked for twice, as another Duet that is
/// saving has one for that long.
pub fn kept_files(path: &Path) -> Vec<PathBuf> {
    const PAUSE: std::time::Duration = std::time::Duration::from_millis(300);
    crate::guard::assert_not_ui_thread(path);
    let mut kept = kept_now(path);
    if !kept.is_empty() {
        std::thread::sleep(PAUSE);
        #[cfg(test)]
        before::run(before::Point::KeptAgain);
        let again = kept_now(path);
        kept.retain(|file| again.contains(file));
    }
    kept
}

fn kept_now(path: &Path) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let links = links_from(path);
    let target = links.last().map_or(path, PathBuf::as_path);
    let (Some(folder), Some(name)) = (target.parent(), target.file_name()) else {
        return Vec::new();
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let Ok(dir) = rustix::fs::open(folder, flags, Mode::empty()) else {
        return Vec::new();
    };
    // (Of another Duet that is saving, for as long as that takes at most.)
    lock(&dir);
    let mut prefix = name.to_os_string();
    prefix.push(KEPT);
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut kept: Vec<PathBuf> = entries
        .filter(|entry| entry.file_name().as_bytes().starts_with(prefix.as_bytes()))
        .map(|entry| entry.path())
        .collect();
    kept.sort();
    kept
}

/// Keeps other Duets from saving in the folder meanwhile, until `dir` is
/// closed or [`unlock`]ed. Not for long (quitting waits for half a second in
/// all), and not where it can't be done: what they do is noticed all the same
/// but for the very worst moment.
fn lock(dir: &rustix::fd::OwnedFd) {
    const TRIES: u32 = 15;
    const PAUSE: std::time::Duration = std::time::Duration::from_millis(10);
    for _ in 0..TRIES {
        let how = rustix::fs::FlockOperation::NonBlockingLockExclusive;
        match rustix::fs::flock(dir, how) {
            Err(rustix::io::Errno::WOULDBLOCK) => std::thread::sleep(PAUSE),
            _ => return,
        }
    }
}

fn unlock(dir: &rustix::fd::OwnedFd) {
    let _ = rustix::fs::flock(dir, rustix::fs::FlockOperation::Unlock);
}

/// Where a file's access list is.
const ACCESS_LIST: &str = "system.posix_acl_access";

/// A file's access list, if it has one; `None` if that can't be told.
type Access = Option<Option<Vec<u8>>>;

/// The access list of the file at `path`, if it has one.
fn access_list(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    list_by(|list| rustix::fs::getxattr(path, ACCESS_LIST, list))
}

/// That of the file `name` in `dir`, itself and no link.
fn access_of(dir: &rustix::fd::OwnedFd, name: &std::ffi::OsStr) -> Access {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = rustix::fs::openat(dir, name, flags, Mode::empty()).ok()?;
    list_by(|list| rustix::fs::fgetxattr(&file, ACCESS_LIST, list)).ok()
}

fn list_by(
    read: impl FnOnce(&mut [u8]) -> rustix::io::Result<usize>,
) -> std::io::Result<Option<Vec<u8>>> {
    use rustix::io::Errno;
    // (The most the kernel takes for an attribute.)
    let mut list = vec![0; 64 * 1024];
    match read(&mut list) {
        Ok(len) => {
            list.truncate(len);
            Ok(Some(list))
        }
        Err(Errno::NODATA | Errno::OPNOTSUPP) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// `file` can be read and written by whom the file at `original`, which is
/// `was`, can be, or by fewer: its owner, group, mode and access list, as far as
/// this process may give it those. The list `original` has.
fn give_access(file: &std::fs::File, original: &Path, was: &Stat) -> std::io::Result<Access> {
    use rustix::io::Errno;
    give_owner(file, was)?;
    let same_group = rustix::fs::fstat(file)?.st_gid == was.st_gid;
    #[cfg(test)]
    let same_group = same_group && !before::NO_GROUP.get();
    let list = access_list(original);
    let same_list = same_group
        && match &list {
            // Its own can come from the folder's default list.
            Ok(None) => matches!(
                rustix::fs::fremovexattr(file, ACCESS_LIST),
                Ok(()) | Err(Errno::NODATA | Errno::OPNOTSUPP)
            ),
            Ok(Some(list)) => {
                let flags = rustix::fs::XattrFlags::empty();
                let set = || rustix::fs::fsetxattr(file, ACCESS_LIST, list, flags);
                #[cfg(test)]
                let set = || match before::NO_ACCESS_LIST.get() {
                    true => Err(Errno::OPNOTSUPP),
                    false => set(),
                };
                set().is_ok()
            }
            Err(_) => false,
        };
    let mode = match same_list {
        true => was.st_mode & 0o777,
        // Whom it shuts out would be one of the others without it.
        false if !matches!(list, Ok(None)) => was.st_mode & 0o700,
        false => without_group(was.st_mode),
    };
    rustix::fs::fchmod(file, Mode::from_raw_mode(mode))?;
    Ok(list.ok())
}

/// The mode of a file without an access list that is not for the group `mode`
/// was made for: whom that kept out is not let in as one of the others.
fn without_group(mode: u32) -> u32 {
    (mode & 0o700) | (mode & (mode >> 3) & 0o007)
}

/// Best effort: an unprivileged process may only keep its own owner and groups
/// it belongs to.
fn give_owner(file: &std::fs::File, was: &Stat) -> std::io::Result<()> {
    use rustix::io::Errno;
    let (uid, gid) = (
        rustix::fs::Uid::from_raw(was.st_uid),
        rustix::fs::Gid::from_raw(was.st_gid),
    );
    let set = match rustix::fs::fchown(file, Some(uid), Some(gid)) {
        Err(Errno::PERM) => rustix::fs::fchown(file, None, Some(gid)),
        other => other,
    };
    match set {
        Ok(()) | Err(Errno::PERM) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// The mode of a new file that is nobody's secret: `0644`, less what the user
/// takes away from every file.
fn usual_mode() -> Mode {
    // (To ask by `umask` is to change it, for all threads.)
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let umask = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .and_then(|umask| u32::from_str_radix(umask.trim(), 8).ok());
    Mode::from_raw_mode(0o644 & !umask.unwrap_or(0o077))
}

/// Gives the file `tmp` the first free name for a file that is not cleaned up
/// (`<file>.kept-<unix_ts>`), as another one may be under it if Duet is killed
/// in the middle of [`exchange`]. `None` where that can't be done.
fn rename_to_keep(
    dir: &rustix::fd::OwnedFd,
    tmp: &std::ffi::OsStr,
    file_name: &std::ffi::OsStr,
) -> std::io::Result<Option<std::ffi::OsString>> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.map_or(0, |now| now.as_secs());
    let mut number = 0;
    loop {
        let mut name = file_name.to_os_string();
        name.push(format!("{KEPT}{now}"));
        if number > 0 {
            name.push(format!("-{number}"));
        }
        match rustix::fs::renameat_with(dir, tmp, dir, &name, RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(Some(name)),
            Err(rustix::io::Errno::EXIST) if number < 1000 => number += 1,
            Err(err) if is_unsupported(err) => return Ok(None),
            Err(err) => return Err(err.into()),
        }
    }
}

fn write(path: &Path, contents: &str, private: bool, expected: Expect<'_>) -> Result<Written> {
    crate::guard::assert_not_ui_thread(path);
    let write_err = |source: std::io::Error| ConfigError::Write {
        path: path.to_path_buf(),
        source,
    };
    let euid = rustix::process::geteuid().as_raw();
    let target = resolve_symlinks(path, euid).map_err(write_err)?;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(write_err)?;

    let file_name = target.file_name().ok_or_else(|| {
        write_err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "config path has no file name",
        ))
    })?;
    let tmp_name = tmp_file_name(file_name);

    let dir_fd = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| write_err(e.into()))?;
    // The file being replaced, if any: its mode and owner carry over.
    let existing = rustix::fs::statat(&dir_fd, file_name, rustix::fs::AtFlags::empty()).ok();
    let is_read_only = existing.is_some_and(|stat| {
        let access = rustix::fs::Access::WRITE_OK;
        let flags = rustix::fs::AtFlags::EACCESS;
        // (Root may write to any: the bits say what is wanted.)
        stat.st_mode & 0o222 == 0
            || rustix::fs::accessat(&dir_fd, file_name, access, flags)
                == Err(rustix::io::Errno::ACCESS)
    });
    if is_read_only {
        return Err(write_err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the file is read-only",
        )));
    }

    let tmp_fd = rustix::fs::openat(
        &dir_fd,
        &tmp_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        // Whatever it will be: who has it open keeps it open.
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|e| write_err(e.into()))?;

    // From here on the temp file exists: remove it on any failure, for as long
    // as it is that.
    #[cfg(test)]
    before::run(before::Point::Created);
    let mut tmp_name = tmp_name;
    let mut is_ours_still = true;
    let result = (|| -> std::io::Result<Exchanged> {
        let mut file = std::fs::File::from(tmp_fd);
        file.write_all(contents.as_bytes())?;
        let mut list = None;
        match &existing {
            Some(was) if private => give_owner(&file, was)?,
            Some(was) => list = give_access(&file, &target, was)?,
            None if private => {}
            None => rustix::fs::fchmod(&file, usual_mode())?,
        }
        rustix::fs::fsync(&file)?; // (Once: `sync_all` asks again after `EINTR`.)
        close_written(file)?;
        #[cfg(test)]
        before::run(before::Point::Look);
        if expected != Expect::Anything {
            lock(&dir_fd);
        }
        if matches!(expected, Expect::Text(_))
            && let Some(name) = rename_to_keep(&dir_fd, &tmp_name, file_name)?
        {
            tmp_name = name;
        }
        let rename =
            |flags| rustix::fs::renameat_with(&dir_fd, &tmp_name, &dir_fd, file_name, flags);
        match expected {
            Expect::Anything => {}
            Expect::Text(text) => {
                // By its path, as a link can lead somewhere else by now, and
                // where it led when this began, as it can do that twice.
                match std::fs::read(path) {
                    Ok(now) if now == text.as_bytes() => {}
                    Ok(_) => return Ok(Exchanged::No),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(Exchanged::No);
                    }
                    Err(err) => return Err(err),
                }
                // Nor is a change of who may read it undone.
                let now = rustix::fs::statat(&dir_fd, file_name, rustix::fs::AtFlags::empty()).ok();
                let (Some(was), Some(now)) = (&existing, &now) else {
                    return Ok(Exchanged::No);
                };
                if !same_access(was, now)
                    || !has_text(&dir_fd, file_name, text)?
                    || access_of(&dir_fd, file_name) != list
                {
                    return Ok(Exchanged::No);
                }
                #[cfg(test)]
                before::run(before::Point::Rename);
                let expected = (text, was, &list);
                is_ours_still = false;
                return exchange(&dir_fd, &tmp_name, file_name, expected, contents);
            }
            Expect::Nothing => match rename(RenameFlags::NOREPLACE) {
                Ok(()) => return Ok(Exchanged::Yes),
                Err(rustix::io::Errno::EXIST) => return Ok(Exchanged::No),
                // Not every filesystem can.
                Err(err) if is_unsupported(err) => {
                    let flags = rustix::fs::AtFlags::SYMLINK_NOFOLLOW;
                    if rustix::fs::statat(&dir_fd, file_name, flags).is_ok() {
                        return Ok(Exchanged::No);
                    }
                }
                Err(err) => return Err(err.into()),
            },
        }
        // Atomically replace the target with the temp file.
        rename(RenameFlags::empty())?;
        Ok(Exchanged::Yes)
    })();
    // Before another Duet has its turn: it would take this for a file to be kept.
    // (Gone already, unless nothing was exchanged.)
    if result.is_err() || (is_ours_still && matches!(result, Ok(Exchanged::No))) {
        let _ = rustix::fs::unlinkat(&dir_fd, &tmp_name, rustix::fs::AtFlags::empty());
    }
    unlock(&dir_fd);
    #[cfg(test)]
    before::run(before::Point::Unlocked);
    let kept = |is_saved| ConfigError::Kept {
        path: path.to_path_buf(),
        kept: parent.join(&tmp_name),
        is_saved,
    };
    let is_kept = match result {
        Ok(Exchanged::Yes) => false,
        Ok(Exchanged::YesAndKept) => true,
        Ok(Exchanged::No) => return Ok(Written::Not),
        Ok(Exchanged::NoAndKept) => return Err(kept(false)),
        Err(err) => return Err(write_err(err)),
    };
    // Make the directory-entry update itself durable.
    let synced = sync_folder(&dir_fd);
    remove_stale_temp_files(parent, &dir_fd, file_name);
    if is_kept {
        return Ok(Written::ButKept(kept(true)));
    }
    Ok(match synced {
        Ok(()) => Written::Durably,
        Err(source) => Written::ButNotSynced(ConfigError::NotSynced {
            path: path.to_path_buf(),
            source,
        }),
    })
}

fn sync_folder(dir: &rustix::fd::OwnedFd) -> std::io::Result<()> {
    #[cfg(test)]
    before::run(before::Point::Sync);
    #[cfg(test)]
    if tests::NO_SYNC.get() {
        return Err(std::io::Error::other("no sync"));
    }
    match rustix::fs::fsync(dir.as_fd()) {
        // Not every filesystem can do that with a folder.
        Ok(()) | Err(rustix::io::Errno::INVAL | rustix::io::Errno::OPNOTSUPP) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// `path` and, while that is a link, what it leads to: everything whose change
/// changes what is read at `path`. (At most the 40 links the kernel follows.)
pub(crate) fn links_from(path: &Path) -> Vec<PathBuf> {
    let mut all = vec![path.to_path_buf()];
    while let Some(link) = all.last().and_then(|last| std::fs::read_link(last).ok())
        && all.len() <= 40
    {
        let last = all.last().expect("begins with one");
        all.push(match last.parent() {
            Some(dir) => dir.join(link),
            None => link,
        });
    }
    all
}

/// How old a temp file is before it can be taken for one that was left.
const LEFT_AFTER: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Removes `<file_name>.tmp-<pid>-*` siblings whose process no longer
/// runs (a crash between creating and renaming the temp file), once they are
/// [`LEFT_AFTER`] old: the process of another Duet can't be seen from here if
/// one of the two runs in a container (as a Flatpak does) or on another
/// computer with the same home folder. Best effort: anything unexpected is left
/// alone.
fn remove_stale_temp_files(
    parent: &Path,
    dir_fd: &rustix::fd::OwnedFd,
    file_name: &std::ffi::OsStr,
) {
    let Some(file_name) = file_name.to_str() else {
        return;
    };
    let prefix = format!("{file_name}.tmp-");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
            continue;
        };
        let Some(pid) = rest.split('-').next().and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        let is_old = || {
            let changed = entry.metadata().and_then(|meta| meta.modified()).ok();
            // (None for one of the future: some clock is wrong.)
            changed.is_some_and(|at| at.elapsed().is_ok_and(|age| age > LEFT_AFTER))
        };
        if pid != std::process::id() && !Path::new(&format!("/proc/{pid}")).exists() && is_old() {
            let _ = rustix::fs::unlinkat(dir_fd, name.as_os_str(), rustix::fs::AtFlags::empty());
        }
    }
}

/// `path` with the symlinks in its final component followed (up to 40
/// hops, the kernel's own limit), so a write lands on the real file. A
/// path that does not exist yet, or is not a link, comes back unchanged;
/// a dangling link resolves to the file it names.
///
/// Links are followed only when it is safe to (see [`atomic_write`]):
/// every link on the way owned by `euid` or root, and for `euid == 0` the
/// final file existing and owned by root. Otherwise it is an error. `euid` is
/// a parameter so the rules can be tested without root.
fn resolve_symlinks(path: &Path, euid: u32) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;
    let refused = |why: &str| {
        let kind = std::io::ErrorKind::PermissionDenied;
        Err(std::io::Error::new(kind, why))
    };
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if meta.uid() != euid && meta.uid() != 0 {
                    return refused("the file is a link that belongs to another user");
                }
                let link = std::fs::read_link(&current)?;
                current = match current.parent() {
                    Some(dir) if link.is_relative() => dir.join(link),
                    _ => link,
                };
            }
            Ok(meta) => {
                if euid == 0 && current != path && meta.uid() != 0 {
                    return refused("the file is a link to a file of another user");
                }
                return Ok(current);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if euid == 0 && current != path {
                    return refused("the file is a link that leads nowhere");
                }
                return Ok(current);
            }
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::other("too many levels of symbolic links"))
}

/// Writes `contents` verbatim to a new backup file, fsync'd for durability,
/// per `docs/config-schema.md`'s migration backup naming
/// (`<file>.v<N>.bak-<unix_ts>`). Only those may read it who may read
/// `original`. A backup that is there stays: this one gets a number then. Gives
/// its path.
pub fn write_backup(backup_path: &Path, contents: &str, original: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt as _;
    crate::guard::assert_not_ui_thread(backup_path);
    let failed = |path: &Path, source| ConfigError::Backup {
        path: path.to_path_buf(),
        source,
    };
    let was = rustix::fs::stat(original).map_err(|err| failed(backup_path, err.into()))?;
    let mut at = backup_path.to_path_buf();
    let mut number = 1;
    let mut file = loop {
        let mut options = std::fs::OpenOptions::new();
        match options.write(true).create_new(true).mode(0o600).open(&at) {
            Ok(file) => break file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && number < 1000 => {
                let mut name = backup_path.as_os_str().to_os_string();
                name.push(format!("-{number}"));
                at = name.into();
                number += 1;
            }
            Err(err) => return Err(failed(&at, err)),
        }
    };
    let done = file
        .write_all(contents.as_bytes())
        .and_then(|()| give_access(&file, original, &was))
        .and_then(|_| Ok(rustix::fs::fsync(&file)?))
        .and_then(|()| close_written(file));
    match done {
        Ok(()) => Ok(at),
        Err(err) => {
            let _ = std::fs::remove_file(&at);
            Err(failed(&at, err))
        }
    }
}

/// Closes a file that was written to, and asks how that went: some drives (sshfs)
/// say only now that they could not keep it. As `duet_vfs::local::close_written`,
/// which this crate cannot use.
///
/// # Errors
/// If what was written may be lost. The file is closed then as well: this is not
/// to be tried again, not after `EINTR` either.
fn close_written(file: std::fs::File) -> std::io::Result<()> {
    let fd = std::os::fd::IntoRawFd::into_raw_fd(file);
    // SAFETY: `fd` was just given up by its only owner, and is not used again,
    // whatever the answer.
    unsafe { rustix::io::try_close(fd) }.map_err(std::io::Error::from)
}

/// Builds `<original>.v<schema_version>.bak-<unix_ts>` next to `path`, per
/// `docs/config-schema.md`'s migration section.
pub fn backup_path(path: &Path, from_version: u32, unix_ts: u64) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    path.with_file_name(format!("{file_name}.v{from_version}.bak-{unix_ts}"))
}

/// `<file_name>.tmp-<pid>-<nanos>-<number>`: two threads can ask at the same
/// nanosecond. [`remove_stale_temp_files`], also of an older Duet (whose names
/// have no number), goes by what is before the time.
fn tmp_file_name(file_name: &std::ffi::OsStr) -> std::ffi::OsString {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NUMBER: AtomicU64 = AtomicU64::new(0);
    let number = NUMBER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut name = file_name.to_os_string();
    name.push(format!(".tmp-{pid}-{nanos}-{number}"));
    name
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        /// The folder can't be synced.
        pub(crate) static NO_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn written(path: &Path, contents: &str, expected: Expect<'_>) -> bool {
        match atomic_write_over(path, contents, expected).unwrap() {
            Written::Not => false,
            Written::Durably => true,
            Written::ButNotSynced(err) | Written::ButKept(err) => panic!("{err}"),
        }
    }

    #[test]
    fn atomic_write_then_read_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        atomic_write(&path, "schema_version = 1\n").unwrap();
        assert_eq!(read_to_string(&path).unwrap(), "schema_version = 1\n");

        // Overwrite: no leftover temp files, content fully replaced.
        atomic_write(&path, "schema_version = 2\n").unwrap();
        assert_eq!(read_to_string(&path).unwrap(), "schema_version = 2\n");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp file(s) leaked: {leftovers:?}");
    }

    /// A symlinked config file stays a symlink, and the file it points
    /// at gets the new content.
    #[test]
    fn atomic_write_through_a_symlink_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("dotfiles");
        std::fs::create_dir(&real_dir).unwrap();
        let real = real_dir.join("settings.toml");
        std::fs::write(&real, "old\n").unwrap();
        let link = dir.path().join("settings.toml");
        std::os::unix::fs::symlink("dotfiles/settings.toml", &link).unwrap();

        atomic_write(&link, "new\n").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new\n");
        let leftovers = std::fs::read_dir(&real_dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp-")
            })
            .count();
        assert_eq!(leftovers, 0);
    }

    /// A link owned by someone other than the effective user (and root) is not
    /// followed. Uses an injected euid, so it runs unprivileged.
    #[test]
    fn a_link_owned_by_another_user_is_refused() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.toml");
        std::fs::write(&real, "old\n").unwrap();
        let link = dir.path().join("settings.toml");
        std::os::unix::fs::symlink("real.toml", &link).unwrap();
        let me = std::fs::symlink_metadata(&link).unwrap().uid();

        assert_eq!(resolve_symlinks(&link, me).unwrap(), real);
        // (Root's may be followed by anyone.)
        assert_eq!(resolve_symlinks(&link, me + 1).is_err(), me != 0);
    }

    /// As root, a link is followed only to a file root owns: a link (even
    /// root's own) to a user's file is refused.
    #[test]
    fn as_root_a_link_to_a_file_root_does_not_own_is_not_followed() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.toml");
        std::fs::write(&real, "old\n").unwrap();
        let link = dir.path().join("settings.toml");
        std::os::unix::fs::symlink("real.toml", &link).unwrap();
        if std::fs::metadata(&real).unwrap().uid() == 0 {
            return; // running as root: the target is root's, nothing to check
        }
        // Pretend root: the link is not root's either, and the target is
        // not root's -- both rules refuse.
        assert!(resolve_symlinks(&link, 0).is_err());
    }

    /// The real-uid case end to end: a link owned by someone else stays, and so
    /// does its file. Only constructible as root (chown of a symlink); skipped
    /// otherwise.
    #[test]
    fn a_foreign_link_is_left_alone_by_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.toml");
        std::fs::write(&real, "old\n").unwrap();
        let link = dir.path().join("settings.toml");
        std::os::unix::fs::symlink("real.toml", &link).unwrap();
        let chowned = rustix::fs::chownat(
            rustix::fs::CWD,
            &link,
            Some(rustix::fs::Uid::from_raw(65534)),
            None,
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        );
        if chowned.is_err() {
            return; // not root: covered by the injected-euid test above
        }
        assert!(atomic_write(&link, "new\n").is_err());
        assert!(link.is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "old\n");
    }

    /// A dangling relative link: the file is created where it points,
    /// relative to the link's directory, directories included.
    #[test]
    fn a_dangling_relative_link_creates_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("settings.toml");
        std::os::unix::fs::symlink("sub/dir/real.toml", &link).unwrap();
        atomic_write(&link, "new\n").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/dir/real.toml")).unwrap(),
            "new\n"
        );
    }

    /// Two links in a row, the second one relative to its own directory.
    #[test]
    fn a_two_link_chain_with_a_relative_second_hop_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        let real = dir.path().join("a/b/real.toml");
        std::fs::write(&real, "old\n").unwrap();
        std::os::unix::fs::symlink("b/real.toml", dir.path().join("a/hop")).unwrap();
        let link = dir.path().join("settings.toml");
        std::os::unix::fs::symlink(dir.path().join("a/hop"), &link).unwrap();
        atomic_write(&link, "new\n").unwrap();
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new\n");
        assert!(
            std::fs::symlink_metadata(dir.path().join("a/hop"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    /// A link loop is an error, and no temp file is left anywhere.
    #[test]
    fn a_link_loop_errors_without_a_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.toml");
        let b = dir.path().join("b.toml");
        std::os::unix::fs::symlink("b.toml", &a).unwrap();
        std::os::unix::fs::symlink("a.toml", &b).unwrap();
        assert!(atomic_write(&a, "new\n").is_err());
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp-")
            })
            .count();
        assert_eq!(leftovers, 0);
    }

    /// Setuid/setgid/sticky bits on the old file are not carried over.
    #[test]
    fn special_mode_bits_are_not_copied() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o2640)).unwrap();
        atomic_write(&path, "new\n").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o640);
    }

    /// The file at `path` was last written `ago`.
    fn written_ago(path: &Path, ago: std::time::Duration) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - ago)
            .unwrap();
    }

    /// A temp file left by a process that is gone is cleaned up by the
    /// next successful write an hour later; one of a live process is not, nor one
    /// that is newer: its process may only be out of sight.
    #[test]
    fn stale_temp_files_of_dead_processes_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        // One of today, and one of a version without the number.
        let today = tmp_file_name("settings.toml".as_ref());
        let today = today.into_string().unwrap();
        let older = today.rsplit_once('-').unwrap().0.to_string();
        let pid = std::process::id().to_string();
        for live in [today, older] {
            assert!(live.contains(&pid));
            let dead = dir.path().join(live.replacen(&pid, "4194304999", 1));
            let unseen = dir.path().join(live.replacen(&pid, "4194304998", 1));
            let live = dir.path().join(live);
            let minute = std::time::Duration::from_secs(60);
            for (file, ago) in [(&dead, 61), (&unseen, 59), (&live, 61)] {
                std::fs::write(file, "x").unwrap();
                written_ago(file, minute * ago);
            }
            atomic_write(&path, "new\n").unwrap();
            assert!(!dead.exists());
            assert!(live.exists() && unseen.exists());
        }
    }

    /// Some clock is wrong then, and says nothing of the file.
    #[test]
    fn a_temp_file_of_the_future_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let future = dir.path().join("settings.toml.tmp-4294967294-0");
        std::fs::write(&future, "x").unwrap();
        let file = std::fs::File::options().write(true).open(&future).unwrap();
        file.set_modified(std::time::SystemTime::now() + LEFT_AFTER * 24)
            .unwrap();
        atomic_write(&path, "new\n").unwrap();
        assert!(future.exists());
    }

    /// Somebody takes the temp file of a save for one that was left: the save
    /// fails, and the file is as it was.
    #[test]
    fn a_save_whose_temp_file_is_removed_fails() {
        for expected in [Expect::Text("old\n"), Expect::Anything] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.toml");
            std::fs::write(&path, "old\n").unwrap();
            let folder = dir.path().to_path_buf();
            before::set(before::Point::Look, move || {
                let left = beside(&folder);
                assert_eq!(left.len(), 1, "{left:?}");
                std::fs::remove_file(folder.join(&left[0])).unwrap();
            });
            let failed = atomic_write_over(&path, "new\n", expected);
            before::clear();
            assert!(
                matches!(failed, Err(ConfigError::Write { .. })),
                "{failed:?}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\n");
            assert_eq!(beside(dir.path()), Vec::<String>::new());
        }
    }

    #[test]
    fn no_two_temp_files_have_one_name() {
        const EACH: usize = 20_000;
        let names = || -> Vec<_> { (0..EACH).map(|_| tmp_file_name("x".as_ref())).collect() };
        let all: std::collections::HashSet<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4).map(|_| scope.spawn(names)).collect();
            let threads = threads.into_iter();
            threads.flat_map(|thread| thread.join().unwrap()).collect()
        });
        assert_eq!(all.len(), 4 * EACH);
    }

    /// As a package manager makes them: the user's link leads to one of root's,
    /// and that to a file of root's. `/proc/self/exe`-like links of root's are
    /// there on every Linux.
    #[test]
    fn a_link_through_one_of_roots_is_not_replaced() {
        use std::os::unix::fs::MetadataExt as _;
        let theirs = ["/bin", "/lib", "/sbin", "/etc/mtab"].map(Path::new);
        let is_link = |p: &&Path| {
            let meta = std::fs::symlink_metadata(p);
            meta.is_ok_and(|meta| meta.is_symlink() && meta.uid() == 0)
        };
        let me = rustix::process::geteuid().as_raw();
        let Some(theirs) = theirs.iter().copied().find(is_link).filter(|_| me != 0) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("settings.toml");
        std::os::unix::fs::symlink(theirs, &link).unwrap();
        let end = resolve_symlinks(&link, me).unwrap();
        assert!(end != link && !end.is_symlink(), "{end:?}");
        // (There is nothing to be written there.)
        assert!(atomic_write(&link, "new\n").is_err());
        assert_eq!(std::fs::read_link(&link).unwrap(), theirs);
    }

    #[test]
    fn a_read_only_file_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let err = atomic_write(&path, "new\n").unwrap_err().to_string();
        assert!(err.ends_with("the file is read-only"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// What is there right before the rename decides.
    #[test]
    fn what_changed_after_the_sync_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let put = |text: &'static str| {
            let path = path.clone();
            before::set(before::Point::Look, move || {
                std::fs::write(&path, text).unwrap();
            });
        };
        put("theirs\n");
        for expected in [Expect::Nothing, Expect::Text("old\n")] {
            assert!(!written(&path, "new\n", expected));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
        assert!(written(&path, "new\n", Expect::Text("theirs\n")));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        before::clear();
        std::fs::remove_file(&path).unwrap();
        assert!(!written(&path, "x\n", Expect::Text("new\n")));
        assert!(!path.exists());
        assert!(written(&path, "x\n", Expect::Nothing));
    }

    /// An editor puts its file there after the old one was looked at, and once
    /// more when it is about to come back. A link counts as another file.
    #[test]
    fn a_file_put_there_in_the_last_moment_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let put = |text: &'static str| {
            let path = path.clone();
            let own = path.with_file_name("theirs");
            move || {
                std::fs::write(&own, text).unwrap();
                std::fs::rename(&own, &path).unwrap();
            }
        };
        std::fs::write(&path, "old\n").unwrap();
        let old = Expect::Text("old\n");
        before::set(before::Point::Rename, put("theirs\n"));
        assert!(!written(&path, "new\n", old));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // A still newer one comes while theirs is about to go back.
        let dir_fd = rustix::fs::open(
            dir.path(),
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .unwrap();
        std::fs::write(&path, "theirs\n").unwrap();
        std::fs::write(dir.path().join("tmp"), "new\n").unwrap();
        before::set(before::Point::SwapBack, put("newer\n"));
        let (tmp, name) = ("tmp".as_ref(), "settings.toml".as_ref());
        let was = pin(&dir_fd, name).unwrap().1;
        let old_file = ("old\n", &was, &Some(None));
        let swapped = || exchange(&dir_fd, tmp, name, old_file, "new\n").unwrap();
        assert_eq!(swapped(), Exchanged::No);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "newer\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // Theirs stays if Duet's own can't be read when it is out again.
        std::fs::write(&path, "theirs\n").unwrap();
        std::fs::write(dir.path().join("tmp"), "new\n").unwrap();
        let at = path.clone();
        before::set(before::Point::SwapBack, move || {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o0)).unwrap();
        });
        assert_eq!(swapped(), Exchanged::No);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // Also a newer one that can't be read.
        std::fs::write(&path, "theirs\n").unwrap();
        std::fs::write(dir.path().join("tmp"), "new\n").unwrap();
        let newer = put("newer\n");
        let at = path.clone();
        before::set(before::Point::SwapBack, move || {
            use std::os::unix::fs::PermissionsExt as _;
            newer();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o0)).unwrap();
        });
        assert_eq!(swapped(), Exchanged::No);
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "newer\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        std::fs::write(&path, "old\n").unwrap();
        std::fs::write(dir.path().join("real"), "old\n").unwrap();
        let at = path.clone();
        before::set(before::Point::Rename, move || {
            let _ = std::fs::remove_file(&at);
            std::os::unix::fs::symlink("real", &at).unwrap();
        });
        assert!(!written(&path, "new\n", old));
        assert!(path.is_symlink());
        before::clear();
    }

    /// Somebody's file came out of the exchange, and `meanwhile` happens at
    /// `point` before it is back. What is at the path then, and beside it.
    fn while_it_goes_back(
        point: before::Point,
        meanwhile: impl Fn(&Path) + 'static,
    ) -> (Exchanged, String, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "theirs\n").unwrap();
        std::fs::write(dir.path().join("tmp"), "new\n").unwrap();
        let flags = OFlags::RDONLY | OFlags::DIRECTORY;
        let dir_fd = rustix::fs::open(dir.path(), flags, Mode::empty()).unwrap();
        let (tmp, name) = ("tmp".as_ref(), "settings.toml".as_ref());
        let was = pin(&dir_fd, name).unwrap().1;
        let at = path.clone();
        before::set(point, move || meanwhile(&at));
        let how = exchange(&dir_fd, tmp, name, ("old\n", &was, &Some(None)), "new\n").unwrap();
        before::clear();
        let text = std::fs::read_to_string(&path).unwrap();
        (how, text, beside(dir.path()))
    }

    /// An editor writes into Duet's file while that is in place: that is an edit
    /// as any other, whoever made the file.
    #[test]
    fn what_is_written_into_duets_own_file_meanwhile_stays() {
        for edit in ["mine\n", ""] {
            let (how, text, beside) = while_it_goes_back(before::Point::SwapBack, move |at| {
                std::fs::write(at, edit).unwrap();
            });
            assert_eq!((how, text.as_str()), (Exchanged::NoAndKept, edit));
            assert_eq!(beside, ["tmp"]);
        }

        // Neither edit is lost, and the user is told of the one that is not in
        // place.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "old\n").unwrap();
        let (own, at) = (dir.path().join("theirs"), path.clone());
        before::set(before::Point::Rename, move || {
            std::fs::write(&own, "one\n").unwrap();
            std::fs::rename(&own, &at).unwrap();
            let at = at.clone();
            before::and_then(before::Point::SwapBack, move || {
                std::fs::write(&at, "two\n").unwrap();
            });
        });
        let failed = atomic_write_over(&path, "new\n", Expect::Text("old\n"));
        before::clear();
        let Err(ConfigError::Kept { kept, is_saved, .. }) = failed else {
            panic!("{failed:?}");
        };
        assert!(!is_saved);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
        assert_eq!(std::fs::read_to_string(kept).unwrap(), "one\n");
    }

    /// What can't be put back is told as not saved if a newer one of theirs is
    /// where Duet's was.
    #[test]
    fn it_is_not_called_saved_if_something_else_is_in_place() {
        for (newer, expected) in [
            (None, Exchanged::YesAndKept),
            (Some("newer\n"), Exchanged::NoAndKept),
        ] {
            before::NO_WAY_BACK.set(true);
            let (how, text, beside) = while_it_goes_back(before::Point::SwapBack, move |at| {
                if let Some(newer) = newer {
                    std::fs::write(at.with_file_name("own"), newer).unwrap();
                    std::fs::rename(at.with_file_name("own"), at).unwrap();
                }
            });
            before::NO_WAY_BACK.set(false);
            assert_eq!((how, text.as_str()), (expected, newer.unwrap_or("new\n")));
            assert_eq!(beside, ["tmp"]);
        }
    }

    /// Another Duet has a file under such a name while it saves, and none once it
    /// lets go of the folder, if it saved or not.
    #[test]
    fn a_file_that_is_there_for_a_moment_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        for name in ["settings.toml.kept-1", "settings.toml.kept-2"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let moment = dir.path().join("settings.toml.kept-1");
        before::set(before::Point::KeptAgain, move || {
            std::fs::remove_file(&moment).unwrap();
        });
        assert_eq!(kept_files(&path), [dir.path().join("settings.toml.kept-2")]);
        before::clear();
    }

    /// Duet's file is removed, and a new one is made in the moment before the
    /// old one would be renamed there.
    #[test]
    fn a_newer_file_is_not_renamed_over() {
        let (how, text, beside) = while_it_goes_back(before::Point::SwapBack, |at| {
            std::fs::remove_file(at).unwrap();
            let at = at.to_path_buf();
            before::and_then(before::Point::NothingThere, move || {
                std::fs::write(&at, "newer\n").unwrap();
            });
        });
        assert_eq!((how, text.as_str()), (Exchanged::No, "newer\n"));
        assert_eq!(beside, Vec::<String>::new());
        // Nobody made one.
        let (how, text, beside) = while_it_goes_back(before::Point::SwapBack, |at| {
            std::fs::remove_file(at).unwrap();
        });
        assert_eq!((how, text.as_str()), (Exchanged::No, "theirs\n"));
        assert_eq!(beside, Vec::<String>::new());
    }

    /// Somebody writes into Duet's file, so that it goes back once more, and the
    /// file that would come out for it is removed: nothing is left to tell of.
    #[test]
    fn nothing_is_told_of_a_file_that_was_removed() {
        for removed in [true, false] {
            let (how, text, beside) = while_it_goes_back(before::Point::SwapBack, move |at| {
                std::fs::write(at, "mine\n").unwrap();
                let at = at.to_path_buf();
                before::and_then(before::Point::Back, move || {
                    if removed {
                        std::fs::remove_file(&at).unwrap();
                    }
                });
            });
            let (expected, left): (_, &[&str]) = match removed {
                true => (Exchanged::No, &[]),
                false => (Exchanged::NoAndKept, &["tmp"]),
            };
            assert_eq!((how, text.as_str()), (expected, "mine\n"));
            assert_eq!(beside, left);
        }
    }

    /// Whatever can't be told of the file under the other name, the user is
    /// told that it is there.
    #[test]
    fn what_stays_under_the_other_name_is_told() {
        for point in [before::Point::SwapBack, before::Point::Back] {
            let dir = tempfile::tempdir().unwrap();
            let link = dir.path().join("link.toml");
            let folder = dir.path().join("dotfiles");
            std::fs::create_dir(&folder).unwrap();
            let path = folder.join("settings.toml");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            std::fs::write(&path, "old\n").unwrap();
            let (own, at) = (folder.join("theirs"), path.clone());
            before::set(before::Point::Rename, move || {
                std::fs::write(&own, "theirs\n").unwrap();
                std::fs::rename(&own, &at).unwrap();
                before::and_then(point, || before::NO_FILES.set(true));
            });
            let failed = atomic_write_over(&link, "new\n", Expect::Text("old\n"));
            before::NO_FILES.set(false);
            before::clear();
            let left = beside(&folder);
            assert_eq!(left.len(), 1, "{left:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
            let Err(ConfigError::Kept { kept, is_saved, .. }) = failed else {
                panic!("{failed:?}");
            };
            assert_eq!(kept, folder.join(&left[0]));
            assert!(!is_saved);
            assert_eq!(kept_files(&link), [kept]);
        }
        assert_eq!(kept_files(Path::new("/nowhere/x")), Vec::<PathBuf>::new());
    }

    /// Another Duet that hangs with the lock costs a part of the time there is
    /// for quitting, and this one does not have it while it waits for the disk.
    #[test]
    fn the_lock_is_not_waited_for_long_nor_held_for_long() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "old\n").unwrap();
        let open = |dir: &Path| {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY;
            rustix::fs::open(dir, flags, Mode::empty()).unwrap()
        };
        let take = |dir: &rustix::fd::OwnedFd| {
            rustix::fs::flock(dir, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        };
        let other = open(dir.path());
        take(&other).unwrap();
        let mine = open(dir.path());
        let start = std::time::Instant::now();
        lock(&mine);
        // (Of 500 ms.)
        assert!(start.elapsed().as_millis() < 350, "{:?}", start.elapsed());
        assert!(written(&path, "new\n", Expect::Text("old\n")));
        drop(other);
        let is_free = std::rc::Rc::new(std::cell::Cell::new(false));
        let (says, at) = (is_free.clone(), dir.path().to_path_buf());
        before::set(before::Point::Sync, move || {
            says.set(take(&open(&at)).is_ok());
        });
        assert!(written(&path, "old\n", Expect::Text("new\n")));
        before::clear();
        assert!(is_free.get());
    }

    /// An access list: the owner rw, one other user, the group, the most that
    /// these two get, and the rest (linux/posix_acl_xattr.h).
    fn list_of(user: u16, group: u16, most: u16, others: u16) -> Vec<u8> {
        let mut list = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (0x01u16, 6u16, u32::MAX),
            (0x02, user, 12345),
            (0x04, group, u32::MAX),
            (0x10, most, u32::MAX),
            (0x20, others, u32::MAX),
        ] {
            list.extend(tag.to_le_bytes());
            list.extend(perm.to_le_bytes());
            list.extend(id.to_le_bytes());
        }
        list
    }

    /// Everybody may read the file but one user or the group. Where its list, or
    /// its group, can't be given to the new one, nobody else may.
    #[test]
    fn whom_an_access_list_shuts_out_is_not_let_in_without_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        for list in [list_of(0, 4, 4, 4), list_of(4, 0, 4, 4)] {
            for what in [&before::NO_ACCESS_LIST, &before::NO_GROUP] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("settings.toml");
                std::fs::write(&path, "0\n").unwrap();
                let flags = rustix::fs::XattrFlags::empty();
                if rustix::fs::setxattr(&path, ACCESS_LIST, &list, flags).is_err() {
                    eprintln!("skipped: no access lists on this filesystem");
                    return;
                }
                assert_eq!(mode(&path), 0o644);
                what.set(true);
                let backup = write_backup(&dir.path().join("backup"), "x", &path).unwrap();
                let is_written = written(&path, "1\n", Expect::Text("0\n"));
                what.set(false);
                assert!(is_written);
                for path in [&path, &backup] {
                    assert_eq!(mode(path), 0o600);
                }
            }
        }
        // Without a list the others stay what they are.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
        before::NO_GROUP.set(true);
        let is_written = written(&path, "1\n", Expect::Text("0\n"));
        before::NO_GROUP.set(false);
        assert!(is_written);
        assert_eq!(mode(&path), 0o604);
    }

    /// A list the file got while it was being saved, with the mode it had.
    #[test]
    fn an_access_list_given_meanwhile_is_not_undone() {
        use std::os::unix::fs::PermissionsExt as _;
        let flags = rustix::fs::XattrFlags::empty();
        for point in [before::Point::Look, before::Point::Rename] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.toml");
            std::fs::write(&path, "old\n").unwrap();
            // What it has already is no reason to wait.
            let (first, then) = (list_of(4, 4, 4, 4), list_of(0, 4, 4, 4));
            if rustix::fs::setxattr(&path, ACCESS_LIST, &first, flags).is_err() {
                eprintln!("skipped: no access lists on this filesystem");
                return;
            }
            assert!(written(&path, "older\n", Expect::Text("old\n")));
            for list in [then, first] {
                let (at, given) = (path.clone(), list.clone());
                before::set(point, move || {
                    rustix::fs::setxattr(&at, ACCESS_LIST, &given, flags).unwrap();
                });
                assert!(!written(&path, "new\n", Expect::Text("older\n")));
                assert_eq!(access_list(&path).unwrap().as_ref(), Some(&list));
                assert_eq!(beside(dir.path()), Vec::<String>::new());
                // Known by now.
                assert!(written(&path, "new\n", Expect::Text("older\n")));
                assert_eq!(access_list(&path).unwrap().as_ref(), Some(&list));
                before::clear();
                assert!(written(&path, "older\n", Expect::Text("new\n")));
            }
        }

        // Where files can't be exchanged there is only the look before.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "old\n").unwrap();
        let (at, list) = (path.clone(), list_of(0, 4, 4, 4));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let given = list.clone();
        before::set(before::Point::Look, move || {
            rustix::fs::setxattr(&at, ACCESS_LIST, &given, flags).unwrap();
        });
        before::NO_EXCHANGE.set(true);
        let is_written = written(&path, "new\n", Expect::Text("old\n"));
        before::NO_EXCHANGE.set(false);
        before::clear();
        assert!(!is_written);
        assert_eq!(access_list(&path).unwrap(), Some(list));
    }

    /// The group bits of a file with an access list are the most that list
    /// allows. Without the list they would let the group in.
    #[test]
    fn a_file_with_an_access_list_is_not_opened_to_its_group() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let list = list_of(4, 0, 4, 0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "0\n").unwrap();
        let flags = rustix::fs::XattrFlags::empty();
        if rustix::fs::setxattr(&path, ACCESS_LIST, &list, flags).is_err() {
            eprintln!("skipped: no access lists on this filesystem");
            return;
        }
        assert_eq!(mode(&path), 0o640);
        assert!(written(&path, "1\n", Expect::Text("0\n")));
        assert_eq!(mode(&path), 0o640);
        assert_eq!(access_list(&path).unwrap().as_ref(), Some(&list));
        let backup = write_backup(&dir.path().join("backup"), "x", &path).unwrap();
        assert_eq!(access_list(&backup).unwrap().as_ref(), Some(&list));

        before::NO_ACCESS_LIST.set(true);
        assert!(written(&path, "2\n", Expect::Text("1\n")));
        let backup = write_backup(&dir.path().join("backup"), "x", &path).unwrap();
        before::NO_ACCESS_LIST.set(false);
        for path in [&path, &backup] {
            assert_eq!(access_list(path).unwrap(), None);
            assert_eq!(mode(path), 0o600);
        }

        // A list that new files get from the folder is not the old file's.
        rustix::fs::setxattr(dir.path(), "system.posix_acl_default", &list, flags).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(written(&path, "3\n", Expect::Text("2\n")));
        assert_eq!((access_list(&path).unwrap(), mode(&path)), (None, 0o640));

        assert_eq!(without_group(0o664), 0o604);
        assert_eq!(without_group(0o604), 0o600);
        assert_eq!(without_group(0o640), 0o600);
    }

    /// The names of what is beside `settings.toml`.
    fn beside(dir: &Path) -> Vec<String> {
        let names = std::fs::read_dir(dir).unwrap();
        let names = names.map(|entry| entry.unwrap().file_name().into_string().unwrap());
        names.filter(|name| name != "settings.toml").collect()
    }

    /// What somebody wrote and can't be put back is left, and the error says
    /// where. So it is when Duet is killed at that moment, whoever saves next.
    #[test]
    fn a_file_that_cannot_go_back_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let (own, at) = (dir.path().join("theirs"), path.clone());
        std::fs::write(&path, "old\n").unwrap();
        let put = move || {
            std::fs::write(&own, "theirs\n").unwrap();
            std::fs::rename(&own, &at).unwrap();
        };
        before::set(before::Point::Rename, put);
        before::NO_WAY_BACK.set(true);
        let failed = atomic_write_over(&path, "new\n", Expect::Text("old\n"))
            .unwrap()
            .durable();
        before::NO_WAY_BACK.set(false);
        before::clear();
        let left = beside(dir.path());
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].starts_with("settings.toml.kept-"), "{left:?}");
        let said = failed.unwrap_err().to_string();
        assert!(said.contains(&left[0]), "{said}");
        for _ in 0..2 {
            assert!(written(&path, "next\n", Expect::Text("new\n")));
            assert!(written(&path, "new\n", Expect::Text("next\n")));
        }
        assert_eq!(beside(dir.path()), left);
        let kept = std::fs::read_to_string(dir.path().join(&left[0])).unwrap();
        assert_eq!(kept, "theirs\n");
    }

    #[test]
    fn a_mode_changed_meanwhile_is_not_undone() {
        use std::os::unix::fs::PermissionsExt as _;
        for point in [before::Point::Look, before::Point::Rename] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.toml");
            std::fs::write(&path, "old\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let at = path.clone();
            before::set(point, move || {
                std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o600)).unwrap();
            });
            assert!(!written(&path, "new\n", Expect::Text("old\n")));
            // Known by now.
            assert!(written(&path, "new\n", Expect::Text("old\n")));
            before::clear();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            assert_eq!(beside(dir.path()), Vec::<String>::new());
        }
    }

    /// The next Duet that has the folder finds no file of a save that was not made.
    #[test]
    fn an_own_file_is_gone_before_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "theirs\n").unwrap();
        let flags = OFlags::RDONLY | OFlags::DIRECTORY;
        let other = rustix::fs::open(dir.path(), flags, Mode::empty()).unwrap();
        let seen = std::rc::Rc::new(std::cell::Cell::new(None));
        let (saw, at) = (seen.clone(), dir.path().to_path_buf());
        before::set(before::Point::Unlocked, move || {
            let how = rustix::fs::FlockOperation::NonBlockingLockExclusive;
            let is_free = rustix::fs::flock(&other, how).is_ok();
            saw.set(Some((is_free, beside(&at).len())));
        });
        assert!(!written(&path, "new\n", Expect::Text("old\n")));
        before::clear();
        assert_eq!(seen.get(), Some((true, 0)));
    }

    /// The unfinished file is for nobody else, whatever it will be.
    #[test]
    fn a_new_file_is_private_until_it_is_whole() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let seen = std::rc::Rc::new(std::cell::Cell::new(0));
        let (at, saw) = (dir.path().to_path_buf(), seen.clone());
        before::set(before::Point::Created, move || {
            let names = beside(&at);
            assert_eq!(names.len(), 1, "{names:?}");
            assert_eq!(mode(&at.join(&names[0])), 0o600);
            saw.set(saw.get() + 1);
        });
        assert!(written(&path, "x\n", Expect::Nothing));
        // As any other new file, less what is not for a text.
        let usual = dir.path().join("usual");
        std::fs::write(&usual, "").unwrap();
        assert_eq!(mode(&path), mode(&usual) & 0o644);
        std::fs::remove_file(&usual).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(written(&path, "y\n", Expect::Text("x\n")));
        assert_eq!(mode(&path), 0o664);
        assert_eq!(seen.get(), 2);
        before::clear();
    }

    /// Killed with somebody's file under the other name: it is there for good.
    #[test]
    fn a_kill_before_the_way_back_costs_no_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "old\n").unwrap();
        let (own, at) = (dir.path().join("theirs"), path.clone());
        // Nothing after this moment is done, as after a kill.
        let killed = std::thread::spawn(move || {
            before::set(before::Point::SwapBack, || panic!("killed"));
            let dir_fd = rustix::fs::open(
                at.parent().unwrap(),
                OFlags::RDONLY | OFlags::DIRECTORY,
                Mode::empty(),
            )
            .unwrap();
            let was = pin(&dir_fd, "settings.toml".as_ref()).unwrap().1;
            // A pid that is no more, so that a later save cleans up after it.
            let tmp = at.with_file_name("settings.toml.tmp-4294967294-0");
            std::fs::write(&tmp, "new\n").unwrap();
            written_ago(&tmp, LEFT_AFTER * 2);
            let (tmp, name) = (tmp.file_name().unwrap(), at.file_name().unwrap());
            let kept = rename_to_keep(&dir_fd, tmp, name).unwrap().unwrap();
            std::fs::write(&own, "theirs\n").unwrap();
            std::fs::rename(&own, &at).unwrap();
            exchange(&dir_fd, &kept, name, ("old\n", &was, &Some(None)), "new\n")
        });
        assert!(killed.join().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        assert!(written(&path, "next\n", Expect::Text("new\n")));
        let left = beside(dir.path());
        assert_eq!(left.len(), 1, "{left:?}");
        let kept = std::fs::read_to_string(dir.path().join(&left[0])).unwrap();
        assert_eq!(kept, "theirs\n");
    }

    /// Several Duets save beside an editor that replaces the file: no edit is
    /// lost.
    #[test]
    fn no_edit_is_lost_among_several_writers() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const EDITS: usize = 150;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "edit 0\n").unwrap();
        let stop = AtomicBool::new(false);
        let lost = std::thread::scope(|threads| {
            for duet in 0..3 {
                let (path, stop) = (&path, &stop);
                threads.spawn(move || {
                    let mut count = 0;
                    while !stop.load(Ordering::Relaxed) {
                        let Ok(old) = std::fs::read_to_string(path) else {
                            continue;
                        };
                        count += 1;
                        let edit = old.lines().next().unwrap_or_default();
                        let new = format!("{edit}\nduet {duet}: {count}\n");
                        atomic_write_over(path, &new, Expect::Text(&old)).unwrap();
                    }
                });
            }
            let mut lost = Vec::new();
            for edit in 1..=EDITS {
                let line = format!("edit {edit}\n");
                let own = dir.path().join("theirs");
                std::fs::write(&own, &line).unwrap();
                std::fs::rename(&own, &path).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(3));
                // (For a moment another one can be there.)
                let is_there = (0..500).any(|_| {
                    let now = std::fs::read_to_string(&path).unwrap_or_default();
                    now.starts_with(&line) || {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        false
                    }
                });
                if !is_there {
                    lost.push(edit);
                }
            }
            stop.store(true, Ordering::Relaxed);
            lost
        });
        assert_eq!(lost, Vec::<usize>::new());
        assert_eq!(beside(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn where_files_cannot_be_exchanged_the_new_one_is_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "old\n").unwrap();
        before::NO_EXCHANGE.set(true);
        assert!(!written(&path, "new\n", Expect::Text("other\n")));
        assert!(written(&path, "new\n", Expect::Text("old\n")));
        before::NO_EXCHANGE.set(false);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// The link leads to one file when the write begins and to another, with
    /// the text that is expected, when it is looked at.
    #[test]
    fn a_link_that_leads_elsewhere_meanwhile_costs_neither_file() {
        let dir = tempfile::tempdir().unwrap();
        let [one, two] = ["one", "two"].map(|name| dir.path().join(name));
        std::fs::write(&one, "changed\n").unwrap();
        std::fs::write(&two, "old\n").unwrap();
        let link = dir.path().join("settings.toml");
        std::os::unix::fs::symlink("one", &link).unwrap();
        let at = link.clone();
        before::set(before::Point::Look, move || {
            std::fs::remove_file(&at).unwrap();
            std::os::unix::fs::symlink("two", &at).unwrap();
        });
        assert!(!written(&link, "new\n", Expect::Text("old\n")));
        before::clear();
        assert_eq!(std::fs::read_to_string(&one).unwrap(), "changed\n");
        assert_eq!(std::fs::read_to_string(&two).unwrap(), "old\n");
    }

    #[test]
    fn a_backup_is_as_private_as_the_file_and_replaces_none() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "x").unwrap();
        for mode in [0o600, 0o644] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let at = backup_path(&path, 0, u64::from(mode));
            let first = write_backup(&at, "first", &path).unwrap();
            let second = write_backup(&at, "second", &path).unwrap();
            assert_eq!(first, at);
            for (path, text) in [(&first, "first"), (&second, "second")] {
                assert_eq!(std::fs::read_to_string(path).unwrap(), text);
                let now = std::fs::metadata(path).unwrap().permissions().mode();
                assert_eq!(now & 0o777, mode);
            }
        }
    }

    /// A `0600` file stays `0600` after a rewrite.
    #[test]
    fn atomic_write_keeps_the_existing_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        atomic_write(&path, "new\n").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600);
    }

    /// A private file is `0600`, new or not.
    #[test]
    fn a_private_write_is_for_the_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        atomic_write_private(&path, "a\n").unwrap();
        assert_eq!(mode(), 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        atomic_write_private(&path, "b\n").unwrap();
        assert_eq!(mode(), 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "b\n");
    }

    /// A failed rename (the target name is a non-empty directory) leaves
    /// no temp file behind.
    #[test]
    fn a_failed_write_removes_its_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), "x").unwrap();
        assert!(atomic_write(&path, "new\n").is_err());
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp-")
            })
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn backup_path_matches_documented_naming() {
        let p = backup_path(
            Path::new("/home/x/.config/duet/settings.toml"),
            0,
            1_700_000_000,
        );
        assert_eq!(
            p,
            PathBuf::from("/home/x/.config/duet/settings.toml.v0.bak-1700000000")
        );
    }

    /// On the drive mounted at `DUET_TEST_DRIVE`, whose files are in
    /// `DUET_TEST_STORE` (`scripts/data-safety-fuse.sh`).
    #[test]
    #[ignore = "needs a FUSE driver: scripts/data-safety-fuse.sh"]
    fn a_file_the_drive_did_not_keep_replaces_nothing() {
        let at = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let Some((drive, store)) = at("DUET_TEST_DRIVE").zip(at("DUET_TEST_STORE")) else {
            eprintln!("skipped: DUET_TEST_DRIVE is not set");
            return;
        };
        for errno in ["EIO", "EINTR"] {
            let name = format!("lost-{errno}.toml");
            std::fs::write(store.join(&name), "old").unwrap();
            atomic_write(&drive.join(&name), "new").unwrap_err();
            assert_eq!(std::fs::read(store.join(&name)).unwrap(), b"old");
            write_backup(
                &drive.join(format!("lost-{errno}.bak")),
                "new",
                &store.join(&name),
            )
            .unwrap_err();
        }
        eprintln!("the settings were run on the given drive");
    }
}
