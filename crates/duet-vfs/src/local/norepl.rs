// SPDX-License-Identifier: MIT
//! Renaming without replacing, also where the filesystem does not know
//! `RENAME_NOREPLACE`.
//!
//! The kernel hands `renameat2`'s flags to the filesystem, and several
//! refuse any flag with `EINVAL`: ntfs-3g, sshfs and other FUSE drivers
//! without the call (the kernel turns a driver's `ENOSYS` into `EINVAL`),
//! NFS, 9p. The flagged call is made first every time all the same: before
//! the kernel asks the filesystem it looks both names up and checks the
//! permissions, the sticky bit and that the new name is free. If the
//! filesystem then refuses, in this order:
//!
//! 1. **A second link, then the first name removed**, for anything but a
//!    folder. `linkat` never replaces, so this is as safe against
//!    overwriting as the flag. The first name is not removed where it is:
//!    another program may save over it at any moment, and would lose what
//!    it saved. It is renamed to a private name ([`set_aside_for`]),
//!    whatever is there by then; if that is the file that was linked, the
//!    private name is removed, otherwise it is given its name back. A crash
//!    in between leaves the file whole under two names, the second being
//!    the old one or the private one. A copy's own staging file is removed
//!    directly: nobody else writes there. So is a name too long to be given
//!    a private one, after one more look at it (the gap is the same as in
//!    2).
//! 2. **A check, then a plain rename**, for folders (which cannot be
//!    linked) and where the filesystem has no hard links, or numbers them
//!    so that they cannot be told (below). For a folder that is safe too:
//!    the kernel lets a folder replace nothing but an empty folder. For
//!    anything else, an entry another program creates between the two calls
//!    is replaced. The check is the flagged call itself, made again: the
//!    kernel looks the name up afresh. That leaves the time from one system
//!    call to the next: some tens of microseconds on a local driver, about
//!    one round trip where the driver asks a server.
//!
//! **Which file is which** is told by inode number, and a driver need not
//! have useful ones: libfuse gives every *name* its own unless the driver
//! opts out (sshfs does not), others give 0, one number for everything, or
//! another at every look. So before the first link on a mount Duet looks at
//! empty files of its own ([`SCRATCH`]): one, a link to it, and another. If
//! the first two do not have one number, or the third has it as well, files
//! are renamed by 2 there, and so is a file that has no number itself. Only a
//! staging file is linked all the same: its old name is Duet's alone and goes
//! without a look. If the file to remove then does not seem to be the one that
//! was linked, the scratch files are made again: where the numbers have stopped
//! telling, it probably is, and is left under both names, with an error that
//! says so. The same if one of the two has no number: that never makes them
//! one file ([`same_file`]).
//!
//! **Durability**: nothing is flushed. After a power cut a file renamed by 1
//! can have both names or, where the driver keeps no journal (ntfs-3g), none,
//! as with a plain rename there. A flush between the link and the removal
//! would prevent the latter and costs some 25 ms for every file (measured
//! on an SSD).
//!
//! `EINVAL` also means other things (a folder moved into itself, a name the
//! filesystem does not allow). None is hidden: the plain call runs into the
//! same one and its answer is what the caller gets.
//!
//! What was found out about links is remembered per mount. The key is the
//! mount id that is never used again (Linux 6.8); on older kernels nothing
//! is remembered, because a drive unmounted and mounted again with another
//! driver can come back under the same numbers.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use duet_types::{ErrorKind, Result, VPath, VfsError};
use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};
use rustix::io::Errno;

use super::pathutil::{partial_sibling_name, rustix_err};
use super::{guard, statx};

/// The kernel's own `ENOTSUPP`, which some NFS servers' answers become.
const ENOTSUPP: i32 = 524;

/// One entry to rename: where it is and where it goes, each relative to a
/// folder descriptor.
pub struct Names<'a> {
    pub from_dir: BorrowedFd<'a>,
    pub from: &'a Path,
    pub to_dir: BorrowedFd<'a>,
    pub to: &'a Path,
}

/// Every staging name starts with this.
const PRIVATE: &str = ".duet-partial-";
const SET_ASIDE: &str = ".renamed";
/// What the three scratch names end with that tell how links are numbered
/// (`.duet-partial-<random>-duet-link-numbers`). A crash can leave them
/// behind, empty.
pub const SCRATCH: &str = "duet-link-numbers";

/// Whether `name` is the private name an entry called `old_name` had while
/// its rename was finished (module docs).
pub fn set_aside_for(name: &str, old_name: &str) -> bool {
    name.strip_prefix(PRIVATE)
        .and_then(|n| n.strip_suffix(SET_ASIDE))
        .and_then(|n| n.strip_suffix(old_name))
        .is_some_and(|random| {
            random.len() > 1 && random.ends_with('-') && !random[..random.len() - 1].contains('-')
        })
}

/// Renames without ever replacing what is at the new name, as far as the
/// filesystem allows (module docs). `shown` is the path errors name, `op`
/// the call they name.
///
/// # Errors
/// As for `renameat2(RENAME_NOREPLACE)`: `Conflict` if the new name is
/// taken. `Fatal` if the entry ended up under two names because the old one
/// could not be removed.
pub fn rename_no_replace(names: &Names<'_>, op: &str, shown: &VPath) -> Result<()> {
    guard::assert_not_ui_thread();
    let real = Kernel {
        names,
        aside: OnceCell::new(),
        #[cfg(any(test, feature = "failpoints"))]
        refuse: crate::failpoint::refused_calls(shown),
    };
    match run(&real, &KNOWN) {
        Ok(()) => Ok(()),
        Err(Failed::Errno(e)) => Err(rustix_err(op, shown, e)),
        // (The writer that made the staging file removes that name again.)
        Err(Failed::BothNames(e)) if real.is_staged() => Err(half_done(
            op,
            shown,
            e,
            "the file is whole under its new name, but its temporary one could not be removed at \
             first",
        )),
        Err(Failed::BothNames(e)) => Err(half_done(
            op,
            shown,
            e,
            "the entry is now under its new name and still under the old one",
        )),
        Err(Failed::Aside(e)) => Err(half_done(
            op,
            shown,
            e,
            &format!(
                "the entry has its new name, and what was at the old one is now called {}",
                real.aside().file_name().unwrap_or_default().display()
            ),
        )),
    }
}

/// `Fatal` whatever the errno: something did change.
fn half_done(op: &str, shown: &VPath, e: Errno, now: &str) -> Box<VfsError> {
    Box::new(
        VfsError::new(
            ErrorKind::Fatal,
            format!(
                "{op}: this filesystem renames in several steps, and not all of them worked: \
                 {now} ({e})"
            ),
        )
        .with_path(shown.clone())
        .with_source(std::io::Error::from(e)),
    )
}

/// What was found out about a mount that refuses the flags.
#[derive(Clone, Copy, Default)]
struct Links {
    /// It has no hard links.
    none: bool,
    /// Whether an inode number says which file it is.
    numbers: Option<bool>,
}

struct Known(Mutex<BTreeMap<u64, Links>>);

static KNOWN: Known = Known::new();

impl Known {
    const fn new() -> Known {
        Known(Mutex::new(BTreeMap::new()))
    }

    fn get(&self, mount: Option<u64>) -> Links {
        let mounts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        mount
            .and_then(|mount| mounts.get(&mount).copied())
            .unwrap_or_default()
    }

    fn learn(&self, mount: Option<u64>, what: impl FnOnce(&mut Links)) {
        let Some(mount) = mount else { return };
        let mut mounts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        what(mounts.entry(mount).or_default());
    }
}

/// What is at the old name.
#[derive(Clone, Copy)]
struct Source {
    /// The never reused id of its mount, if the kernel has one.
    mount: Option<u64>,
    dev: u64,
    ino: Option<u64>,
    is_dir: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Failed {
    Errno(Errno),
    /// Linked to the new name; the old one is there as well.
    BothNames(Errno),
    /// Linked to the new name; what was at the old one is at the private one.
    Aside(Errno),
}

impl From<Errno> for Failed {
    fn from(e: Errno) -> Self {
        Failed::Errno(e)
    }
}

/// Device and inode.
type Id = (u64, Option<u64>);

/// Whether two names are one file. `None`: a number is missing, so that
/// cannot be told.
fn same_file(a: Id, b: Id) -> Option<bool> {
    if a.0 != b.0 {
        return Some(false);
    }
    Some(a.1? == b.1?)
}

impl Source {
    fn id(&self) -> Id {
        (self.dev, self.ino)
    }
}

/// The system calls, so that tests can stand in a filesystem.
trait Calls {
    fn source(&self) -> std::result::Result<Source, Errno>;
    /// `renameat2(RENAME_NOREPLACE)`.
    fn flagged(&self) -> std::result::Result<(), Errno>;
    /// Whether the new name is taken.
    fn taken(&self) -> std::result::Result<bool, Errno>;
    fn plain(&self) -> std::result::Result<(), Errno>;
    fn link(&self) -> std::result::Result<(), Errno>;
    fn unlink(&self) -> std::result::Result<(), Errno>;
    /// What is at the new name.
    fn at_new(&self) -> std::result::Result<Id, Errno>;
    fn unlink_new(&self) -> std::result::Result<(), Errno>;
    /// Whether the old name is one of Duet's own staging names.
    fn is_staged(&self) -> bool;
    /// Renames the old name, whatever is there, to the private one.
    fn set_aside(&self) -> std::result::Result<(), Errno>;
    fn at_aside(&self) -> std::result::Result<Id, Errno>;
    fn unlink_aside(&self) -> std::result::Result<(), Errno>;
    /// Links the private name back to the old one (`EEXIST` if taken).
    fn link_back(&self) -> std::result::Result<(), Errno>;
    /// Renames it back, replacing.
    fn rename_back(&self) -> std::result::Result<(), Errno>;
    /// Whether files made for the purpose show that an inode number says
    /// which file it is here.
    fn numbers_tell_files(&self) -> std::result::Result<bool, Errno>;
}

/// Whether the error may mean that the filesystem (or the kernel, or a
/// sandbox) does not take the flag.
fn flag_refused(e: Errno) -> bool {
    matches!(e, Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP)
}

/// Whether the entry the kernel had looked up was replaced before the
/// filesystem got to act: what a FUSE driver that works by path (ntfs-3g) and
/// NFS answer then, although the name is there with another file.
fn replaced(e: Errno) -> bool {
    matches!(e, Errno::NOENT | Errno::STALE)
}

/// How often a call is made again after [`replaced`].
const TRIES: usize = 16;

/// Before the next try: on a busy machine the driver can be made to wait
/// between its two steps, longer than all the tries take.
///
/// It sleeps on the thread it is called on, which for `LocalFs` is an async
/// worker, like the calls themselves: 1 ms (the kernel may round it up a
/// little) from the fourth try on, so 12 to 13 ms for a name that is really
/// gone, once for each of the few loops of a rename.
fn pause_after(tries: usize) {
    if tries >= 4 {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// `call`, made again if there is nothing at the old name: ntfs-3g replaces a
/// file in two steps, and in between has none of that name. `ENOENT` if it is
/// really gone; then the call has done nothing.
fn while_missing<T>(
    call: impl Fn() -> std::result::Result<T, Errno>,
) -> std::result::Result<T, Errno> {
    let mut answer = call();
    for tries in 1..TRIES {
        if !matches!(answer, Err(Errno::NOENT)) {
            break;
        }
        pause_after(tries);
        answer = call();
    }
    answer
}

/// What is at the old name ([`while_missing`]).
fn source_there(fs: &impl Calls) -> std::result::Result<Source, Errno> {
    while_missing(|| fs.source())
}

/// Whether the error means that the filesystem has no hard links at all.
fn links_unknown(e: Errno) -> bool {
    matches!(e, Errno::NOSYS | Errno::OPNOTSUPP) || e.raw_os_error() == ENOTSUPP
}

/// Whether this entry cannot be linked, though it may be renamed. `EPERM`
/// is also how the kernel refuses links on a filesystem without them, a
/// link to somebody else's file (`fs.protected_hardlinks`), and how sshfs
/// reports any failure of the server's.
fn cannot_link(e: Errno) -> bool {
    links_unknown(e) || matches!(e, Errno::PERM | Errno::MLINK | Errno::INVAL)
}

fn run(fs: &impl Calls, known: &Known) -> std::result::Result<(), Failed> {
    match while_missing(|| fs.flagged()) {
        Err(e) if flag_refused(e) => {}
        other => return Ok(other?),
    }
    let mut source = source_there(fs)?;
    let links = known.get(source.mount);
    if !source.is_dir
        && !links.none
        // Nobody else writes to a staging name: no number is needed for it.
        && (fs.is_staged() || source.ino.is_some() && numbers_tell_files(fs, &source, known))
    {
        let link = while_replaced(
            || fs.link(),
            || {
                // `ENOENT` from here if it is really gone.
                source = source_there(fs)?;
                Ok(fs.is_staged() || source.ino.is_some())
            },
        );
        match link? {
            // The file there now has no number.
            None => {}
            Some(Err(e)) if cannot_link(e) => {
                if links_unknown(e) {
                    known.learn(source.mount, |links| links.none = true);
                }
            }
            Some(Err(e)) => return Err(e.into()),
            Some(Ok(())) => {
                // T-10.2.1 crash point: the entry has both names.
                crate::failpoint::hit("vfs.rename.linked", 0);
                return remove_old_name(fs, &source, known);
            }
        }
    }

    // The flagged call looks up afresh but may not exist at all (`ENOSYS`);
    // `taken` always looks, but may be answered from a cache. Last the one
    // the kernel makes.
    if fs.taken()? {
        return Err(Errno::EXIST.into());
    }
    match fs.flagged() {
        Err(e) if flag_refused(e) => {}
        other => return Ok(other?),
    }
    Ok(fs.plain()?)
}

/// `call`, made again as long as it answers that the name was [`replaced`]
/// and `ours`, which looks at the name, says that it is still to be done.
/// `None` if not.
fn while_replaced(
    call: impl Fn() -> std::result::Result<(), Errno>,
    mut ours: impl FnMut() -> std::result::Result<bool, Errno>,
) -> std::result::Result<Option<std::result::Result<(), Errno>>, Errno> {
    let mut answer = call();
    for tries in 1..=TRIES {
        if !answer.is_err_and(replaced) {
            break;
        }
        pause_after(tries);
        if !ours()? {
            return Ok(None);
        }
        answer = call();
    }
    Ok(Some(answer))
}

/// The second half of a rename by link: `source` was at the old name before
/// it, and whatever was there at the link has the new name as well.
fn remove_old_name(
    fs: &impl Calls,
    source: &Source,
    known: &Known,
) -> std::result::Result<(), Failed> {
    if fs.is_staged() {
        return match fs.unlink() {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(Failed::BothNames(e)),
        };
    }
    // The file that was linked: possibly a newer one than `source`.
    let linked = match fs.at_new() {
        Ok(id) => id,
        // Somebody took it from there. The old name is still what it was.
        Err(Errno::NOENT) => return Err(Errno::NOENT.into()),
        Err(e) => return Err(Failed::BothNames(e)),
    };
    // Whether what is there instead is the linked file; `None`: nothing is.
    let instead = std::cell::Cell::new(None);
    let aside = while_replaced(
        || fs.set_aside(),
        || match fs.source() {
            // Gone, or another file: the old name is not ours any more.
            Err(Errno::NOENT) => {
                instead.set(None);
                Ok(false)
            }
            Ok(now) => {
                let same = same_file(now.id(), linked);
                instead.set(Some(same));
                Ok(same == Some(true))
            }
            Err(_) => Ok(true),
        },
    );
    // It can have been done whatever the answer is (a server that did it
    // answers the repeated request with "no such file"). Then what was moved is
    // at the private name, and that can be what another program had just saved.
    let done = |answer: std::result::Result<(), Errno>| answer.is_ok() || fs.at_aside().is_ok();
    let aside = match aside? {
        Some(answer) if done(answer) => Ok(()),
        Some(answer) => answer,
        None if done(Err(Errno::NOENT)) => Ok(()),
        None => {
            return match instead.get() {
                None => Ok(()),
                Some(same) => not_ours(fs, source, known, same),
            };
        }
    };
    match aside {
        Ok(()) => {}
        Err(Errno::NAMETOOLONG) => return unlink_old(fs, linked, source, known),
        Err(e @ (Errno::PERM | Errno::ACCESS)) => return Err(undo_link(fs, linked, e)),
        Err(e) => return Err(Failed::BothNames(e)),
    }
    // T-10.2.1 crash point: the second name is the private one.
    crate::failpoint::hit("vfs.rename.set_aside", 0);
    let aside = fs.at_aside().map_err(Failed::Aside)?;
    let same = same_file(aside, linked);
    let mut is_left = true;
    if same != Some(true) {
        // Saved over the old name since the link (or the new name has been
        // replaced): it goes back where it was.
        is_left = give_back(fs).map_err(Failed::Aside)?;
    }
    if is_left {
        match fs.unlink_aside() {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => return Err(Failed::Aside(e)),
        }
    }
    if same != Some(true) {
        not_ours(fs, source, known, same)?;
    }
    if aside == source.id() && aside != linked {
        // The new name is not ours any more, and the file is where it was.
        return Err(Errno::EXIST.into());
    }
    Ok(())
}

/// Whether an inode number says which file it is on `source`'s mount.
/// `false` as well if that cannot be found out (no space, say); then nothing
/// is remembered.
fn numbers_tell_files(fs: &impl Calls, source: &Source, known: &Known) -> bool {
    if let Some(answer) = known.get(source.mount).numbers {
        return answer;
    }
    let Ok(answer) = fs.numbers_tell_files() else {
        return false;
    };
    known.learn(source.mount, |links| links.numbers = Some(answer));
    answer
}

/// What is at the old name is not (`same`: [`same_file`]) known to be the file
/// that was linked, and stays. An error if a number is missing, or the numbers
/// no longer tell files apart: then it can be the same one, under two names.
fn not_ours(
    fs: &impl Calls,
    source: &Source,
    known: &Known,
    same: Option<bool>,
) -> std::result::Result<(), Failed> {
    if same.is_some() && fs.numbers_tell_files() != Ok(false) {
        return Ok(());
    }
    known.learn(source.mount, |links| links.numbers = Some(false));
    Err(Failed::BothNames(Errno::EXIST))
}

/// Gives what was set aside its old name again, without replacing. Whether
/// the private name is still there.
fn give_back(fs: &impl Calls) -> std::result::Result<bool, Errno> {
    match fs.link_back() {
        Ok(()) => {
            // T-10.2.1 crash point: it has the old name and the private one.
            crate::failpoint::hit("vfs.rename.given_back", 0);
            Ok(true)
        }
        // A folder, or another user's file: looked up and renamed, with the
        // gap the module docs describe.
        Err(e) if cannot_link(e) => match source_there(fs) {
            Err(Errno::NOENT) => fs.rename_back().map(|()| false),
            Ok(_) => Err(Errno::EXIST),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Removes the old name where it is, if `linked` is still there.
fn unlink_old(
    fs: &impl Calls,
    linked: Id,
    source: &Source,
    known: &Known,
) -> std::result::Result<(), Failed> {
    match fs.source() {
        Ok(now) => match same_file(now.id(), linked) {
            Some(true) => {}
            same => return not_ours(fs, source, known, same),
        },
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(Failed::BothNames(e)),
    }
    match fs.unlink() {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e @ (Errno::PERM | Errno::ACCESS)) => Err(undo_link(fs, linked, e)),
        Err(e) => Err(Failed::BothNames(e)),
    }
}

/// The old name may not be removed (another user's file in a sticky folder,
/// an append-only folder), which a rename would have said before it did
/// anything: takes the link back. Only that link: what another program has
/// put at the new name since is left, and then nothing of ours is there.
fn undo_link(fs: &impl Calls, linked: Id, e: Errno) -> Failed {
    let undone = match fs.at_new() {
        Ok(new) => match same_file(new, linked) {
            Some(true) => matches!(fs.unlink_new(), Ok(()) | Err(Errno::NOENT)),
            // Another file's, unless the numbers no longer say so.
            Some(false) => fs.numbers_tell_files() != Ok(false),
            None => false,
        },
        Err(Errno::NOENT) => true,
        Err(_) => false,
    };
    if undone {
        Failed::Errno(e)
    } else {
        Failed::BothNames(e)
    }
}

struct Kernel<'a> {
    names: &'a Names<'a>,
    /// See [`Kernel::aside`].
    aside: OnceCell<PathBuf>,
    #[cfg(any(test, feature = "failpoints"))]
    refuse: crate::failpoint::Refused,
}

impl Kernel<'_> {
    /// The private name, beside the old one.
    fn aside(&self) -> &Path {
        self.aside.get_or_init(|| {
            let from = self.names.from;
            let mut name = partial_sibling_name(from.file_name().unwrap_or_default());
            name.push(SET_ASIDE);
            from.with_file_name(name)
        })
    }

    /// The device and inode number of a name.
    fn id_at(&self, dir: BorrowedFd<'_>, name: &Path) -> std::result::Result<Id, Errno> {
        let (_, dev, ino, _) = statx::rename_source(dir, name)?;
        Ok((dev, self.number(ino, dir, name)))
    }

    /// As the driver shows it; 0 is none.
    #[cfg(any(test, feature = "failpoints"))]
    fn number(&self, ino: Option<u64>, dir: BorrowedFd<'_>, name: &Path) -> Option<u64> {
        use crate::failpoint::Numbers;
        use std::hash::{Hash, Hasher};
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let ino = ino?;
        Some(match self.refuse.numbers {
            Numbers::PerFile => ino,
            Numbers::One => 1,
            Numbers::Changing => NEXT.fetch_add(1, Ordering::Relaxed),
            Numbers::PerName => {
                let mut hash = std::hash::DefaultHasher::new();
                (ino, fs::fstat(dir).ok()?.st_ino, name).hash(&mut hash);
                hash.finish()
            }
        })
    }

    #[cfg(not(any(test, feature = "failpoints")))]
    fn number(&self, ino: Option<u64>, _: BorrowedFd<'_>, _: &Path) -> Option<u64> {
        ino
    }
}

impl Calls for Kernel<'_> {
    fn source(&self) -> std::result::Result<Source, Errno> {
        let (mount, dev, ino, is_dir) = statx::rename_source(self.names.from_dir, self.names.from)?;
        // A refusal made up for a test must not be remembered for the mount
        // the test shares with others.
        #[cfg(any(test, feature = "failpoints"))]
        let mount = mount.filter(|_| !self.refuse.flags);
        Ok(Source {
            mount,
            dev,
            ino: self.number(ino, self.names.from_dir, self.names.from),
            is_dir,
        })
    }

    fn flagged(&self) -> std::result::Result<(), Errno> {
        let n = self.names;
        #[cfg(any(test, feature = "failpoints"))]
        if self.refuse.flags {
            // As the kernel does for ntfs-3g: both names are looked up
            // before the filesystem is asked.
            fs::statat(n.from_dir, n.from, AtFlags::SYMLINK_NOFOLLOW)?;
            return Err(if self.taken()? {
                Errno::EXIST
            } else {
                Errno::INVAL
            });
        }
        fs::renameat_with(n.from_dir, n.from, n.to_dir, n.to, RenameFlags::NOREPLACE)
    }

    fn taken(&self) -> std::result::Result<bool, Errno> {
        match fs::statat(self.names.to_dir, self.names.to, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn plain(&self) -> std::result::Result<(), Errno> {
        let n = self.names;
        fs::renameat(n.from_dir, n.from, n.to_dir, n.to)
    }

    fn link(&self) -> std::result::Result<(), Errno> {
        let n = self.names;
        #[cfg(any(test, feature = "failpoints"))]
        if self.refuse.links {
            return Err(Errno::NOSYS);
        }
        // Without `SYMLINK_FOLLOW`: a symlink is linked itself.
        fs::linkat(n.from_dir, n.from, n.to_dir, n.to, AtFlags::empty())
    }

    fn unlink(&self) -> std::result::Result<(), Errno> {
        fs::unlinkat(self.names.from_dir, self.names.from, AtFlags::empty())
    }

    fn at_new(&self) -> std::result::Result<Id, Errno> {
        self.id_at(self.names.to_dir, self.names.to)
    }

    fn unlink_new(&self) -> std::result::Result<(), Errno> {
        fs::unlinkat(self.names.to_dir, self.names.to, AtFlags::empty())
    }

    fn is_staged(&self) -> bool {
        let name = self.names.from.file_name().unwrap_or_default();
        name.as_encoded_bytes().starts_with(PRIVATE.as_bytes())
    }

    fn set_aside(&self) -> std::result::Result<(), Errno> {
        let n = self.names;
        fs::renameat(n.from_dir, n.from, n.from_dir, self.aside())
    }

    fn at_aside(&self) -> std::result::Result<Id, Errno> {
        self.id_at(self.names.from_dir, self.aside())
    }

    fn unlink_aside(&self) -> std::result::Result<(), Errno> {
        fs::unlinkat(self.names.from_dir, self.aside(), AtFlags::empty())
    }

    fn link_back(&self) -> std::result::Result<(), Errno> {
        let n = self.names;
        fs::linkat(
            n.from_dir,
            self.aside(),
            n.from_dir,
            n.from,
            AtFlags::empty(),
        )
    }

    fn rename_back(&self) -> std::result::Result<(), Errno> {
        let n = self.names;
        fs::renameat(n.from_dir, self.aside(), n.from_dir, n.from)
    }

    fn numbers_tell_files(&self) -> std::result::Result<bool, Errno> {
        let dir = self.names.from_dir;
        let [one, link, other] = std::array::from_fn(|_| {
            let name = partial_sibling_name(SCRATCH.as_ref());
            self.names.from.with_file_name(name)
        });
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mode = Mode::RUSR | Mode::WUSR;
        // Closed again at once: some drivers number an open file apart.
        let make = |name: &Path| fs::openat(dir, name, flags | OFlags::NOFOLLOW, mode).map(drop);
        let mut made: Vec<&Path> = Vec::new();
        let mut look = || {
            make(&one)?;
            made.push(&one);
            fs::linkat(dir, &one, dir, &link, AtFlags::empty())?;
            made.push(&link);
            make(&other)?;
            made.push(&other);
            // T-10.2.1 crash point: all scratch files are there.
            crate::failpoint::hit("vfs.rename.numbers", 0);
            let (one, link) = (self.id_at(dir, &one)?, self.id_at(dir, &link)?);
            let other = self.id_at(dir, &other)?;
            Ok(one.1.is_some() && one == link && other.1.is_some() && one != other)
        };
        let answer = look();
        for name in made {
            let _ = fs::unlinkat(dir, name, AtFlags::empty());
        }
        answer
    }
}

#[cfg(test)]
mod tests;
