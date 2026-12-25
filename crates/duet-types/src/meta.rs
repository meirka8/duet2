//! `Metadata`, `EntryKind`, `Timestamp`, and `MetaPatch`.
//!
//! `Metadata` is what `FileSystem::stat` (T-2.2.2) returns. Not every field
//! is populated on every call — `ListOpts` (T-2.2.2) controls which fields a
//! caller actually needs (a brief-mode panel asks for names only; SFTP/S3
//! backends make richer fields expensive), so anything beyond the cheap
//! core is `Option`.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher as _};
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

/// A POSIX-style file type classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
    Fifo,
    Socket,
    BlockDevice,
    CharDevice,
    /// Backend reported a type this enum doesn't model (or none at all,
    /// e.g. some remote backends only distinguish file/dir).
    Unknown,
}

impl EntryKind {
    pub fn is_dir(self) -> bool {
        matches!(self, EntryKind::Directory)
    }

    pub fn is_file(self) -> bool {
        matches!(self, EntryKind::File)
    }

    pub fn is_symlink(self) -> bool {
        matches!(self, EntryKind::Symlink)
    }
}

/// A timestamp as seconds + nanoseconds since the Unix epoch.
///
/// Deliberately not `std::time::SystemTime`: `SystemTime` has no portable
/// serde support in std, and its internal representation isn't guaranteed
/// stable across platforms. `secs` is signed to allow (rare but real)
/// pre-1970 timestamps some filesystems and archive formats can produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Timestamp {
    pub secs: i64,
    /// Always in `0..1_000_000_000`.
    pub nanos: u32,
}

impl Timestamp {
    pub const EPOCH: Timestamp = Timestamp { secs: 0, nanos: 0 };

    pub fn new(secs: i64, nanos: u32) -> Self {
        debug_assert!(nanos < 1_000_000_000, "nanos out of range: {nanos}");
        Timestamp {
            secs,
            nanos: nanos % 1_000_000_000,
        }
    }
}

impl From<std::time::SystemTime> for Timestamp {
    fn from(t: std::time::SystemTime) -> Self {
        match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => Timestamp {
                secs: d.as_secs() as i64,
                nanos: d.subsec_nanos(),
            },
            Err(e) => {
                // Before the epoch: negate the "distance" duration.
                let d = e.duration();
                let secs = -(d.as_secs() as i64) - i64::from(d.subsec_nanos() > 0);
                let nanos = if d.subsec_nanos() > 0 {
                    1_000_000_000 - d.subsec_nanos()
                } else {
                    0
                };
                Timestamp { secs, nanos }
            }
        }
    }
}

/// Metadata for a single `VPath` entry, as returned by `FileSystem::stat`.
///
/// `size`/`kind` are considered "always cheap enough to populate"; every
/// other field is optional both because backends vary in what they can
/// report and because `ListOpts` may not have asked for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    pub kind: EntryKind,
    /// Logical size in bytes. `0` for directories on backends that don't
    /// report a meaningful directory size.
    pub size: u64,
    pub modified: Option<Timestamp>,
    pub accessed: Option<Timestamp>,
    /// Creation/birth time, when the backend can report one (`statx`
    /// `STATX_BTIME` on Linux; not always available).
    pub created: Option<Timestamp>,
    /// Status change time (`st_ctime`), when the backend has one: moved by
    /// the kernel on every write, rename, link, `chmod` and time change,
    /// and not settable, so it tells a file rewritten under a restored
    /// `modified`. Only for comparing with an earlier value of the same
    /// file; never copied.
    #[serde(default)]
    pub changed: Option<Timestamp>,
    /// POSIX mode bits (permissions + file-type bits), when meaningful.
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub nlink: Option<u64>,
    /// Device id, for hardlink-graph detection (`(dev, ino)` pairs) during
    /// operations (design.md §9.3).
    pub dev: Option<u64>,
    pub ino: Option<u64>,
    /// The text stored in the link, when `kind == Symlink` and the caller
    /// asked for it: exactly what `readlink` returns, never resolved,
    /// normalised or made absolute. `../sibling`, a dangling name and
    /// `/a//b/../c` are all reported as written, because recreating a link
    /// (a copy) or recognising one (crash recovery) needs the text itself
    /// and not a path it may or may not resolve to. `None` when the target
    /// was not asked for, could not be read, or is not valid UTF-8.
    pub symlink_target: Option<String>,
    /// Extended attributes, lazily populated per `ListOpts`/FR-OPS-05.
    pub xattrs: Option<BTreeMap<String, Vec<u8>>>,
    /// Raw POSIX ACL text, when requested and available. Structured ACL
    /// modelling is deferred to whichever later task actually consumes it;
    /// this crate just carries the bytes.
    pub acl: Option<Vec<u8>>,
    pub selinux_label: Option<String>,
    /// The entry's name is not valid UTF-8: the one it is listed under
    /// stands for it, with replacement characters, and names nothing or
    /// another file. No operation may use it.
    #[serde(default)]
    pub name_is_lossy: bool,
    /// `ino` is not the file's for good: the drive may give it another one
    /// ([`numbers_last`]).
    #[serde(default)]
    pub number_changes: bool,
}

/// Whether a file keeps its number (inode) for as long as it exists, on a
/// filesystem with this `statfs` magic number. FAT and exFAT number a file
/// when it is loaded, so one that has left the cache comes back with another
/// number; so do some FUSE drives (sshfs).
pub fn numbers_last(f_type: i64) -> bool {
    const FAT: i64 = 0x4d44;
    const EXFAT: i64 = 0x2011_bab0;
    const FUSE: i64 = 0x6573_5546;
    !matches!(f_type, FAT | EXFAT | FUSE)
}

impl Metadata {
    /// The smallest legal `Metadata` for a given kind: everything optional
    /// is `None`, size `0`. Useful as a builder base or in tests.
    pub fn minimal(kind: EntryKind) -> Self {
        Metadata {
            kind,
            size: 0,
            modified: None,
            accessed: None,
            created: None,
            changed: None,
            mode: None,
            uid: None,
            gid: None,
            nlink: None,
            dev: None,
            ino: None,
            symlink_target: None,
            xattrs: None,
            acl: None,
            selinux_label: None,
            name_is_lossy: false,
            number_changes: false,
        }
    }

    /// Which file this is, if `dev` was asked for (and `ino` with it).
    pub fn identity(&self) -> Option<FileIdentity> {
        Some(FileIdentity {
            dev: self.dev?,
            ino: self.ino,
            number_changes: self.number_changes,
            kind: self.kind,
            created: self.created.filter(|at| self.says_when_made(*at)),
            modified: self.modified,
            size: self.size,
        })
    }

    /// Whether `created` is a time and not the lack of one. A backend that
    /// has none may say so with zero; on FAT the empty date, which cameras
    /// write, reads as 1 January 1980 in the local time.
    fn says_when_made(&self, created: Timestamp) -> bool {
        const JANUARY_2_1980: i64 = 315_619_200;
        created != Timestamp::EPOCH && !(self.number_changes && created.secs < JANUARY_2_1980)
    }

    pub fn is_dir(&self) -> bool {
        self.kind.is_dir()
    }

    pub fn is_symlink(&self) -> bool {
        self.kind.is_symlink()
    }
}

/// Which file a path led to. A name says little: a file can be deleted and
/// another made in its place, even with the number (inode) of the old one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: Option<u64>,
    /// See [`Metadata::number_changes`].
    pub number_changes: bool,
    pub kind: EntryKind,
    /// When the file was made, where the filesystem says.
    pub created: Option<Timestamp>,
    pub modified: Option<Timestamp>,
    pub size: u64,
}

impl FileIdentity {
    /// Whether it is the same file, which may have been written to since if
    /// the filesystem says when a file was made.
    pub fn is_same_file(&self, other: &Self) -> bool {
        self.key().is_same_file(other.key())
    }

    /// Whether `now` may go when the user was told that a file was replaced,
    /// and said that this one may. As [`Self::is_same_file`], or it differs in
    /// its number alone. `again`: they have said so twice, which is enough for
    /// one that is written to all the time, on a drive that does not say when
    /// a file was made or that changes its number.
    pub fn is_what_was_accepted(&self, now: &Self, again: bool) -> bool {
        let is = |file: &Self| (file.dev, file.kind, file.created);
        let content = |file: &Self| (file.modified, file.size);
        self.is_same_file(now)
            || is(self) == is(now)
                && ((self.ino.is_some()
                    && self.ino == now.ino
                    && (self.created.is_some() || again))
                    || content(self) == content(now)
                    || (again && self.number_changes))
    }

    /// What tells it from another file: device, number, kind and when it was
    /// made. Where the filesystem does not say that, a deleted file's number
    /// is no proof, and when it was last written and its size count too. Not
    /// a folder's: they change with what is in it. Only where its number may
    /// change as well, a folder with neither the number nor the time it had
    /// is another one.
    pub fn key(&self) -> FileKey {
        fn hash(of: impl Hash) -> u64 {
            let mut hash = std::hash::DefaultHasher::new();
            of.hash(&mut hash);
            hash.finish()
        }
        let unborn = self.created.is_none();
        let key = if unborn && self.kind.is_dir() && self.number_changes {
            let number = hash((self.dev, self.ino)) << FileKey::HALF;
            let written = hash((self.dev, self.modified)) >> FileKey::HALF;
            FileKey::EITHER | number | written
        } else {
            let number = self.ino.filter(|_| !self.number_changes);
            let content = (unborn && !self.kind.is_dir()).then_some((self.modified, self.size));
            hash((self.dev, number, self.kind, self.created, content)) & !FileKey::EITHER
        };
        FileKey(NonZeroU64::new(key).unwrap_or(NonZeroU64::MIN))
    }
}

/// Which file it is, in one number, for a listing of a million. Compared
/// with [`Self::is_same_file`]. Not for storing: device numbers change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileKey(NonZeroU64);

impl FileKey {
    /// Set in a key of two halves, of which one that agrees will do.
    const EITHER: u64 = 1 << 63;
    const HALF: u32 = 32;

    pub fn is_same_file(self, other: Self) -> bool {
        let (one, two) = (self.0.get(), other.0.get());
        let differ = one ^ two;
        one == two
            || (one & two & Self::EITHER != 0
                && (differ >> Self::HALF == 0 || differ << Self::HALF == 0))
    }
}

/// The write-side counterpart of `Metadata`, used by `FileSystem::set_meta`
/// (design.md §9.1). Every field is `Option`/absent-by-default: a field
/// left unset means "don't change it," not "clear it." Clearing an xattr
/// is an explicit removal via `remove_xattrs`, not `Some(None)` nesting.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetaPatch {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub modified: Option<Timestamp>,
    pub accessed: Option<Timestamp>,
    /// Extended attributes to set/overwrite, name -> value.
    pub set_xattrs: BTreeMap<String, Vec<u8>>,
    /// Extended attribute names to remove.
    pub remove_xattrs: Vec<String>,
}

impl MetaPatch {
    /// `true` if applying this patch would be a no-op.
    pub fn is_empty(&self) -> bool {
        self.mode.is_none()
            && self.uid.is_none()
            && self.gid.is_none()
            && self.modified.is_none()
            && self.accessed.is_none()
            && self.set_xattrs.is_empty()
            && self.remove_xattrs.is_empty()
    }

    pub fn with_mode(mut self, mode: u32) -> Self {
        self.mode = Some(mode);
        self
    }

    pub fn with_modified(mut self, t: Timestamp) -> Self {
        self.modified = Some(t);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_file_in_the_same_place_is_told_apart() {
        let mut meta = Metadata::minimal(EntryKind::File);
        assert_eq!(meta.identity(), None);
        (meta.dev, meta.ino) = (Some(1), Some(7));
        meta.created = Some(Timestamp::new(100, 5));
        let then = meta.identity().unwrap();
        // Written to since.
        meta.size = 9;
        meta.modified = Some(Timestamp::new(200, 0));
        let grown = meta.identity().unwrap();
        assert!(then.is_same_file(&grown));
        assert_eq!(then.key(), grown.key());
        // Made anew with the old inode.
        meta.created = Some(Timestamp::new(100, 6));
        let anew = meta.identity().unwrap();
        assert!(!grown.is_same_file(&anew));
        assert_ne!(grown.key(), anew.key());
        // No birth time: what is in it counts.
        meta.created = Some(Timestamp::EPOCH);
        let old = meta.identity().unwrap();
        assert_eq!(old.created, None);
        let same = |one: FileIdentity, other: FileIdentity| {
            let same = one.is_same_file(&other);
            assert_eq!(one.key().is_same_file(other.key()), same, "one rule");
            same
        };
        assert!(same(old, old));
        assert!(!same(old, FileIdentity { size: 1, ..old }));
        let modified = Some(Timestamp::new(300, 0));
        assert!(!same(old, FileIdentity { modified, ..old }));
        // Something was put into a folder.
        let folder = FileIdentity {
            kind: EntryKind::Directory,
            ..old
        };
        assert!(same(folder, FileIdentity { modified, ..folder }));
        assert!(!same(
            folder,
            FileIdentity {
                ino: Some(8),
                ..folder
            }
        ));
    }

    /// Said once more that it may go, a file goes: whatever the drive does
    /// with its number, and however often it is written to.
    #[test]
    fn no_file_is_asked_about_for_ever() {
        let file = |ino, size, changes| {
            let mut meta = Metadata::minimal(EntryKind::File);
            (meta.dev, meta.ino, meta.size) = (Some(1), Some(ino), size);
            meta.number_changes = changes;
            meta.modified = Some(Timestamp::new(100 + size as i64, 0));
            meta.identity().unwrap()
        };
        for changes in [false, true] {
            let then = file(7, 1, changes);
            let goes = |now, again| then.is_what_was_accepted(&now, again);
            // Or another one that was given the number of the last.
            assert!(!goes(file(7, 2, changes), false), "written to");
            assert!(goes(file(7, 2, changes), true), "written to");
            assert!(!then.is_same_file(&file(7, 2, changes)), "asked once");
            assert!(goes(file(8, 1, changes), false), "only renumbered");
            assert!(!goes(file(8, 2, changes), false), "another one");
            assert_eq!(goes(file(8, 2, changes), true), changes);
            let folder = FileIdentity {
                kind: EntryKind::Directory,
                ..then
            };
            assert!(!goes(folder, true), "a folder now");
        }
    }

    /// ntfs-3g: a folder has no time of creation, and its number may change.
    #[test]
    fn a_folder_that_was_replaced_is_told_from_one_in_use() {
        let folder = |ino, written| {
            let mut meta = Metadata::minimal(EntryKind::Directory);
            (meta.dev, meta.ino, meta.number_changes) = (Some(1), Some(ino), true);
            meta.modified = Some(Timestamp::new(written, 0));
            meta.identity().unwrap()
        };
        let then = folder(7, 100);
        assert!(then.is_same_file(&folder(7, 100)));
        assert!(then.is_same_file(&folder(7, 200)), "written into");
        assert!(then.is_same_file(&folder(8, 100)), "renumbered");
        assert!(!then.is_same_file(&folder(8, 200)), "another one");
        let elsewhere = FileIdentity { dev: 2, ..then };
        assert!(!then.is_same_file(&elsewhere));
        let file = FileIdentity {
            kind: EntryKind::File,
            ..then
        };
        assert!(!then.is_same_file(&file) && !file.is_same_file(&then));

        // Asked about once: with something put into it all the time, the
        // answer holds.
        let accepted = folder(8, 200);
        for written in 201..210 {
            assert!(accepted.is_what_was_accepted(&folder(8, written), false));
        }
        assert!(!accepted.is_what_was_accepted(&folder(9, 300), false));
        assert!(accepted.is_what_was_accepted(&folder(9, 300), true));
    }

    /// The empty date of a FAT drive is no time of creation.
    #[test]
    fn files_without_a_date_are_told_apart() {
        let file = |created, size, changes| {
            let mut meta = Metadata::minimal(EntryKind::File);
            (meta.dev, meta.ino, meta.size) = (Some(1), Some(7), size);
            meta.number_changes = changes;
            meta.created = Some(Timestamp::new(created, 0));
            meta.identity().unwrap()
        };
        // Midnight on 1 January 1980, west and east of Greenwich.
        for empty in [
            315_532_800,
            315_532_800 + 12 * 3600,
            315_532_800 - 14 * 3600,
        ] {
            assert!(!file(empty, 1, true).is_same_file(&file(empty, 2, true)));
            assert!(file(empty, 1, false).is_same_file(&file(empty, 2, false)));
        }
        let real = 1_000_000_000;
        assert!(file(real, 1, true).is_same_file(&file(real, 2, true)));
    }

    /// FAT: a file that was not used for a while has another number.
    #[test]
    fn a_number_that_changes_says_nothing() {
        for (f_type, last) in [(0xef53, true), (0x4d44, false), (0x2011_bab0, false)] {
            assert_eq!(numbers_last(f_type), last);
        }
        for created in [None, Some(Timestamp::new(1_000_000_000, 0))] {
            let mut meta = Metadata::minimal(EntryKind::File);
            (meta.dev, meta.ino, meta.number_changes) = (Some(1), Some(7), true);
            meta.created = created;
            meta.modified = Some(Timestamp::new(100, 0));
            let then = meta.identity().unwrap();
            meta.ino = Some(8);
            assert!(then.is_same_file(&meta.identity().unwrap()));
            // A drive without numbers.
            meta.ino = None;
            assert!(then.is_same_file(&meta.identity().unwrap()));
            match created {
                Some(_) => meta.created = Some(Timestamp::new(1_000_000_001, 0)),
                None => meta.modified = Some(Timestamp::new(150, 0)),
            }
            assert!(!then.is_same_file(&meta.identity().unwrap()));
        }
    }
}
