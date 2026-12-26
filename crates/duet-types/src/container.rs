// SPDX-License-Identifier: MIT
//! Which archive file a job reads from, to be recognised later.

use serde::{Deserialize, Serialize};

use crate::{Timestamp, VPath};

/// The file on disk that an archive is, or, for an archive inside others,
/// the outermost of them: it decides everything nested in it. As it was
/// opened, for a job's plan, and to be compared with
/// ([`Self::compare`]) when the job goes on later.
///
/// What the backend could not say is `None`; so is what a journal written
/// by another version leaves out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerStamp {
    pub path: VPath,
    pub size: u64,
    #[serde(default)]
    pub dev: Option<u64>,
    #[serde(default)]
    pub ino: Option<u64>,
    /// When it was made.
    #[serde(default)]
    pub created: Option<Timestamp>,
    #[serde(default)]
    pub modified: Option<Timestamp>,
    /// Its ctime ([`crate::Metadata::changed`]); `None` too where that
    /// moves without a change. Equal to `modified` it says less
    /// ([`Self::compare`]).
    #[serde(default)]
    pub changed: Option<Timestamp>,
}

/// What [`ContainerStamp::compare`] finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerMatch {
    /// The same file, unchanged: what was planned holds.
    Same,
    /// Probably, but it may have been rewritten under its old modification
    /// time, or only renamed or `chmod`ed: compare each member's size and
    /// modification time with what was planned.
    Perhaps,
    /// Another file, or another version of it.
    Different,
}

impl ContainerStamp {
    /// Whether the archive is still the one it was, `now` being the file
    /// at its path now.
    ///
    /// Only the ctime tells a rewrite that put the modification time back,
    /// so a different one, or none, is [`ContainerMatch::Perhaps`]. One that
    /// is equal to the modification time is too: that may be a file just
    /// written, but FAT has no other (nor has exFAT after a remount, nor
    /// sshfs), and there it follows a time that is put back.
    ///
    /// Another device number is `Perhaps` as well if all else is the same,
    /// and that includes a ctime, whatever it is equal to, and a time of
    /// birth: btrfs and LVM number their devices anew at every start of the
    /// system.
    pub fn compare(&self, now: &Self) -> ContainerMatch {
        let what = |s: &Self| (s.size, s.modified, s.ino, s.created);
        if self.path != now.path || what(self) != what(now) {
            return ContainerMatch::Different;
        }
        let unchanged = self.changed.is_some() && self.changed == now.changed;
        let tells_a_rewrite = self.changed != self.modified;
        match (self.dev == now.dev, unchanged) {
            (true, true) if tells_a_rewrite => ContainerMatch::Same,
            (true, _) => ContainerMatch::Perhaps,
            (false, true) if self.ino.is_some() && self.created.is_some() => {
                ContainerMatch::Perhaps
            }
            (false, _) => ContainerMatch::Different,
        }
    }

    /// [`Self::compare`] where a file's number is only lent (FAT, exFAT: it gets
    /// another one after each mount): never [`ContainerMatch::Same`].
    pub fn compare_unnumbered(&self, now: &Self) -> ContainerMatch {
        let what = |s: &Self| (s.size, s.modified, s.created);
        match self.path == now.path && what(self) == what(now) {
            true => ContainerMatch::Perhaps,
            false => ContainerMatch::Different,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp() -> ContainerStamp {
        ContainerStamp {
            path: "file:///a.zip".parse().unwrap(),
            size: 10,
            dev: Some(1),
            ino: Some(2),
            created: Some(Timestamp::new(3, 0)),
            modified: Some(Timestamp::new(4, 5)),
            changed: Some(Timestamp::new(6, 7)),
        }
    }

    #[test]
    fn each_field_counts() {
        use ContainerMatch::*;
        let was = stamp();
        assert_eq!(was.compare(&was), Same);
        let later = Some(Timestamp::new(9, 0));
        let with = |change: fn(&mut ContainerStamp)| {
            let mut now = stamp();
            change(&mut now);
            (was.compare(&now), now.compare(&was))
        };
        let both = |m| (m, m);
        assert_eq!(
            with(|s| s.path = "file:///b.zip".parse().unwrap()),
            both(Different)
        );
        assert_eq!(with(|s| s.size = 11), both(Different));
        assert_eq!(with(|s| s.ino = Some(3)), both(Different));
        assert_eq!(with(|s| s.created = None), both(Different));
        assert_eq!(with(|s| s.modified = None), both(Different));
        assert_eq!(with(|s| s.changed = None), both(Perhaps));
        assert_eq!(
            with(|s| s.changed = Some(Timestamp::new(9, 0))),
            both(Perhaps)
        );
        assert_eq!(with(|s| s.dev = Some(9)), both(Perhaps));
        let moved = ContainerStamp {
            dev: Some(9),
            changed: later,
            ..stamp()
        };
        assert_eq!(was.compare(&moved), Different);
        // Just written, or on FAT.
        let fresh = ContainerStamp {
            changed: stamp().modified,
            ..stamp()
        };
        assert_eq!(fresh.compare(&fresh), Perhaps);
        let restarted = ContainerStamp {
            dev: Some(9),
            ..fresh.clone()
        };
        assert_eq!(fresh.compare(&restarted), Perhaps);
        assert_eq!(restarted.compare(&fresh), Perhaps);
        // Without a ctime nothing vouches for it, and without a time of
        // birth a number on another device says nothing.
        let mute = ContainerStamp {
            changed: None,
            ..stamp()
        };
        assert_eq!(mute.compare(&mute), Perhaps);
        let unborn = ContainerStamp {
            created: None,
            ..stamp()
        };
        let elsewhere = ContainerStamp {
            dev: Some(9),
            ..unborn.clone()
        };
        assert_eq!(unborn.compare(&unborn), Same);
        assert_eq!(unborn.compare(&elsewhere), Different);
    }

    #[test]
    fn without_numbers_it_is_never_certain() {
        use ContainerMatch::*;
        let was = stamp();
        let now = ContainerStamp {
            dev: Some(9),
            ino: Some(9),
            changed: None,
            ..stamp()
        };
        assert_eq!(was.compare_unnumbered(&now), Perhaps);
        assert_eq!(was.compare_unnumbered(&was), Perhaps);
        for other in [
            ContainerStamp {
                size: 11,
                ..stamp()
            },
            ContainerStamp {
                modified: None,
                ..stamp()
            },
            ContainerStamp {
                created: None,
                ..stamp()
            },
            ContainerStamp {
                path: "file:///b.zip".parse().unwrap(),
                ..stamp()
            },
        ] {
            assert_eq!(was.compare_unnumbered(&other), Different);
        }
    }

    #[test]
    fn it_survives_a_journal_and_an_older_one() {
        let was = stamp();
        let text = serde_json::to_string(&was).unwrap();
        assert_eq!(serde_json::from_str::<ContainerStamp>(&text).unwrap(), was);
        let path = serde_json::to_string(&was.path).unwrap();
        let old: ContainerStamp =
            serde_json::from_str(&format!(r#"{{"path":{path},"size":10}}"#)).unwrap();
        assert_eq!((old.dev, old.changed), (None, None));
        assert_eq!(old.compare(&was), ContainerMatch::Different);
    }
}
