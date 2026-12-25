// SPDX-License-Identifier: MIT
//! The rename against a filesystem of two names that answers as told.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::os::fd::AsFd as _;

use super::*;

type Answer = std::result::Result<(), Errno>;

/// A filesystem of two names, that says to each call what it is told
/// to and otherwise does it. An entry is its inode number; where each
/// name has its own, a link's is 1000 more than its file's.
struct Fake {
    entries: RefCell<BTreeMap<&'static str, u64>>,
    mount: Option<u64>,
    is_dir: bool,
    flag: Answer,
    link: Answer,
    plain: Answer,
    unlink: Answer,
    unlink_new: Answer,
    set_aside: Answer,
    link_back: Answer,
    staged: bool,
    own_numbers: bool,
    /// Every file has the same.
    one_number: bool,
    /// These have none.
    without_number: &'static [u64],
    /// The scratch files cannot be made.
    no_scratch: bool,
    /// The call of that name fails once, without effect.
    stale: Cell<Option<(&'static str, Errno)>>,
    /// So many looks at the old name find nothing there.
    hidden: Cell<usize>,
    /// And so many after the old name was set aside.
    hidden_then: Cell<usize>,
    /// The call of that name does its work and answers this.
    done_and: Cell<Option<(&'static str, Errno)>>,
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
            flag: Err(Errno::INVAL),
            link: Ok(()),
            plain: Ok(()),
            unlink: Ok(()),
            unlink_new: Ok(()),
            set_aside: Ok(()),
            link_back: Ok(()),
            staged: false,
            own_numbers: false,
            one_number: false,
            without_number: &[],
            no_scratch: false,
            stale: Cell::new(None),
            hidden: Cell::new(0),
            hidden_then: Cell::new(0),
            done_and: Cell::new(None),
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

    /// The answer of `call`, whose work is `done`.
    fn answer(&self, call: &str, done: Answer) -> Answer {
        match self.done_and.get() {
            Some((c, e)) if c == call && done.is_ok() => {
                self.done_and.set(None);
                Err(e)
            }
            _ => done,
        }
    }

    fn at(&self, name: &str) -> Option<u64> {
        self.entries.borrow().get(name).copied()
    }

    fn number(&self, name: &str) -> std::result::Result<Option<u64>, Errno> {
        let ino = self.at(name).ok_or(Errno::NOENT)?;
        if self.without_number.contains(&ino) {
            return Ok(None);
        }
        Ok(Some(if self.one_number { 1 } else { ino }))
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
        self.once_stale("source")?;
        if self.hidden.get() > 0 {
            self.hidden.set(self.hidden.get() - 1);
            return Err(Errno::NOENT);
        }
        Ok(Source {
            mount: self.mount,
            dev: 1,
            ino: self.number("from")?,
            is_dir: self.is_dir,
        })
    }

    fn flagged(&self) -> Answer {
        self.once_stale("flagged")?;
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
        self.answer("flagged", r)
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
        self.answer("plain", Ok(()))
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
        self.answer("link", r)
    }

    fn unlink(&self) -> Answer {
        self.did("unlink");
        self.unlink?;
        self.entries.borrow_mut().remove("from");
        self.answer("unlink", Ok(()))
    }

    fn at_new(&self) -> std::result::Result<Id, Errno> {
        Ok((1, self.number("to")?))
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
        self.hidden.set(self.hidden_then.take());
        self.answer("set_aside", r)
    }

    fn at_aside(&self) -> std::result::Result<Id, Errno> {
        Ok((1, self.number("aside")?))
    }

    fn unlink_aside(&self) -> Answer {
        self.did("unlink_aside");
        self.entries.borrow_mut().remove("aside");
        self.answer("unlink_aside", Ok(()))
    }

    fn link_back(&self) -> Answer {
        let r = if self.at("from").is_some() && self.hidden.get() == 0 {
            Err(Errno::EXIST)
        } else {
            self.link_back.map(|()| {
                let ino = self.at("aside").unwrap();
                self.entries.borrow_mut().insert("from", ino);
            })
        };
        self.did("link_back");
        self.answer("link_back", r)
    }

    fn rename_back(&self) -> Answer {
        self.did("rename_back");
        let ino = self.entries.borrow_mut().remove("aside").unwrap();
        self.entries.borrow_mut().insert("from", ino);
        self.answer("rename_back", Ok(()))
    }

    fn numbers_tell_files(&self) -> std::result::Result<bool, Errno> {
        self.did("scratch");
        if self.no_scratch {
            return Err(Errno::NOSPC);
        }
        Ok(!self.own_numbers && !self.one_number)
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
                        let what = format!("{flag} {link:?} {known_before:?} {after} {calls:?}");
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
        assert!(!known.get(Some(7)).none);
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
        let asked = |mount| {
            let f = Fake { mount, ..fake() };
            run(&f, &known).unwrap();
            f.calls()
        };
        let tried = |mount| {
            let calls = asked(mount);
            calls.contains(&"link") || calls.contains(&"scratch")
        };
        assert!(tried(Some(7)));
        assert!(!tried(Some(7)));
        // Another mount, and one the kernel gives no lasting id.
        assert!(tried(Some(9)));
        assert!(tried(None));
        assert!(tried(None));
    }
    // And the answer that numbers are good.
    let known = Known::new();
    for scratch in [true, false] {
        let f = Fake::new();
        run(&f, &known).unwrap();
        assert_eq!(f.calls().contains(&"scratch"), scratch);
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

/// Where numbers do not tell files (one for each name as on sshfs, one
/// for all, or nobody knows), a file is not linked at all but renamed,
/// with one name at the end, however long the name.
#[test]
fn where_numbers_tell_nothing_a_file_is_renamed_plainly() {
    for kind in ["own", "one", "unknown"] {
        for set_aside in [Ok(()), Err(Errno::NAMETOOLONG)] {
            let known = Known::new();
            for _ in 0..2 {
                let f = Fake {
                    own_numbers: kind == "own",
                    one_number: kind == "one",
                    no_scratch: kind == "unknown",
                    set_aside,
                    ..Fake::new()
                };
                run(&f, &known).unwrap();
                assert_eq!((f.at("from"), f.at("to")), (None, Some(1)));
                let calls = f.calls();
                assert!(calls.contains(&"plain") && !calls.contains(&"link"));
            }
            let found = known.get(Some(7)).numbers;
            assert_eq!(found, (kind != "unknown").then_some(false));
        }
    }
}

/// A staging file needs no number: never replaces, and the staging name
/// goes whatever the numbers look like.
#[test]
fn a_staging_name_goes_without_a_look() {
    for (own_numbers, one_number) in [(false, false), (true, false), (false, true)] {
        let staged = || Fake {
            own_numbers,
            one_number,
            staged: true,
            ..Fake::new()
        };
        let f = staged();
        run(&f, &Known::new()).unwrap();
        assert_eq!(f.calls(), ["flagged", "source", "link", "unlink"]);
        assert_eq!(f.at("from"), None);
        // And if that cannot be removed, its link is not denied.
        let f = Fake {
            unlink: Err(Errno::PERM),
            ..staged()
        };
        let r = run(&f, &Known::new());
        assert_eq!(r, Err(Failed::BothNames(Errno::PERM)));
    }
}

/// Where numbers tell nothing, and the old name is saved over meanwhile.
#[test]
fn where_numbers_tell_nothing_no_save_is_lost_either() {
    for after in ["flagged", "source", "scratch", "taken"] {
        let f = Fake {
            one_number: true,
            ..Fake::new()
        };
        f.meddle.set(Some((after, "from", 50)));
        run(&f, &Known::new()).unwrap();
        assert!(f.meddle.get().is_none(), "{after}");
        assert_eq!((f.at("from"), f.at("to")), (None, Some(50)), "{after}");
    }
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
                    // Which file is at the new name is not looked at.
                    _ if f.staged && case != "replaced" => (Failed::BothNames(e), Some(1)),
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

/// While ntfs-3g replaces a file, there is none of that name for a moment.
#[test]
fn a_name_that_is_missing_for_a_moment_is_looked_for_again() {
    for call in ["flagged", "source"] {
        let f = Fake::new();
        f.stale.set(Some((call, Errno::NOENT)));
        assert_eq!(run(&f, &Known::new()), Ok(()), "{call}");
        assert_eq!((f.at("from"), f.at("to")), (None, Some(1)), "{call}");
    }
    for staged in [false, true] {
        let f = Fake {
            staged,
            ..Fake::new()
        };
        f.hidden.set(3);
        assert_eq!(run(&f, &Known::new()), Ok(()));
        assert_eq!((f.at("from"), f.at("to")), (None, Some(1)));
    }
    let f = Fake::new();
    f.gone_after.set(Some("flagged"));
    assert_eq!(run(&f, &Known::new()), Err(Failed::Errno(Errno::NOENT)));
    assert_eq!(f.at("to"), None);
}

/// What was set aside is not renamed back over a file saved since, although
/// there is none of that name for a moment.
#[test]
fn what_is_put_back_replaces_no_file_that_is_missing_for_a_moment() {
    let f = Fake {
        link_back: Err(Errno::PERM),
        ..Fake::new()
    };
    f.meddle.set(Some(("link", "from", 50)));
    f.then.set(Some(("set_aside", "from", 51)));
    f.hidden_then.set(3);
    let r = run(&f, &Known::new());
    assert_eq!(r, Err(Failed::Aside(Errno::EXIST)));
    assert_eq!(
        (f.at("from"), f.at("to"), f.at("aside")),
        (Some(51), Some(1), Some(50))
    );
}

/// A server can do what it was asked and answer the repeated request with "no
/// such file", or the answer is lost. Nothing is lost with it, whoever saves
/// in between; and nothing is left under the private name without a word.
#[test]
fn a_call_that_did_its_work_and_says_otherwise_loses_nothing() {
    let calls = [
        "flagged",
        "link",
        "unlink",
        "set_aside",
        "unlink_aside",
        "link_back",
        "plain",
        "rename_back",
    ];
    for e in [Errno::NOENT, Errno::STALE, Errno::IO] {
        for call in calls {
            for saved_after in ["", "flagged", "link", "set_aside"] {
                for mut f in ways().into_iter().chain(ways()) {
                    f.link_back = f.link_back.and(match call {
                        "rename_back" => Err(Errno::PERM),
                        _ => Ok(()),
                    });
                    if call == "plain" {
                        f.link = Err(Errno::PERM);
                    }
                    if call == "flagged" {
                        f.flag = Ok(());
                    }
                    f.done_and.set(Some((call, e)));
                    // (Nobody else writes to a staging name.)
                    if !saved_after.is_empty() && !f.staged {
                        f.meddle.set(Some((saved_after, "from", 50)));
                    }
                    let r = run(&f, &Known::new());
                    let case = format!("{call} {e:?} {saved_after:?} {r:?}");
                    let has = |ino| ["from", "to", "aside"].iter().any(|n| f.at(n) == Some(ino));
                    let saved = !saved_after.is_empty() && !f.staged && f.meddle.get().is_none();
                    // (What is saved before the link replaces the file.)
                    assert!(has(1) || saved, "{case}");
                    assert!(!saved || has(50), "{case}");
                    if !matches!(r, Err(Failed::Aside(_))) {
                        assert_eq!(f.at("aside"), None, "{case}");
                    }
                }
            }
        }
    }
    // The save of another program, moved to the private name by the very
    // call that says there was nothing to move.
    for e in [Errno::NOENT, Errno::STALE] {
        let f = Fake::new();
        f.meddle.set(Some(("link", "from", 50)));
        f.done_and.set(Some(("set_aside", e)));
        run(&f, &Known::new()).unwrap();
        let names = (f.at("from"), f.at("to"), f.at("aside"));
        assert_eq!(names, (Some(50), Some(1), None));
    }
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

/// A driver whose numbers stop telling files apart once Duet has relied on
/// them: the file ends up with both names, and that is an error, not "the
/// new name is taken" and not a success.
#[test]
fn numbers_that_stop_telling_are_noticed_and_said() {
    for set_aside in [Ok(()), Err(Errno::NAMETOOLONG)] {
        let f = Fake {
            own_numbers: true,
            set_aside,
            ..Fake::new()
        };
        let known = Known::new();
        known.learn(Some(7), |links| links.numbers = Some(true));
        let r = run(&f, &known);
        assert_eq!(r, Err(Failed::BothNames(Errno::EXIST)), "{set_aside:?}");
        assert!(f.at("from").is_some() && f.at("to").is_some());
        assert_eq!(f.at("aside"), None);
        // The next file there is renamed without a link.
        assert_eq!(known.get(Some(7)).numbers, Some(false));
    }
}

/// The scratch files have numbers, the file has none, from the start or once
/// it was saved over: it is not linked.
#[test]
fn a_file_without_a_number_is_renamed_plainly() {
    for replaced in [false, true] {
        let f = Fake {
            without_number: if replaced { &[50] } else { &[1] },
            ..Fake::new()
        };
        if replaced {
            f.meddle.set(Some(("scratch", "from", 50)));
            f.stale.set(Some(("link", Errno::NOENT)));
        }
        run(&f, &Known::new()).unwrap();
        let to = if replaced { 50 } else { 1 };
        assert_eq!((f.at("from"), f.at("to")), (None, Some(to)));
        let calls = f.calls();
        assert!(calls.contains(&"plain") && !calls.contains(&"link"));
    }
}

/// Saved over just before the link and again after it, both times by a file
/// without a number: the two are not taken for one, whichever way the old name
/// was to go.
#[test]
fn two_files_without_a_number_are_not_one() {
    for way in ["set aside", "set aside at the second try", "too long"] {
        let f = Fake {
            without_number: &[50, 51],
            set_aside: match way {
                "too long" => Err(Errno::NAMETOOLONG),
                _ => Ok(()),
            },
            ..Fake::new()
        };
        if way == "set aside at the second try" {
            f.stale.set(Some(("set_aside", Errno::NOENT)));
        }
        f.meddle.set(Some(("scratch", "from", 50)));
        f.then.set(Some(("link", "from", 51)));
        let known = Known::new();
        let r = run(&f, &known);
        assert_eq!(r, Err(Failed::BothNames(Errno::EXIST)), "{way}");
        let names = (f.at("from"), f.at("to"), f.at("aside"));
        assert_eq!(names, (Some(51), Some(50), None), "{way}");
        assert_eq!(known.get(Some(7)).numbers, Some(false), "{way}");
    }
}

/// The same where the link cannot be used: it stays, and is not kept quiet.
#[test]
fn a_link_that_changed_numbers_is_not_kept_quiet() {
    let f = Fake {
        own_numbers: true,
        set_aside: Err(Errno::PERM),
        ..Fake::new()
    };
    // At its first look the link has the file's number, then one of its own.
    f.meddle.set(Some(("link", "to", 1)));
    f.then.set(Some(("set_aside", "to", 1001)));
    let known = Known::new();
    known.learn(Some(7), |links| links.numbers = Some(true));
    let r = run(&f, &known);
    assert_eq!(r, Err(Failed::BothNames(Errno::PERM)));
    assert_eq!((f.at("from"), f.at("to")), (Some(1), Some(1001)));
}

/// The link is taken back only if it is known to be the one that was made.
#[test]
fn a_file_without_a_number_at_the_new_name_is_not_removed() {
    for way in [Errno::PERM, Errno::NAMETOOLONG] {
        for after in [None, Some("set_aside"), Some("unlink")] {
            let f = Fake {
                without_number: &[60],
                set_aside: Err(way),
                unlink: Err(Errno::PERM),
                ..Fake::new()
            };
            let long = way == Errno::NAMETOOLONG;
            if after == Some("unlink") && !long {
                continue;
            }
            if let Some(after) = after {
                f.meddle.set(Some((after, "to", 60)));
            }
            let r = run(&f, &Known::new());
            let (want, to) = match after {
                None => (Failed::Errno(Errno::PERM), None),
                Some(_) => (Failed::BothNames(Errno::PERM), Some(60)),
            };
            assert_eq!(r, Err(want), "{way} {after:?}");
            assert_eq!((f.at("from"), f.at("to")), (Some(1), to), "{way} {after:?}");
        }
    }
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

/// The scratch files themselves, on this machine's filesystem with each kind
/// of number.
#[test]
fn the_scratch_files_show_whether_numbers_tell_files_apart() {
    use crate::failpoint::{NO_FLAGS_CHANGING_NUMBERS, NO_FLAGS_ONE_NUMBER, NO_FLAGS_OWN_NUMBERS};
    for (kind, tell) in [
        ("plain", true),
        (NO_FLAGS_OWN_NUMBERS, false),
        (NO_FLAGS_ONE_NUMBER, false),
        (NO_FLAGS_CHANGING_NUMBERS, false),
    ] {
        let temp = tempfile::TempDir::new().unwrap();
        let folder = temp.path().join(kind);
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("a");
        std::fs::write(&file, b"a").unwrap();
        let dir = std::fs::File::open(&folder).unwrap();
        let shown = duet_types::UnixPathBuf::new(file.to_str().unwrap()).unwrap();
        let names = Names {
            from_dir: dir.as_fd(),
            from: Path::new("a"),
            to_dir: dir.as_fd(),
            to: Path::new("b"),
        };
        let real = Kernel {
            names: &names,
            aside: OnceCell::new(),
            refuse: crate::failpoint::refused_calls(&VPath::local(shown)),
        };
        assert_eq!(real.numbers_tell_files().unwrap(), tell, "{kind}");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1, "{kind}");
    }
}

/// Another program removes the old name after the link: the file is under
/// its new name only, which is what was asked for.
#[test]
fn an_old_name_that_goes_after_the_link_is_no_failure() {
    let f = Fake::new();
    f.gone_after.set(Some("link"));
    assert_eq!(run(&f, &Known::new()), Ok(()));
    assert_eq!((f.at("from"), f.at("to")), (None, Some(1)));
    let tried = f.calls().iter().filter(|c| **c == "set_aside").count();
    assert_eq!(tried, 1);
}
