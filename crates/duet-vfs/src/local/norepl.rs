// SPDX-License-Identifier: MIT
//! Renaming without replacing, also where the filesystem does not know
//! `RENAME_NOREPLACE`.
//!
//! The kernel hands `renameat2`'s flags to the filesystem, and several
//! refuse any flag with `EINVAL`: ntfs-3g, sshfs and other FUSE drivers
//! without the call (the kernel turns a driver's `ENOSYS` into `EINVAL`),
//! NFS, 9p. For those, in this order:
//!
//! 1. **A second link, then the first name removed** (`linkat`,
//!    `unlinkat`), for anything but a folder. `linkat` never replaces, so
//!    this is as safe against overwriting as the flag. It is two steps: a
//!    crash in between leaves the entry under both names, whole under
//!    each. The old name is looked at once more before it is removed, so a
//!    file another program has put there meanwhile stays; one put there
//!    between that look and the removal goes (the same gap as below).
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
//! the flag works.

use std::collections::BTreeMap;
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use duet_types::{ErrorKind, Result, VPath, VfsError};
use rustix::fs::{self, Access, AtFlags, RenameFlags};
use rustix::io::Errno;

use super::pathutil::rustix_err;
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

/// Renames without ever replacing what is at the new name, as far as the
/// filesystem allows (module docs). `shown` is the path errors name, `op`
/// the call they name.
///
/// # Errors
/// As for `renameat2(RENAME_NOREPLACE)`: `Conflict` if the new name is
/// taken. `Fatal` if the entry ended up under both names because the old one
/// could not be removed.
pub fn rename_no_replace(names: &Names<'_>, op: &str, shown: &VPath) -> Result<()> {
    guard::assert_not_ui_thread();
    let real = Kernel {
        names,
        #[cfg(any(test, feature = "failpoints"))]
        refuse: crate::failpoint::refused_calls(shown),
    };
    match run(&real, &KNOWN) {
        Ok(()) => Ok(()),
        Err(Failed::Errno(e)) => Err(rustix_err(op, shown, e)),
        Err(Failed::BothNames(e)) => Err(Box::new(
            VfsError::new(
                // Whatever the errno: something did change.
                ErrorKind::Fatal,
                format!(
                    "{op}: this filesystem renames in two steps, and the second failed: the \
                     entry is now under its new name and still under the old one ({e})"
                ),
            )
            .with_path(shown.clone())
            .with_source(std::io::Error::from(e)),
        )),
    }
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
    /// Linked to the new name; removing the old one failed.
    BothNames(Errno),
}

impl From<Errno> for Failed {
    fn from(e: Errno) -> Self {
        Failed::Errno(e)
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
}

/// Whether the error may mean that the filesystem (or the kernel, or a
/// sandbox) does not take the flag.
fn flag_refused(e: Errno) -> bool {
    matches!(e, Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP)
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
    let source = match source {
        Some(s) => s,
        None => fs.source()?,
    };

    let mut learned_no_links = false;
    if !source.is_dir && no_links != Some(true) && fs.may_unlink() {
        match fs.link() {
            Ok(()) => {
                known.learn(source.mount, false);
                // T-10.2.1 crash point: the entry has both names.
                crate::failpoint::hit("vfs.rename.linked", 0);
                // Another program may have put something else at the old
                // name since; a rename would have left that alone as well.
                match fs.source() {
                    Ok(now) if (now.dev, now.ino) == (source.dev, source.ino) => {}
                    Ok(_) | Err(Errno::NOENT) => return Ok(()),
                    Err(e) => return Err(Failed::BothNames(e)),
                }
                return match fs.unlink() {
                    Ok(()) | Err(Errno::NOENT) => Ok(()),
                    Err(e) => Err(Failed::BothNames(e)),
                };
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

struct Kernel<'a> {
    names: &'a Names<'a>,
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
        assert_eq!(f.calls(), ["source", "link", "source", "unlink"]);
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

    #[test]
    fn an_old_name_that_cannot_be_removed_is_reported_as_both_names() {
        let f = Fake {
            unlink: Err(Errno::IO),
            ..Fake::new()
        };
        let known = Known::new();
        assert_eq!(run(&f, &known), Err(Failed::BothNames(Errno::IO)));
        assert_eq!((f.at("from"), f.at("to")), (Some(1), Some(1)));
        // One known beforehand to be so is not linked at all.
        let f = Fake {
            may_unlink: false,
            plain: Err(Errno::ACCESS),
            ..Fake::new()
        };
        assert_eq!(run(&f, &known), Err(Failed::Errno(Errno::ACCESS)));
        assert_eq!((f.at("from"), f.at("to")), (Some(1), None));
    }

    /// A file saved over the old name between the two steps is not the one
    /// that was renamed.
    #[test]
    fn what_another_program_put_at_the_old_name_is_not_removed() {
        let f = Fake::new();
        f.meddle.set(Some(("link", "from", 50)));
        run(&f, &Known::new()).unwrap();
        assert_eq!((f.at("from"), f.at("to")), (Some(50), Some(1)));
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
