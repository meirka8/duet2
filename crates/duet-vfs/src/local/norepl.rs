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
//! **Which file is which** is told by inode number, and a driver may give
//! every *name* its own (libfuse does unless the driver opts out; sshfs
//! does not). A link that shows the number the old name had before is
//! proof enough. If it shows another, either the old name was saved over in
//! that moment or the numbers mean nothing there, and Duet finds out with an
//! empty file of its own and a link to it ([`SCRATCH`]). Where they mean
//! nothing the link is taken back and 2 is taken.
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
use rustix::fs::{self, Access, AtFlags, Mode, OFlags, RenameFlags};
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
/// What the two scratch names end with that tell how links are numbered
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
    /// Whether two links to one file have the same inode number.
    same_number: Option<bool>,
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

impl Source {
    fn id(&self) -> Id {
        (self.dev, self.ino)
    }
}

/// Whether the two are certainly one number (a filesystem may give none).
fn same(a: Id, b: Id) -> bool {
    a.1.is_some() && a == b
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
    /// Renames it back, replacing.
    fn rename_back(&self) -> std::result::Result<(), Errno>;
    /// Whether a file made for the purpose and a link to it have the same
    /// inode number here.
    fn links_have_one_number(&self) -> std::result::Result<bool, Errno>;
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

/// What is at the old name, where the kernel has just found something. Asked
/// again if there is nothing: ntfs-3g replaces a file in two steps, and in
/// between has none of that name. `ENOENT` if it is really gone.
fn source_there(fs: &impl Calls) -> std::result::Result<Source, Errno> {
    let mut source = fs.source();
    for _ in 1..TRIES {
        if !matches!(source, Err(Errno::NOENT)) {
            break;
        }
        source = fs.source();
    }
    source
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
    match fs.flagged() {
        Err(e) if flag_refused(e) => {}
        other => return Ok(other?),
    }
    let mut source = source_there(fs)?;
    let links = known.get(source.mount);
    // Nobody else writes to a staging name: no number is needed for it.
    let usable = !links.none && (fs.is_staged() || links.same_number != Some(false));

    let mut learned_no_links = false;
    if !source.is_dir && usable && fs.may_unlink() {
        let mut link = fs.link();
        for _ in 0..TRIES {
            if !link.is_err_and(replaced) {
                break;
            }
            source = source_there(fs)?;
            link = fs.link();
        }
        match link {
            Ok(()) => {
                // T-10.2.1 crash point: the entry has both names.
                crate::failpoint::hit("vfs.rename.linked", 0);
                match remove_old_name(fs, &source, known)? {
                    Then::Done => return Ok(()),
                    Then::RenamePlainly => {}
                }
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
    if learned_no_links {
        known.learn(source.mount, |links| links.none = true);
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Then {
    Done,
    /// The link is gone again, and nothing else has changed.
    RenamePlainly,
}

/// The second half of a rename by link: `source` was at the old name before
/// it, and whatever was there at the link has the new name as well.
fn remove_old_name(
    fs: &impl Calls,
    source: &Source,
    known: &Known,
) -> std::result::Result<Then, Failed> {
    if fs.is_staged() {
        return unlink_old(fs, source.id()).map(|()| Then::Done);
    }
    // The file that was linked: possibly a newer one than `source`.
    let linked = match fs.at_new() {
        Ok(id) => id,
        // Somebody took it from there. The old name is still what it was.
        Err(Errno::NOENT) => return Err(Errno::NOENT.into()),
        Err(e) => return Err(Failed::BothNames(e)),
    };
    if !same(linked, source.id()) {
        match fs.source() {
            // Linked after it was saved over.
            Ok(now) if same(now.id(), linked) => {}
            Ok(_) if one_number_per_file(fs, source, known) => {}
            Ok(_) => return take_link_back(fs, linked),
            // Gone: the new name is the only one.
            Err(Errno::NOENT) => return Ok(Then::Done),
            Err(e) => return Err(Failed::BothNames(e)),
        }
    }
    let mut aside = fs.set_aside();
    for _ in 0..TRIES {
        if !aside.is_err_and(replaced) {
            break;
        }
        match fs.source() {
            // Gone, or another file: the old name is not ours any more.
            Err(Errno::NOENT) => return Ok(Then::Done),
            Ok(now) if now.id() != linked => return Ok(Then::Done),
            _ => aside = fs.set_aside(),
        }
    }
    match aside {
        Ok(()) => {}
        Err(Errno::NAMETOOLONG) => return unlink_old(fs, linked).map(|()| Then::Done),
        Err(e @ (Errno::PERM | Errno::ACCESS)) => return Err(undo_link(fs, linked, e)),
        Err(e) => return Err(Failed::BothNames(e)),
    }
    // T-10.2.1 crash point: the second name is the private one.
    crate::failpoint::hit("vfs.rename.set_aside", 0);
    let aside = fs.at_aside().map_err(Failed::Aside)?;
    let mut is_left = true;
    if aside != linked {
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
    if aside == source.id() && aside != linked {
        // The new name is not ours any more, and the file is where it was.
        return Err(Errno::EXIST.into());
    }
    Ok(Then::Done)
}

/// Whether an inode number says which file it is on `source`'s mount.
/// `false` as well if that cannot be found out (no space, say); then nothing
/// is remembered.
fn one_number_per_file(fs: &impl Calls, source: &Source, known: &Known) -> bool {
    if let Some(answer) = known.get(source.mount).same_number {
        return answer;
    }
    let Ok(answer) = fs.links_have_one_number() else {
        return false;
    };
    known.learn(source.mount, |links| links.same_number = Some(answer));
    answer
}

/// Removes the link just made at the new name, which had the number `linked`
/// then.
fn take_link_back(fs: &impl Calls, linked: Id) -> std::result::Result<Then, Failed> {
    match fs.at_new() {
        Ok(now) if now == linked => {}
        // Another program's by now.
        Ok(_) => return Err(Errno::EXIST.into()),
        Err(Errno::NOENT) => return Ok(Then::RenamePlainly),
        Err(e) => return Err(Failed::BothNames(e)),
    }
    match fs.unlink_new() {
        Ok(()) | Err(Errno::NOENT) => Ok(Then::RenamePlainly),
        Err(e) => Err(Failed::BothNames(e)),
    }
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
        Err(e) if cannot_link(e) => match fs.source() {
            Err(Errno::NOENT) => fs.rename_back().map(|()| false),
            Ok(_) => Err(Errno::EXIST),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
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
/// put at the new name since is left, and then nothing of ours is there. (For
/// a staging file that is not certain, its link may only be numbered
/// differently: then it is reported as there.)
fn undo_link(fs: &impl Calls, linked: Id, e: Errno) -> Failed {
    let undone = match fs.at_new() {
        Ok(new) if new == linked => matches!(fs.unlink_new(), Ok(()) | Err(Errno::NOENT)),
        Ok(_) => !fs.is_staged(),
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

    #[cfg(any(test, feature = "failpoints"))]
    fn number(&self, ino: Option<u64>, dir: BorrowedFd<'_>, name: &Path) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        if !self.refuse.numbers {
            return ino;
        }
        let mut hash = std::hash::DefaultHasher::new();
        (ino?, fs::fstat(dir).ok()?.st_ino, name).hash(&mut hash);
        Some(hash.finish())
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

    fn links_have_one_number(&self) -> std::result::Result<bool, Errno> {
        let dir = self.names.from_dir;
        let scratch = || {
            let name = partial_sibling_name(SCRATCH.as_ref());
            self.names.from.with_file_name(name)
        };
        let (one, two) = (scratch(), scratch());
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        // Closed before it is linked: some drivers number an open file apart.
        drop(fs::openat(
            dir,
            &one,
            flags | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?);
        let linked = fs::linkat(dir, &one, dir, &two, AtFlags::empty());
        let answer = linked.and_then(|()| {
            // T-10.2.1 crash point: both scratch files are there.
            crate::failpoint::hit("vfs.rename.numbers", 0);
            let (a, b) = (self.id_at(dir, &one)?, self.id_at(dir, &two)?);
            Ok(same(a, b))
        });
        for (name, made) in [(&one, true), (&two, linked.is_ok())] {
            if made {
                let _ = fs::unlinkat(dir, name, AtFlags::empty());
            }
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    use super::*;

    type Answer = std::result::Result<(), Errno>;

    /// A filesystem of two names, that says to each call what it is told
    /// to and otherwise does it. An entry is its inode number; where each
    /// name has its own, a link's is 1000 more than its file's.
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
        link_back: Answer,
        staged: bool,
        own_numbers: bool,
        /// The scratch file cannot be made.
        no_scratch: bool,
        /// The call of that name fails once, without effect.
        stale: Cell<Option<(&'static str, Errno)>>,
        /// So many looks at the old name find nothing there.
        hidden: Cell<usize>,
        /// The old name goes at the next link.
        vanish: Cell<bool>,
        /// Another program's doing, right after the call of that name.
        meddle: Cell<Option<(&'static str, &'static str, u64)>>,
        /// And after that.
        then: Cell<Option<(&'static str, &'static str, u64)>>,
        /// The old name goes right after the call of that name.
        gone_after: Cell<Option<&'static str>>,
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
                link_back: Ok(()),
                staged: false,
                own_numbers: false,
                no_scratch: false,
                stale: Cell::new(None),
                hidden: Cell::new(0),
                vanish: Cell::new(false),
                meddle: Cell::new(None),
                then: Cell::new(None),
                gone_after: Cell::new(None),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn did(&self, call: &'static str) {
            self.calls.borrow_mut().push(call);
            if let Some((after, name, ino)) = self.meddle.get()
                && after == call
            {
                self.entries.borrow_mut().insert(name, ino);
                self.meddle.set(self.then.take());
            }
            if self.gone_after.get() == Some(call) {
                self.entries.borrow_mut().remove("from");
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
            if self.hidden.get() > 0 {
                self.hidden.set(self.hidden.get() - 1);
                return Err(Errno::NOENT);
            }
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
                let own = if self.own_numbers { 1000 } else { 0 };
                self.entries.borrow_mut().insert("to", ino + own);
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
            let r = if self.at("from").is_some() {
                Err(Errno::EXIST)
            } else {
                self.link_back.map(|()| {
                    let ino = self.at("aside").unwrap();
                    self.entries.borrow_mut().insert("from", ino);
                })
            };
            self.did("link_back");
            r
        }

        fn rename_back(&self) -> Answer {
            self.did("rename_back");
            let ino = self.entries.borrow_mut().remove("aside").unwrap();
            self.entries.borrow_mut().insert("from", ino);
            Ok(())
        }

        fn links_have_one_number(&self) -> std::result::Result<bool, Errno> {
            self.did("scratch");
            if self.no_scratch {
                return Err(Errno::NOSPC);
            }
            Ok(!self.own_numbers)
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

    /// Another program replaces the old name through a driver that has no file
    /// of that name for a moment: the entry is not taken for gone.
    #[test]
    fn a_name_that_is_missing_for_a_moment_is_looked_for_again() {
        for staged in [false, true] {
            let f = Fake {
                staged,
                ..Fake::new()
            };
            f.hidden.set(3);
            run(&f, &Known::new()).unwrap();
            assert_eq!((f.at("from"), f.at("to")), (None, Some(1)));
        }
        let f = Fake::new();
        f.gone_after.set(Some("flagged"));
        assert_eq!(run(&f, &Known::new()), Err(Failed::Errno(Errno::NOENT)));
        assert_eq!(f.at("to"), None);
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
                    for known_before in [false, true] {
                        for after in ["", "source", "flagged", "link"] {
                            let f = Fake {
                                flag: Err(flag),
                                link,
                                is_dir,
                                ..Fake::new()
                            };
                            let known = Known::new();
                            known.learn(Some(7), |links| links.none = known_before);
                            if after.is_empty() {
                                f.entries.borrow_mut().insert("to", 99);
                            } else {
                                f.meddle.set(Some((after, "to", 99)));
                            }
                            let r = run(&f, &known);
                            let calls = f.calls();
                            let what =
                                format!("{flag} {link:?} {known_before:?} {after} {calls:?}");
                            // Whoever overwrites the link itself after it
                            // was made means to.
                            let linked = link.is_ok() && !is_dir && !known_before;
                            if after == "link" && linked || f.meddle.get().is_some() {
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
            assert!(known.0.lock().unwrap().is_empty());
        }
    }

    /// The kernel looks at permissions before it asks the filesystem, so the
    /// flagged call comes first also where it is bound to be refused: a file
    /// that may not be renamed (sticky folder) is not linked.
    #[test]
    fn the_flagged_call_is_always_made_first() {
        let known = Known::new();
        run(&Fake::new(), &known).unwrap();
        for e in [Errno::PERM, Errno::ACCESS] {
            let f = Fake {
                flag: Err(e),
                ..Fake::new()
            };
            assert_eq!(run(&f, &known), Err(Failed::Errno(e)));
            assert_eq!(f.calls(), ["flagged"]);
        }
    }

    #[test]
    fn what_links_do_is_remembered_for_the_mount_only() {
        let no_links = || Fake {
            link: Err(Errno::NOSYS),
            ..Fake::new()
        };
        let own_numbers = || Fake {
            own_numbers: true,
            ..Fake::new()
        };
        for fake in [no_links, own_numbers] as [fn() -> Fake; 2] {
            let known = Known::new();
            let linked = |mount| {
                let f = Fake { mount, ..fake() };
                run(&f, &known).unwrap();
                f.calls().contains(&"link")
            };
            assert!(linked(Some(7)));
            assert!(!linked(Some(7)));
            // Another mount, and one the kernel gives no lasting id.
            assert!(linked(Some(9)));
            assert!(linked(None));
            assert!(linked(None));
        }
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
        assert!(!known.get(Some(7)).none);
    }

    /// Where every name has a number of its own (sshfs), a link cannot be
    /// told from another file: it is taken back and the file renamed, with
    /// one name at the end, whatever was found out before and however long
    /// the name.
    #[test]
    fn names_with_numbers_of_their_own_are_renamed_plainly() {
        for no_scratch in [false, true] {
            for set_aside in [Ok(()), Err(Errno::NAMETOOLONG)] {
                let known = Known::new();
                for _ in 0..2 {
                    let f = Fake {
                        own_numbers: true,
                        no_scratch,
                        set_aside,
                        ..Fake::new()
                    };
                    run(&f, &known).unwrap();
                    assert_eq!((f.at("from"), f.at("to")), (None, Some(1)));
                    assert_eq!(f.at("aside"), None);
                    assert!(f.calls().contains(&"plain"));
                }
                let found = known.get(Some(7)).same_number;
                assert_eq!(found, (!no_scratch).then_some(false));
            }
        }
        // A staging file needs no number: never replaces, also here.
        let staged = || Fake {
            own_numbers: true,
            staged: true,
            ..Fake::new()
        };
        let known = Known::new();
        known.learn(Some(7), |links| links.same_number = Some(false));
        let f = staged();
        run(&f, &known).unwrap();
        assert_eq!(f.calls(), ["flagged", "source", "link", "source", "unlink"]);
        assert_eq!((f.at("from"), f.at("to")), (None, Some(1001)));
        // And if that cannot be removed, its link is not denied.
        let f = Fake {
            unlink: Err(Errno::PERM),
            ..staged()
        };
        assert_eq!(run(&f, &known), Err(Failed::BothNames(Errno::PERM)));
    }

    /// The same, and the old name is saved over or goes in that moment.
    #[test]
    fn with_numbers_of_their_own_no_save_is_lost_either() {
        let fake = || Fake {
            own_numbers: true,
            ..Fake::new()
        };
        for after in ["flagged", "source", "link", "scratch", "unlink_new"] {
            let f = fake();
            f.meddle.set(Some((after, "from", 50)));
            run(&f, &Known::new()).unwrap();
            assert!(f.meddle.get().is_none(), "{after}");
            assert_eq!((f.at("from"), f.at("to")), (None, Some(50)), "{after}");
        }
        // Another program's file at the new name is not taken for the link.
        let f = fake();
        f.meddle.set(Some(("scratch", "to", 60)));
        let r = run(&f, &Known::new());
        assert_eq!(r, Err(Failed::Errno(Errno::EXIST)));
        assert_eq!((f.at("from"), f.at("to")), (Some(1), Some(60)));
        // The old name went for good: the link is the file's only name.
        let f = fake();
        f.gone_after.set(Some("link"));
        run(&f, &Known::new()).unwrap();
        assert_eq!((f.at("from"), f.at("to")), (None, Some(1001)));
    }

    /// A save during the rename says nothing about the mount's numbers.
    #[test]
    fn a_save_does_not_condemn_the_mount() {
        let known = Known::new();
        for after in ["source", "link"] {
            let f = Fake::new();
            f.meddle.set(Some((after, "from", 50)));
            run(&f, &known).unwrap();
            assert_ne!(known.get(Some(7)).same_number, Some(false), "{after}");
        }
        // Without one, nothing needs finding out.
        let f = Fake::new();
        run(&f, &Known::new()).unwrap();
        let calls = ["flagged", "source", "link", "set_aside", "unlink_aside"];
        assert_eq!(f.calls(), calls);
    }

    /// What was saved over the old name cannot be linked back: a folder, or
    /// another user's file.
    #[test]
    fn what_cannot_be_linked_back_is_renamed_back() {
        for taken_again in [false, true] {
            let f = Fake {
                link_back: Err(Errno::PERM),
                ..Fake::new()
            };
            f.meddle.set(Some(("link", "from", 50)));
            if taken_again {
                f.then.set(Some(("link_back", "from", 51)));
            }
            let r = run(&f, &Known::new());
            assert_eq!(f.at("to"), Some(1));
            if taken_again {
                // Nothing is replaced, and it is said where the other one is.
                assert_eq!(r, Err(Failed::Aside(Errno::EXIST)));
                assert_eq!((f.at("from"), f.at("aside")), (Some(51), Some(50)));
            } else {
                r.unwrap();
                assert_eq!((f.at("from"), f.at("aside")), (Some(50), None));
            }
        }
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
                            // Of a staging file's link that is not certain.
                            let staged = f.staged;
                            let said = if staged {
                                Failed::BothNames
                            } else {
                                Failed::Errno
                            };
                            (said(e), Some(60))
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
        let f = Fake::new();
        f.meddle.set(Some(("link", "from", 50)));
        f.then.set(Some(("set_aside", "from", 51)));
        let r = run(&f, &Known::new());
        assert_eq!(r, Err(Failed::Aside(Errno::EXIST)));
        assert_eq!(
            (f.at("from"), f.at("to"), f.at("aside")),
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
