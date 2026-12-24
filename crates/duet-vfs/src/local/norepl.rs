// SPDX-License-Identifier: MIT
//! Renaming without replacing, also where the filesystem does not know
//! `RENAME_NOREPLACE`.
//!
//! The kernel hands `renameat2`'s flags to the filesystem, and several
//! refuse any flag with `EINVAL`: ntfs-3g, sshfs and other FUSE drivers
//! without the call (the kernel turns a driver's `ENOSYS` into `EINVAL`),
//! NFS, 9p. For those, in this order:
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
//!    linked) and where the filesystem has no hard links. For a folder that
//!    is safe too: the kernel lets a folder replace nothing but an empty
//!    folder. For anything else, an entry another program creates between
//!    the two calls is replaced. The check is the flagged call itself: the
//!    kernel looks the name up afresh and answers `EEXIST` before it asks
//!    the filesystem. That leaves the time from one system call to the
//!    next: some tens of microseconds on a local driver, about one round
//!    trip where the driver asks a server.
//!
//! `EINVAL` also means other things (a folder moved into itself, a name the
//! filesystem does not allow). None is hidden: the plain call runs into the
//! same one and its answer is what the caller gets.
//!
//! What a filesystem refuses is remembered per mount, and only once the
//! operation has succeeded without the flag. The key is the mount id that is
//! never used again (Linux 6.8); on older kernels nothing is remembered,
//! because a drive unmounted and mounted again with another driver can come
//! back under the same numbers, and then the weaker way would be taken where
//! the flag works. Once any mount is known to refuse, every rename without
//! replacing, on whichever mount, costs one more `statx`: to tell its mount.

use std::collections::BTreeMap;
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use duet_types::{ErrorKind, Result, VPath, VfsError};
use rustix::fs::{self, Access, AtFlags, RenameFlags};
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
    /// Both names are in one folder.
    pub same_folder: bool,
}

/// Every staging name starts with this.
const PRIVATE: &str = ".duet-partial-";
const SET_ASIDE: &str = ".renamed";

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
    let mut aside = names.from.file_name().unwrap_or_default().to_os_string();
    aside = partial_sibling_name(&aside);
    aside.push(SET_ASIDE);
    let real = Kernel {
        names,
        aside: names.from.with_file_name(aside),
        #[cfg(any(test, feature = "failpoints"))]
        refuse: crate::failpoint::refused_calls(shown),
    };
    match run(&real, &KNOWN) {
        Ok(()) => Ok(()),
        Err(Failed::Errno(e)) => Err(rustix_err(op, shown, e)),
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
                real.aside.file_name().unwrap_or_default().display()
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

/// Mounts known to refuse the flags, and whether they refuse links too.
struct Known {
    any: AtomicBool,
    mounts: Mutex<BTreeMap<u64, NoLinks>>,
}

type NoLinks = bool;

static KNOWN: Known = Known::new();

impl Known {
    const fn new() -> Known {
        Known {
            any: AtomicBool::new(false),
            mounts: Mutex::new(BTreeMap::new()),
        }
    }

    fn get(&self, mount: Option<u64>) -> Option<NoLinks> {
        let mounts = self.mounts.lock().unwrap_or_else(PoisonError::into_inner);
        mounts.get(&mount?).copied()
    }

    fn learn(&self, mount: Option<u64>, no_links: bool) {
        let Some(mount) = mount else { return };
        let mut mounts = self.mounts.lock().unwrap_or_else(PoisonError::into_inner);
        *mounts.entry(mount).or_default() |= no_links;
        self.any.store(true, Ordering::Relaxed);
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
    /// Whether the old name can be removed, as far as permissions say.
    fn may_unlink(&self) -> bool;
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
    // Asked first only if some mount is known to refuse: elsewhere the flag
    // works and this would be one more call for every file.
    let mut source = None;
    let mut no_links = None;
    if known.any.load(Ordering::Relaxed) {
        source = Some(fs.source()?);
        no_links = known.get(source.and_then(|s| s.mount));
    }
    if no_links.is_none() {
        match fs.flagged() {
            Err(e) if flag_refused(e) => {}
            other => return Ok(other?),
        }
    }
    let mut source = match source {
        Some(s) => s,
        None => fs.source()?,
    };

    let mut learned_no_links = false;
    if !source.is_dir && no_links != Some(true) && fs.may_unlink() {
        let mut link = fs.link();
        for _ in 0..TRIES {
            if !link.is_err_and(replaced) {
                break;
            }
            // `ENOENT` from here if it is really gone.
            source = fs.source()?;
            link = fs.link();
        }
        match link {
            Ok(()) => {
                known.learn(source.mount, false);
                // T-10.2.1 crash point: the entry has both names.
                crate::failpoint::hit("vfs.rename.linked", 0);
                return remove_old_name(fs, &source);
            }
            Err(e) if cannot_link(e) => learned_no_links = links_unknown(e),
            Err(e) => return Err(e.into()),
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
    fs.plain()?;
    known.learn(source.mount, learned_no_links);
    Ok(())
}

/// The second half of a rename by link: `source` was at the old name before
/// it, and whatever was there at the link has the new name as well.
fn remove_old_name(fs: &impl Calls, source: &Source) -> std::result::Result<(), Failed> {
    if fs.is_staged() {
        return unlink_old(fs, source.id());
    }
    // The file that was linked: possibly a newer one than `source`.
    let linked = match fs.at_new() {
        Ok(id) => id,
        // Somebody took it from there. The old name is still what it was.
        Err(Errno::NOENT) => return Err(Errno::NOENT.into()),
        Err(e) => return Err(Failed::BothNames(e)),
    };
    let mut aside = fs.set_aside();
    for _ in 0..TRIES {
        if !aside.is_err_and(replaced) {
            break;
        }
        match fs.source() {
            // Gone, or another file: the old name is not ours any more.
            Err(Errno::NOENT) => return Ok(()),
            Ok(now) if now.id() != linked => return Ok(()),
            _ => aside = fs.set_aside(),
        }
    }
    match aside {
        Ok(()) => {}
        Err(Errno::NAMETOOLONG) => return unlink_old(fs, linked),
        Err(e @ (Errno::PERM | Errno::ACCESS)) => return Err(undo_link(fs, linked, e)),
        Err(e) => return Err(Failed::BothNames(e)),
    }
    // T-10.2.1 crash point: the second name is the private one.
    crate::failpoint::hit("vfs.rename.set_aside", 0);
    let aside = fs.at_aside().map_err(Failed::Aside)?;
    if aside != linked {
        // Saved over the old name since the link (or the new name has been
        // replaced): it goes back where it was.
        fs.link_back().map_err(Failed::Aside)?;
    }
    match fs.unlink_aside() {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => return Err(Failed::Aside(e)),
    }
    if aside == source.id() && aside != linked {
        // The new name is not ours any more, and the file is where it was.
        return Err(Errno::EXIST.into());
    }
    Ok(())
}

/// Removes the old name where it is, if `linked` is still there.
fn unlink_old(fs: &impl Calls, linked: Id) -> std::result::Result<(), Failed> {
    match fs.source() {
        Ok(now) if now.id() == linked => {}
        Ok(_) | Err(Errno::NOENT) => return Ok(()),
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
        Ok(new) if new == linked => matches!(fs.unlink_new(), Ok(()) | Err(Errno::NOENT)),
        Ok(_) | Err(Errno::NOENT) => true,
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
    /// The private name, beside the old one.
    aside: std::path::PathBuf,
    #[cfg(any(test, feature = "failpoints"))]
    refuse: crate::failpoint::Refused,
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
            ino,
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

    fn may_unlink(&self) -> bool {
        if self.names.same_folder {
            // The link would be refused as well.
            return true;
        }
        let folder = match self.names.from.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        fs::accessat(
            self.names.from_dir,
            folder,
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::EACCESS,
        )
        .is_ok()
    }

    fn unlink(&self) -> std::result::Result<(), Errno> {
        fs::unlinkat(self.names.from_dir, self.names.from, AtFlags::empty())
    }

    fn at_new(&self) -> std::result::Result<Id, Errno> {
        id_at(self.names.to_dir, self.names.to)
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
        fs::renameat(n.from_dir, n.from, n.from_dir, &self.aside)
    }

    fn at_aside(&self) -> std::result::Result<Id, Errno> {
        id_at(self.names.from_dir, &self.aside)
    }

    fn unlink_aside(&self) -> std::result::Result<(), Errno> {
        fs::unlinkat(self.names.from_dir, &self.aside, AtFlags::empty())
    }

    fn link_back(&self) -> std::result::Result<(), Errno> {
        let n = self.names;
        fs::linkat(
            n.from_dir,
            &self.aside,
            n.from_dir,
            n.from,
            AtFlags::empty(),
        )
    }
}

fn id_at(dir: BorrowedFd<'_>, name: &Path) -> std::result::Result<Id, Errno> {
    let (_, dev, ino, _) = statx::rename_source(dir, name)?;
    Ok((dev, ino))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    use super::*;

    type Answer = std::result::Result<(), Errno>;

    /// A filesystem of two names, that says to each call what it is told
    /// to and otherwise does it. An entry is its inode number.
    struct Fake {
        entries: RefCell<BTreeMap<&'static str, u64>>,
        mount: Option<u64>,
        is_dir: bool,
        may_unlink: bool,
        flag: Answer,
        link: Answer,
        plain: Answer,
        unlink: Answer,
        unlink_new: Answer,
        set_aside: Answer,
        staged: bool,
        /// The call of that name fails once, without effect.
        stale: Cell<Option<(&'static str, Errno)>>,
        /// The old name goes at the next link.
        vanish: Cell<bool>,
        /// Another program's doing, right after the call of that name.
        meddle: Cell<Option<(&'static str, &'static str, u64)>>,
        calls: RefCell<Vec<&'static str>>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                entries: RefCell::new([("from", 1)].into()),
                mount: Some(7),
                is_dir: false,
                may_unlink: true,
                flag: Err(Errno::INVAL),
                link: Ok(()),
                plain: Ok(()),
                unlink: Ok(()),
                unlink_new: Ok(()),
                set_aside: Ok(()),
                staged: false,
                stale: Cell::new(None),
                vanish: Cell::new(false),
                meddle: Cell::new(None),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn did(&self, call: &'static str) {
            self.calls.borrow_mut().push(call);
            if let Some((after, name, ino)) = self.meddle.get()
                && after == call
            {
                self.entries.borrow_mut().insert(name, ino);
                self.meddle.set(None);
            }
        }

        fn once_stale(&self, call: &str) -> Answer {
            match self.stale.get() {
                Some((c, e)) if c == call => {
                    self.stale.set(None);
                    Err(e)
                }
                _ => Ok(()),
            }
        }

        fn at(&self, name: &str) -> Option<u64> {
            self.entries.borrow().get(name).copied()
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.take()
        }

        fn rename(&self) {
            let ino = self.entries.borrow_mut().remove("from").unwrap();
            self.entries.borrow_mut().insert("to", ino);
        }
    }

    impl Calls for Fake {
        fn source(&self) -> std::result::Result<Source, Errno> {
            self.did("source");
            Ok(Source {
                mount: self.mount,
                dev: 1,
                ino: Some(self.at("from").ok_or(Errno::NOENT)?),
                is_dir: self.is_dir,
            })
        }

        fn flagged(&self) -> Answer {
            let r = match self.flag {
                // A kernel without the call looks nothing up.
                Err(Errno::NOSYS) => Err(Errno::NOSYS),
                _ if self.at("from").is_none() => Err(Errno::NOENT),
                _ if self.at("to").is_some() => Err(Errno::EXIST),
                Ok(()) => {
                    self.rename();
                    Ok(())
                }
                e => e,
            };
            self.did("flagged");
            r
        }

        fn taken(&self) -> std::result::Result<bool, Errno> {
            let r = self.at("to").is_some();
            self.did("taken");
            Ok(r)
        }

        fn plain(&self) -> Answer {
            self.did("plain");
            self.plain?;
            self.rename();
            Ok(())
        }

        fn link(&self) -> Answer {
            if self.at("to").is_some() {
                return Err(Errno::EXIST);
            }
            self.once_stale("link")?;
            if self.vanish.take() {
                self.entries.borrow_mut().remove("from");
            }
            let r = self.link.map(|()| {
                let ino = self.at("from").unwrap();
                self.entries.borrow_mut().insert("to", ino);
            });
            self.did("link");
            r
        }

        fn may_unlink(&self) -> bool {
            self.may_unlink
        }

        fn unlink(&self) -> Answer {
            self.did("unlink");
            self.unlink?;
            self.entries.borrow_mut().remove("from");
            Ok(())
        }

        fn at_new(&self) -> std::result::Result<Id, Errno> {
            Ok((1, Some(self.at("to").ok_or(Errno::NOENT)?)))
        }

        fn unlink_new(&self) -> Answer {
            self.did("unlink_new");
            self.unlink_new?;
            self.entries.borrow_mut().remove("to");
            Ok(())
        }

        fn is_staged(&self) -> bool {
            self.staged
        }

        fn set_aside(&self) -> Answer {
            self.once_stale("set_aside")?;
            let r = self.set_aside.and_then(|()| {
                let ino = self.entries.borrow_mut().remove("from");
                let ino = ino.ok_or(Errno::NOENT)?;
                self.entries.borrow_mut().insert("aside", ino);
                Ok(())
            });
            self.did("set_aside");
            r
        }

        fn at_aside(&self) -> std::result::Result<Id, Errno> {
            Ok((1, Some(self.at("aside").ok_or(Errno::NOENT)?)))
        }

        fn unlink_aside(&self) -> Answer {
            self.did("unlink_aside");
            self.entries.borrow_mut().remove("aside");
            Ok(())
        }

        fn link_back(&self) -> Answer {
            self.did("link_back");
            if self.at("from").is_some() {
                return Err(Errno::EXIST);
            }
            let ino = self.at("aside").unwrap();
            self.entries.borrow_mut().insert("from", ino);
            Ok(())
        }
    }

    const REFUSALS: [Errno; 3] = [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP];

    #[test]
    fn where_the_flag_works_it_is_the_only_call() {
        let f = Fake {
            flag: Ok(()),
            ..Fake::new()
        };
        run(&f, &Known::new()).unwrap();
        assert_eq!(f.calls(), ["flagged"]);
        assert_eq!((f.at("from"), f.at("to")), (None, Some(1)));
    }

    #[test]
    fn a_refused_flag_falls_back_to_link_and_unlink() {
        for flag in REFUSALS {
            let f = Fake {
                flag: Err(flag),
                ..Fake::new()
            };
            run(&f, &Known::new()).unwrap();
            assert_eq!((f.at("from"), f.at("to")), (None, Some(1)), "{flag}");
            assert!(!f.calls().contains(&"plain"), "{flag}");
        }
    }

    #[test]
    fn without_links_it_is_checked_and_renamed() {
        for flag in REFUSALS {
            for link in [
                Errno::PERM,
                Errno::NOSYS,
                Errno::OPNOTSUPP,
                Errno::MLINK,
                Errno::from_raw_os_error(ENOTSUPP),
            ] {
                let f = Fake {
                    flag: Err(flag),
                    link: Err(link),
                    ..Fake::new()
                };
                run(&f, &Known::new()).unwrap();
                assert_eq!((f.at("from"), f.at("to")), (None, Some(1)));
                // Nothing between the check and the rename.
                let calls = f.calls();
                assert_eq!(calls[calls.len() - 3..], ["taken", "flagged", "plain"]);
            }
        }
    }

    /// Nothing at the new name is ever replaced, whichever way is taken,
    /// known or not, and whenever it got there before the last check.
    #[test]
    fn a_taken_name_is_never_replaced() {
        for flag in REFUSALS {
            for link in [Ok(()), Err(Errno::PERM), Err(Errno::NOSYS)] {
                for is_dir in [false, true] {
                    for known_before in [None, Some(false), Some(true)] {
                        for after in ["", "source", "flagged", "link"] {
                            let f = Fake {
                                flag: Err(flag),
                                link,
                                is_dir,
                                ..Fake::new()
                            };
                            let known = Known::new();
                            if let Some(no_links) = known_before {
                                known.learn(Some(7), no_links);
                            }
                            if after.is_empty() {
                                f.entries.borrow_mut().insert("to", 99);
                            } else {
                                f.meddle.set(Some((after, "to", 99)));
                            }
                            let r = run(&f, &known);
                            let calls = f.calls();
                            let what =
                                format!("{flag} {link:?} {known_before:?} {after} {calls:?}");
                            // After the last check there is no telling:
                            // the window the module docs own up to. And
                            // whoever overwrites the link itself after it
                            // was made means to.
                            let in_window = calls.ends_with(&["flagged", "plain"])
                                && after == "flagged"
                                && !calls[..calls.len() - 2].contains(&"flagged");
                            let over_the_link = after == "link" && link.is_ok() && !is_dir;
                            if in_window || over_the_link || f.meddle.get().is_some() {
                                continue;
                            }
                            assert_eq!(r, Err(Failed::Errno(Errno::EXIST)), "{what}");
                            assert_eq!(f.at("to"), Some(99), "{what}");
                            assert_eq!(f.at("from"), Some(1), "{what}");
                        }
                    }
                }
            }
        }
    }

    /// `EINVAL` for another reason (a folder into itself) comes out, and
    /// nothing is concluded from it.
    #[test]
    fn another_reason_for_einval_is_not_hidden_nor_remembered() {
        for is_dir in [true, false] {
            let f = Fake {
                is_dir,
                link: Err(Errno::INVAL),
                plain: Err(Errno::INVAL),
                ..Fake::new()
            };
            let known = Known::new();
            assert_eq!(run(&f, &known), Err(Failed::Errno(Errno::INVAL)));
            assert_eq!(known.get(Some(7)), None);
            assert!(!known.any.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn a_refusal_is_remembered_for_its_mount_only() {
        let known = Known::new();
        run(&Fake::new(), &known).unwrap();
        let f = Fake::new();
        run(&f, &known).unwrap();
        assert_eq!(f.calls(), ["source", "link", "set_aside", "unlink_aside"]);
        // Links refused as well: neither is tried in vain again.
        let no_links = Fake {
            link: Err(Errno::NOSYS),
            mount: Some(8),
            ..Fake::new()
        };
        run(&no_links, &known).unwrap();
        no_links.calls();
        no_links.entries.replace([("from", 1)].into());
        run(&no_links, &known).unwrap();
        assert_eq!(no_links.calls(), ["source", "taken", "flagged", "plain"]);
        // Another mount, and one the kernel gives no lasting id.
        for mount in [Some(9), None] {
            for _ in 0..2 {
                let f = Fake {
                    mount,
                    flag: Ok(()),
                    ..Fake::new()
                };
                run(&f, &known).unwrap();
                assert_eq!(f.calls().last(), Some(&"flagged"), "{mount:?}");
            }
        }
        assert_eq!(known.get(None), None);
    }

    /// `EPERM` can be about this one file.
    #[test]
    fn one_file_that_cannot_be_linked_does_not_condemn_the_mount() {
        let known = Known::new();
        let f = Fake {
            link: Err(Errno::PERM),
            ..Fake::new()
        };
        run(&f, &known).unwrap();
        assert_eq!(known.get(Some(7)), Some(false));
    }

    /// The three ways the old name goes: set aside, a staging file, a name
    /// too long to set aside.
    fn ways() -> [Fake; 3] {
        let staged = Fake {
            staged: true,
            ..Fake::new()
        };
        let long = Fake {
            set_aside: Err(Errno::NAMETOOLONG),
            ..Fake::new()
        };
        [Fake::new(), staged, long]
    }

    #[test]
    fn an_old_name_that_cannot_be_removed_is_reported_as_both_names() {
        for mut f in ways() {
            f.unlink = Err(Errno::IO);
            f.set_aside = f.set_aside.and(Err(Errno::IO));
            let r = run(&f, &Known::new());
            assert_eq!(r, Err(Failed::BothNames(Errno::IO)));
            assert_eq!((f.at("from"), f.at("to")), (Some(1), Some(1)));
        }
        // One known beforehand to be so is not linked at all.
        let f = Fake {
            may_unlink: false,
            plain: Err(Errno::ACCESS),
            ..Fake::new()
        };
        let r = run(&f, &Known::new());
        assert_eq!(r, Err(Failed::Errno(Errno::ACCESS)));
        assert_eq!((f.at("from"), f.at("to")), (Some(1), None));
    }

    /// A sticky or append-only folder: as with a rename, nothing changes and
    /// the error is the plain one.
    #[test]
    fn an_old_name_that_may_not_be_removed_takes_the_link_back() {
        for e in [Errno::PERM, Errno::ACCESS] {
            for case in ["", "stuck", "replaced"] {
                for mut f in ways() {
                    f.unlink = Err(e);
                    f.set_aside = f.set_aside.and(Err(e));
                    let (want, to) = match case {
                        "stuck" => {
                            f.unlink_new = Err(e);
                            (Failed::BothNames(e), Some(1))
                        }
                        // What another program put at the new name since
                        // is not touched.
                        "replaced" => {
                            let last = if f.staged || f.set_aside != Err(e) {
                                "unlink"
                            } else {
                                "set_aside"
                            };
                            f.meddle.set(Some((last, "to", 60)));
                            (Failed::Errno(e), Some(60))
                        }
                        _ => (Failed::Errno(e), None),
                    };
                    assert_eq!(run(&f, &Known::new()), Err(want), "{case}");
                    assert_eq!((f.at("from"), f.at("to")), (Some(1), to), "{case}");
                }
            }
        }
    }

    /// Another program saves over the old name, at any moment: what it saved
    /// is under one of the two names afterwards, and one file is never
    /// reported moved while it has both.
    #[test]
    fn a_file_saved_over_the_old_name_is_never_lost() {
        for after in ["flagged", "source", "link", "set_aside"] {
            let f = Fake::new();
            f.meddle.set(Some((after, "from", 50)));
            run(&f, &Known::new()).unwrap();
            assert!(f.meddle.get().is_none(), "{after}");
            let (from, to) = (f.at("from"), f.at("to"));
            assert!(from == Some(50) || to == Some(50), "{after}");
            assert_ne!(from, to, "{after}");
            assert_eq!(f.at("aside"), None, "{after}");
        }
    }

    /// ntfs-3g answers `ENOENT` for a name that was replaced just now.
    #[test]
    fn a_name_replaced_under_the_call_is_looked_up_again() {
        for e in [Errno::NOENT, Errno::STALE] {
            for call in ["link", "set_aside"] {
                let f = Fake::new();
                f.stale.set(Some((call, e)));
                run(&f, &Known::new()).unwrap();
                assert!(f.stale.get().is_none(), "{call}");
                assert_eq!((f.at("from"), f.at("to")), (None, Some(1)), "{call}");
            }
            // Replaced for good by then: that file stays.
            let f = Fake::new();
            f.stale.set(Some(("set_aside", e)));
            f.meddle.set(Some(("link", "from", 50)));
            run(&f, &Known::new()).unwrap();
            assert_eq!((f.at("from"), f.at("to")), (Some(50), Some(1)));
        }
        // Really gone.
        let f = Fake {
            link: Err(Errno::NOENT),
            ..Fake::new()
        };
        f.vanish.set(true);
        let r = run(&f, &Known::new());
        assert_eq!(r, Err(Failed::Errno(Errno::NOENT)));
    }

    /// Saved twice, once before the old name was set aside and once after:
    /// both are kept, and it is said where.
    #[test]
    fn what_cannot_be_put_back_is_kept_and_named() {
        struct Twice(Fake);
        impl Calls for Twice {
            fn source(&self) -> std::result::Result<Source, Errno> {
                self.0.source()
            }
            fn flagged(&self) -> Answer {
                self.0.flagged()
            }
            fn taken(&self) -> std::result::Result<bool, Errno> {
                self.0.taken()
            }
            fn plain(&self) -> Answer {
                self.0.plain()
            }
            fn link(&self) -> Answer {
                self.0.link()
            }
            fn may_unlink(&self) -> bool {
                true
            }
            fn unlink(&self) -> Answer {
                self.0.unlink()
            }
            fn at_new(&self) -> std::result::Result<Id, Errno> {
                self.0.at_new()
            }
            fn unlink_new(&self) -> Answer {
                self.0.unlink_new()
            }
            fn is_staged(&self) -> bool {
                false
            }
            fn set_aside(&self) -> Answer {
                self.0.set_aside()?;
                self.0.entries.borrow_mut().insert("from", 51);
                Ok(())
            }
            fn at_aside(&self) -> std::result::Result<Id, Errno> {
                self.0.at_aside()
            }
            fn unlink_aside(&self) -> Answer {
                self.0.unlink_aside()
            }
            fn link_back(&self) -> Answer {
                self.0.link_back()
            }
        }
        let f = Twice(Fake::new());
        f.0.meddle.set(Some(("link", "from", 50)));
        let r = run(&f, &Known::new());
        assert_eq!(r, Err(Failed::Aside(Errno::EXIST)));
        let at = |name| f.0.at(name);
        assert_eq!(
            (at("from"), at("to"), at("aside")),
            (Some(51), Some(1), Some(50))
        );
    }

    /// The new name replaced by another program's file in between: the one
    /// that was to be moved is still where it was.
    #[test]
    fn a_new_name_replaced_meanwhile_costs_nothing() {
        let f = Fake::new();
        f.meddle.set(Some(("set_aside", "to", 70)));
        // Replaced after the look at it: like a file replaced after a move.
        run(&f, &Known::new()).unwrap();
        assert_eq!((f.at("from"), f.at("to")), (None, Some(70)));
        let f = Fake::new();
        f.meddle.set(Some(("link", "to", 70)));
        let r = run(&f, &Known::new());
        assert_eq!(r, Err(Failed::Errno(Errno::EXIST)));
        assert_eq!((f.at("from"), f.at("to")), (Some(1), Some(70)));
    }

    #[test]
    fn a_set_aside_name_is_recognised_for_its_own_file_only() {
        let mut name = partial_sibling_name("a-b.txt".as_ref());
        name.push(SET_ASIDE);
        let name = name.to_str().unwrap();
        assert!(set_aside_for(name, "a-b.txt"), "{name}");
        assert!(!set_aside_for(name, "b.txt"));
        assert!(!set_aside_for(name, "a-b.txt.renamed"));
        assert!(!set_aside_for(".duet-partial-1-a.txt", "a.txt"));
        assert!(!set_aside_for("a.txt.renamed", "a.txt"));
        assert!(!set_aside_for(".duet-partial-.renamed", ""));
    }

    /// Errors that are about the operation come out as they are.
    #[test]
    fn errors_of_the_link_that_are_not_about_links_are_returned() {
        for e in [Errno::XDEV, Errno::NOSPC, Errno::IO, Errno::ROFS] {
            let f = Fake {
                link: Err(e),
                ..Fake::new()
            };
            assert_eq!(run(&f, &Known::new()), Err(Failed::Errno(e)));
            assert!(!f.calls().contains(&"plain"));
        }
    }
}
