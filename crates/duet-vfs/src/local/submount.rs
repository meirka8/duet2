//! Other mounts inside a folder that is to be removed: nothing on them is
//! ever removed with it.
//!
//! A mount is told by its id, not by `st_dev`: a bind mount of the folder's
//! own drive has the same device, and a btrfs subvolume or a folder of an
//! overlay another one without being a mount.

use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use duet_types::VPath;
use rustix::fs::{self, AtFlags, Mode, OFlags};

use super::beneath::Loc;
use super::guard;

/// The id of the mount `fd` was opened on, as in `/proc/self/mountinfo`. The
/// kernel gives it to no other mount while `fd` is open. `None` if it does not
/// say, which it does since Linux 3.15 where `/proc` is there.
pub fn mount_id(fd: impl AsFd) -> Option<u64> {
    guard::assert_not_ui_thread();
    let flags = AtFlags::EMPTY_PATH | AtFlags::STATX_DONT_SYNC;
    if let Ok(st) = fs::statx(&fd, c"", flags, fs::StatxFlags::MNT_ID)
        && st.stx_mask & fs::StatxFlags::MNT_ID.bits() != 0
    {
        return Some(st.stx_mnt_id);
    }
    let info = format!("/proc/self/fdinfo/{}", fd.as_fd().as_raw_fd());
    id_in(&std::fs::read_to_string(info).ok()?)
}

/// The mount id in the text of `/proc/self/fdinfo/<fd>`.
fn id_in(fdinfo: &str) -> Option<u64> {
    let mut lines = fdinfo.lines();
    let id = lines.find_map(|line| line.strip_prefix("mnt_id:"))?;
    id.trim().parse().ok()
}

/// One line of `/proc/self/mountinfo`.
#[derive(Debug)]
struct Mount {
    id: u64,
    parent: u64,
    at: PathBuf,
}

/// The mounts of this process's namespace.
#[derive(Debug)]
pub struct Table(Vec<Mount>);

impl Table {
    /// `None` if it cannot be read. Blocks on `/proc`.
    pub fn read() -> Option<Table> {
        guard::assert_not_ui_thread();
        Some(Table::parse(&std::fs::read("/proc/self/mountinfo").ok()?))
    }

    fn parse(text: &[u8]) -> Table {
        // "36 35 98:0 /root /mnt\040a rw ..."
        let mount = |line: &[u8]| {
            let mut fields = line.split(|b| *b == b' ');
            let mut number = || std::str::from_utf8(fields.next()?).ok()?.parse().ok();
            let (id, parent) = (number()?, number()?);
            let at = OsString::from_vec(unescape(fields.nth(2)?)).into();
            Some(Mount { id, parent, at })
        };
        Table(text.split(|b| *b == b'\n').filter_map(mount).collect())
    }

    /// What is mounted inside the folder open as `folder`, by its path from
    /// there; an empty one if the folder is itself where something is mounted.
    ///
    /// Only what a walk from the folder would come upon, not what another mount
    /// covers: the first mount on any way down is on the folder's own one.
    pub fn inside(&self, folder: impl AsFd) -> Option<PathBuf> {
        let on = mount_id(&folder)?;
        let link = format!("/proc/self/fd/{}", folder.as_fd().as_raw_fd());
        self.below(on, &std::fs::read_link(link).ok()?)
    }

    fn below(&self, on: u64, folder: &Path) -> Option<PathBuf> {
        if self.0.iter().any(|m| m.id == on && m.at == folder) {
            return Some(PathBuf::new());
        }
        let mounted = self.0.iter().filter(|m| m.parent == on);
        mounted
            .filter_map(|m| m.at.strip_prefix(folder).ok())
            .filter(|below| !below.as_os_str().is_empty())
            .min()
            .map(Path::to_path_buf)
    }
}

/// The kernel's `\ooo` for a space, tab, line break or backslash.
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&first, after)) = rest.split_first() {
        if first == b'\\'
            && let Some(octal) = after.get(..3)
            && let Ok(octal) = std::str::from_utf8(octal)
            && let Ok(byte) = u8::from_str_radix(octal, 8)
        {
            out.push(byte);
            rest = &after[3..];
        } else {
            out.push(first);
            rest = after;
        }
    }
    out
}

/// The first of `folders` with something mounted in it or on it, and where
/// ([`crate::FileSystem::mount_inside`]). What is no folder, is not there or
/// cannot be opened has nothing.
pub fn first_with_mount(
    folders: &[VPath],
    resolve: impl Fn(&VPath) -> duet_types::Result<Loc>,
) -> Option<(usize, String)> {
    let table = Table::read()?;
    // `O_PATH`: also what the user may not read, and mounts nothing.
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    folders.iter().enumerate().find_map(|(index, folder)| {
        let at = resolve(folder).ok()?;
        let fd = fs::openat(at.dirfd(), at.name(), flags, Mode::empty()).ok()?;
        let mount = table.inside(&fd)?;
        Some((index, mount.to_string_lossy().into_owned()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &[u8] = b"20 1 8:1 / / rw - ext4 a rw\n\
        30 20 8:2 / /home/u/a\\040b/stick rw shared:3 - vfat b rw\n\
        31 30 8:3 / /home/u/a\\040b/stick/deep rw - ext4 c rw\n\
        32 20 8:1 /x /home/u/bound rw - ext4 a rw\n\
        33 20 8:4 / /over rw - ext4 d rw\n\
        34 20 8:5 / /over/below rw - ext4 e rw\n\
        no line at all\n";

    #[test]
    fn what_a_walk_would_come_upon_is_found_and_nothing_else() {
        let table = Table::parse(TABLE);
        assert_eq!(table.0.len(), 6);
        let below = |on, at: &str| {
            let found = table.below(on, Path::new(at))?;
            Some(found.to_str().unwrap().to_string())
        };
        let found = |s: &str| Some(s.to_string());
        assert_eq!(below(20, "/home/u"), found("a b/stick"));
        assert_eq!(below(20, "/home/u/a b"), found("stick"));
        assert_eq!(below(30, "/home/u/a b/stick"), found(""), "itself one");
        assert_eq!(below(32, "/home/u/bound"), found(""), "of the same drive");
        assert_eq!(below(20, "/home/u/a"), None, "only part of a name");
        assert_eq!(below(20, "/home/u/other"), None);
        // 34 was mounted before 33 covered it: no way leads there.
        assert_eq!(below(33, "/over/x"), None);
        assert_eq!(below(33, "/over/below"), None, "a folder of the upper one");
        assert_eq!(below(20, "/"), found(""));
    }

    #[test]
    fn the_id_is_the_one_of_the_table_however_it_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let fd = std::fs::File::open(dir.path()).unwrap();
        let id = mount_id(&fd).expect("known");
        assert!(Table::read().unwrap().0.iter().any(|m| m.id == id));
        let info = format!("/proc/self/fdinfo/{}", fd.as_raw_fd());
        assert_eq!(id_in(&std::fs::read_to_string(info).unwrap()), Some(id));
        assert_eq!(id_in("pos:\t0\nflags:\t02\n"), None);
    }

    #[test]
    fn an_octal_escape_is_a_byte_and_a_lone_backslash_itself() {
        assert_eq!(unescape(b"a\\040b\\134\\"), b"a b\\\\");
        assert_eq!(unescape(b"\\999\\12"), b"\\999\\12");
    }
}
