//! T-3.1.5 — metadata get/set: mode, times, ownership, xattrs, POSIX ACLs,
//! SELinux label.
//!
//! `duet_types::MetaPatch` (T-2.2.1) has no dedicated ACL/SELinux fields —
//! only `mode`/`uid`/`gid`/`modified`/`accessed`/`set_xattrs`/
//! `remove_xattrs`. That's not a gap this module needs to work around: on
//! Linux, POSIX ACLs and the SELinux label *are* extended attributes
//! (`system.posix_acl_access`/`system.posix_acl_default` and
//! `security.selinux` respectively — exactly the task brief's own
//! suggestion), so a caller sets either one by putting the right bytes
//! under the right name in `MetaPatch::set_xattrs`, and this module's
//! generic xattr handling covers them with no special-casing needed on the
//! *write* side. The *read* side ([`enrich`]) does special-case those two
//! names, purely as a convenience so `Metadata::acl`/`Metadata::
//! selinux_label` are populated without every caller having to know the
//! xattr name by heart.
//!
//! # Apply order
//!
//! At no moment, whenever the process is killed, may the entry be open to
//! somebody who is not let in by the whole patch. So if there is more than a
//! mode and times to apply:
//!
//! 1. The mode is closed to what both the group and everybody else will have
//!    ([`closed`]): until the next step the group is not the right one. The
//!    owner can write, which the kernel asks for to set `user.` attributes.
//! 2. Owner and group; the group alone if the owner is refused (only root
//!    gives files away). `chown(2)` also clears setuid, setgid and
//!    `security.capability`, so everything of that kind comes after it.
//! 3. Extended attributes, the access list last: it rewrites the mode's bits. It is
//!    set shut to all but the owner ([`AccessList::shut`]).
//! 4. The mode as asked.
//! 5. Times.
//!
//! What was granted to the *right* group is not granted to the one the entry
//! has if that could not be changed, nor what an access list qualified if the
//! list could not be set ([`AccessList`]). Nor does a program stay setuid or
//! setgid that has another owner or group.
//!
//! # Degrade, don't fail (T-3.1.5's AC)
//!
//! A filesystem that doesn't support a given field (tmpfs commonly lacks
//! ACL/SELinux xattr support; a filesystem mounted without `user_xattr`
//! rejects everything under `user.*`) reports `ENOTSUP`/`EOPNOTSUPP`.
//! [`set_meta`] treats that per-field, per the task's own instruction:
//! skip the field, record a warning, and keep applying the rest of the
//! patch, rather than failing the whole call over one unsupported field.
//! Warnings go to `eprintln!` today — `duet-vfs` has no logging dependency
//! yet; routing this through the real facility once one exists (tracked
//! separately, see the phase-3 logging work) is a follow-up, not a
//! silently-dropped requirement.

use std::collections::BTreeMap;
use std::path::Path;

use duet_types::{Metadata, Result, Timestamp, VPath};
use rustix::fs::{self, AtFlags, Gid, Mode as RustixMode, Timespec, Timestamps, Uid, XattrFlags};
use rustix::io::Errno;

use super::guard;
use super::pathutil::rustix_err;
use crate::ListFields;

/// The well-known xattr name POSIX ACLs live under (access ACL; there is
/// also `system.posix_acl_default` for directories' inherited-default ACL,
/// not separately modelled by `duet_types::Metadata` today).
const ACL_ACCESS_XATTR: &str = "system.posix_acl_access";
/// The well-known xattr name the SELinux label lives under.
const SELINUX_XATTR: &str = "security.selinux";

/// Whether `name` is one of the POSIX ACL xattrs (access or default).
fn is_posix_acl(name: &str) -> bool {
    name.starts_with("system.posix_acl_")
}

const XATTR_INITIAL_BUF: usize = 4096;
const XATTR_MAX_BUF: usize = 1 << 20;

/// Reads a single xattr's raw value, growing the read buffer on `ERANGE`.
/// `Ok(None)` for "attribute doesn't exist" or "this filesystem doesn't do
/// xattrs at all" alike — both are "nothing to report," not errors, for a
/// best-effort metadata read.
fn get_xattr_raw(path: &Path, name: &str) -> rustix::io::Result<Option<Vec<u8>>> {
    let mut cap = XATTR_INITIAL_BUF;
    loop {
        let mut buf = vec![0u8; cap];
        match fs::lgetxattr(path, name, &mut buf) {
            Ok(len) => {
                buf.truncate(len);
                return Ok(Some(buf));
            }
            Err(Errno::RANGE) if cap < XATTR_MAX_BUF => cap *= 4,
            Err(Errno::NODATA) | Err(Errno::NOTSUP) => return Ok(None),
            Err(e) => return Err(e),
        }
    }
}

/// Lists every xattr name set on `path`, growing the buffer on `ERANGE`.
fn list_xattr_names(path: &Path) -> rustix::io::Result<Vec<String>> {
    let mut cap = XATTR_INITIAL_BUF;
    loop {
        let mut buf = vec![0u8; cap];
        match fs::llistxattr(path, &mut buf) {
            Ok(len) => {
                buf.truncate(len);
                return Ok(buf
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect());
            }
            Err(Errno::RANGE) if cap < XATTR_MAX_BUF => cap *= 4,
            Err(Errno::NODATA) | Err(Errno::NOTSUP) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        }
    }
}

fn get_all_xattrs(path: &Path) -> rustix::io::Result<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    for name in list_xattr_names(path)? {
        if let Some(v) = get_xattr_raw(path, &name)? {
            out.insert(name, v);
        }
    }
    Ok(out)
}

/// Populates `md.xattrs`/`md.acl`/`md.selinux_label` per `fields`, on top
/// of whatever `local::statx` already filled in. Best-effort throughout:
/// an error reading one of these (including "not supported at all") just
/// leaves the corresponding field `None`, matching `ListFields`'s own
/// "hint, not contract" doc comment.
pub fn enrich(md: &mut Metadata, path: &Path, fields: ListFields) {
    guard::assert_not_ui_thread();
    if fields.contains(ListFields::XATTRS) {
        md.xattrs = get_all_xattrs(path).ok();
    }
    if fields.contains(ListFields::ACL) {
        md.acl = access_list(path);
    }
    if fields.contains(ListFields::SELINUX) {
        md.selinux_label = get_xattr_raw(path, SELINUX_XATTR)
            .ok()
            .flatten()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .map(|s| s.trim_end_matches('\0').to_string());
    }
}

/// The access list of `name` in the open folder, for a listing that asks for it:
/// without it a mode says too much, as its bits for the group are then those for
/// everybody the list names. (The other attributes a listing leaves out.)
pub(super) fn access_list_in(
    folder: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    kind: duet_types::EntryKind,
) -> Option<Vec<u8>> {
    use std::os::fd::AsRawFd;
    if !matches!(
        kind,
        duet_types::EntryKind::File | duet_types::EntryKind::Directory
    ) {
        return None;
    }
    // (There is no `getxattrat` before Linux 6.13.)
    let folder = format!("/proc/self/fd/{}", folder.as_raw_fd());
    access_list(&Path::new(&folder).join(name))
}

/// [`Metadata::acl`]: an error is not the same as none, which would open a copy to
/// whom the list keeps out.
fn access_list(path: &Path) -> Option<Vec<u8>> {
    or_unknown(get_xattr_raw(path, ACL_ACCESS_XATTR))
}

fn or_unknown(list: rustix::io::Result<Option<Vec<u8>>>) -> Option<Vec<u8>> {
    list.unwrap_or(Some(Vec::new()))
}

fn to_timespec(t: Timestamp) -> Timespec {
    Timespec {
        tv_sec: t.secs,
        tv_nsec: i64::from(t.nanos),
    }
}

fn omit_timespec() -> Timespec {
    Timespec {
        tv_sec: 0,
        tv_nsec: fs::UTIME_OMIT,
    }
}

/// What [`set_meta_at`] changes, held open from the first call to the last: whatever
/// is put at the path meanwhile is left alone. A symlink has no mode or attributes of
/// its own to speak of: by path its mode and lists are those of what it leads to.
struct Entry<'a> {
    at: &'a super::beneath::Loc,
    p: &'a VPath,
    /// `None` for a symlink.
    fd: Option<std::os::fd::OwnedFd>,
}

type Said<T> = std::result::Result<T, Errno>;

impl<'a> Entry<'a> {
    /// Beneath a root (a job's change, which never aims a mode at a link) a link is
    /// refused if `has_mode`.
    fn open(at: &'a super::beneath::Loc, p: &'a VPath, has_mode: bool) -> Result<Entry<'a>> {
        let flags = fs::OFlags::PATH | fs::OFlags::NOFOLLOW | fs::OFlags::CLOEXEC;
        let fd = fs::openat(at.dirfd(), at.name(), flags, RustixMode::empty())
            .map_err(|e| rustix_err("openat(O_PATH)", p, e))?;
        crate::go_on(p)?;
        let st = fs::fstat(&fd).map_err(|e| rustix_err("fstat", p, e))?;
        let is_link = fs::FileType::from_raw_mode(st.st_mode) == fs::FileType::Symlink;
        if is_link && has_mode && at.is_beneath() {
            return Err(super::beneath::refused_symlink(p));
        }
        let fd = (!is_link).then_some(fd);
        Ok(Entry { at, p, fd })
    }

    /// The open entry by a path, for the calls that take no `O_PATH` descriptor. It is
    /// a link, and has to be followed.
    fn proc(&self) -> Option<std::path::PathBuf> {
        use std::os::fd::AsRawFd;
        let fd = self.fd.as_ref()?.as_raw_fd();
        Some(format!("/proc/self/fd/{fd}").into())
    }

    /// (Linux has no `lchmod`: by path a link is followed.)
    fn chmod(&self, mode: u32) -> Result<()> {
        crate::go_on(self.p)?;
        let mode = RustixMode::from_raw_mode(mode);
        let done = match self.proc() {
            Some(path) => fs::chmodat(fs::CWD, &path, mode, AtFlags::empty()),
            None => fs::chmodat(self.at.dirfd(), self.at.name(), mode, AtFlags::empty()),
        };
        done.map_err(|e| rustix_err("chmod", self.p, e))
    }

    fn chown(&self, uid: Option<u32>, gid: Option<u32>) -> Said<()> {
        let (uid, gid) = (uid.map(Uid::from_raw), gid.map(Gid::from_raw));
        match &self.fd {
            Some(fd) => fs::chownat(fd, "", uid, gid, AtFlags::EMPTY_PATH),
            None => {
                let (dir, name) = (self.at.dirfd(), self.at.name());
                fs::chownat(dir, name, uid, gid, AtFlags::SYMLINK_NOFOLLOW)
            }
        }
    }

    fn owner(&self) -> Said<(u32, u32)> {
        let now = match &self.fd {
            Some(fd) => fs::fstat(fd)?,
            None => fs::statat(self.at.dirfd(), self.at.name(), AtFlags::SYMLINK_NOFOLLOW)?,
        };
        Ok((now.st_uid, now.st_gid))
    }

    fn set_attribute(&self, name: &str, value: &[u8]) -> Said<()> {
        #[cfg(test)]
        if let Some((set, _)) = tests::list_faults(name) {
            return Err(set);
        }
        match self.proc() {
            Some(path) => fs::setxattr(&path, name, value, XattrFlags::empty()),
            None => fs::lsetxattr(self.at.path(), name, value, XattrFlags::empty()),
        }
    }

    fn remove_attribute(&self, name: &str) -> Said<()> {
        #[cfg(test)]
        if let Some((_, removed)) = tests::list_faults(name) {
            return Err(removed);
        }
        match self.proc() {
            Some(path) => fs::removexattr(&path, name),
            None => fs::lremovexattr(self.at.path(), name),
        }
    }

    fn has_attribute(&self, name: &str) -> Said<bool> {
        let mut nowhere = [0u8; 0];
        let length = match self.proc() {
            Some(path) => fs::getxattr(&path, name, &mut nowhere),
            None => fs::lgetxattr(self.at.path(), name, &mut nowhere),
        };
        match length {
            Ok(_) => Ok(true),
            Err(Errno::NODATA | Errno::NOTSUP) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn set_times(&self, times: &Timestamps) -> Said<()> {
        match self.proc() {
            Some(path) => fs::utimensat(fs::CWD, &path, times, AtFlags::empty()),
            None => {
                let (dir, name) = (self.at.dirfd(), self.at.name());
                fs::utimensat(dir, name, times, AtFlags::SYMLINK_NOFOLLOW)
            }
        }
    }
}

/// `chmod`, without setuid, setgid and the sticky bit on a drive that refuses those
/// (FAT does).
fn chmod_or_less(mode: u32, chmod: impl Fn(u32) -> Result<()>) -> Result<()> {
    match chmod(mode) {
        Err(e) if e.kind() == duet_types::ErrorKind::Permission && mode & 0o7000 != 0 => {
            chmod(mode & 0o777)
        }
        done => done,
    }
}

#[cfg(test)]
pub fn set_meta(p: &VPath, m: &duet_types::MetaPatch) -> Result<()> {
    set_meta_at(&super::beneath::Loc::by_path(p)?, p, m)
}

/// The mode of an entry that is not yet what a patch makes of it: at most what
/// both the group and everybody else will have, and with an access list, which can
/// keep some of them out, only the owner's. For files and folders alike.
fn closed(mode: u32, has_list: bool) -> u32 {
    let shared = match has_list {
        true => 0,
        false => (mode >> 3) & mode & 0o5,
    };
    mode & 0o700 | 0o600 | shared << 3 | shared
}

/// An access list as the kernel gives it out (`linux/posix_acl_xattr.h`): the
/// version, then `{tag, rights, id}` for each entry.
struct AccessList(Vec<(u16, u16, u32)>);

impl AccessList {
    const VERSION: u32 = 2;
    const USER: u16 = 0x02;
    const GROUP_OBJ: u16 = 0x04;
    const GROUP: u16 = 0x08;
    const MASK: u16 = 0x10;
    const OTHER: u16 = 0x20;

    fn parse(raw: &[u8]) -> Option<Self> {
        let (version, entries) = raw.split_first_chunk::<4>()?;
        if u32::from_le_bytes(*version) != Self::VERSION || entries.len() % 8 != 0 {
            return None;
        }
        let entry = |e: &[u8]| {
            (
                u16::from_le_bytes([e[0], e[1]]),
                u16::from_le_bytes([e[2], e[3]]),
                u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
            )
        };
        Some(Self(entries.chunks_exact(8).map(entry).collect()))
    }

    fn raw(&self) -> Vec<u8> {
        let mut raw = Self::VERSION.to_le_bytes().to_vec();
        for (tag, rights, id) in &self.0 {
            raw.extend_from_slice(&tag.to_le_bytes());
            raw.extend_from_slice(&rights.to_le_bytes());
            raw.extend_from_slice(&id.to_le_bytes());
        }
        raw
    }

    fn of(&self, tag: u16) -> Option<u32> {
        let mut entries = self.0.iter();
        entries.find(|e| e.0 == tag).map(|e| u32::from(e.1 & 0o7))
    }

    fn mask(&self) -> u32 {
        self.of(Self::MASK).unwrap_or(0o7)
    }

    /// What the group and everybody else have of `mode`, which this list goes
    /// with. (The bits a mode has for the group are the mask.)
    fn rights(&self) -> (u32, u32) {
        let group = self.of(Self::GROUP_OBJ).unwrap_or(0) & self.mask();
        (group, self.of(Self::OTHER).unwrap_or(0))
    }

    /// This list, letting in the owner only: the bits of a mode open it to the
    /// others again.
    fn shut(mut self) -> Self {
        let has_mask = self.of(Self::MASK).is_some();
        for (tag, rights, _) in &mut self.0 {
            let is_shut = match *tag {
                Self::MASK | Self::OTHER => true,
                Self::GROUP_OBJ => !has_mask,
                _ => false,
            };
            if is_shut {
                *rights = 0;
            }
        }
        self
    }

    /// For an entry of another group: neither it nor everybody else, who the
    /// right group's members now are, has more than both were to have.
    fn of_another_group(mut self) -> Self {
        let (group, others) = self.rights();
        for (tag, rights, _) in &mut self.0 {
            if matches!(*tag, Self::GROUP_OBJ | Self::OTHER) {
                *rights = (group & others) as u16;
            }
        }
        self
    }

    /// `mode` for an entry that cannot have this list: whom it names, for less than
    /// they would have otherwise, may be in the group or anybody.
    fn without(&self, mode: u32) -> u32 {
        let named = |e: &&(u16, u16, u32)| matches!(e.0, Self::USER | Self::GROUP);
        let least = self.0.iter().filter(named);
        let least = least.fold(0o7, |least, e| least & u32::from(e.1) & self.mask());
        let (group, others) = self.rights();
        mode & !0o77 | (group & least) << 3 | (group & others & least)
    }

    /// The bits of a mode for the group and everybody else that has this list.
    fn bits(&self) -> u32 {
        let (group, others) = self.rights();
        self.of(Self::MASK).unwrap_or(group) << 3 | others
    }
}

/// What [`give`] could not.
#[derive(Default, Clone, Copy)]
struct Refused {
    owner: bool,
    group: bool,
}

/// Makes `uid` and `gid` the owner and the group: the group alone if the owner is
/// refused, as it is to everybody but root. `chown` does it (`None` leaves one as it
/// is), and `now` says whose the entry is. A yes is not believed if it `matters`:
/// some drives say it and change nothing.
fn give(
    uid: Option<u32>,
    gid: Option<u32>,
    matters: bool,
    chown: impl Fn(Option<u32>, Option<u32>) -> std::result::Result<(), Errno>,
    now: impl Fn() -> std::result::Result<(u32, u32), Errno>,
) -> std::result::Result<Refused, Errno> {
    let mut done = chown(uid, gid);
    if matches!(done, Err(e) if is_refusal(e)) && uid.is_some() && gid.is_some() {
        done = chown(None, gid);
    } else if done.is_ok() && !matters {
        return Ok(Refused::default());
    }
    match done {
        Err(e) if !is_refusal(e) => return Err(e),
        _ => {}
    }
    let (owner, group) = now()?;
    Ok(Refused {
        owner: uid.is_some_and(|uid| uid != owner),
        group: gid.is_some_and(|gid| gid != group),
    })
}

/// Not ours to give, a filesystem without owners, or one that does not know this one:
/// `EINVAL` from NFSv4 and in a container, `EOVERFLOW` where a mount maps them.
fn is_refusal(e: Errno) -> bool {
    matches!(
        e,
        Errno::PERM | Errno::ROFS | Errno::NOTSUP | Errno::NOSYS | Errno::INVAL | Errno::OVERFLOW
    )
}

/// Whether it matters for `mode` whose the entry is: to the group's rights, those of a
/// list, or who a program runs as.
fn depends_on_the_owner(mode: u32, has_list: bool) -> bool {
    has_list || mode & 0o6000 != 0 || (mode >> 3 ^ mode) & 0o7 != 0
}

/// `error` from taking the access list `name` away, unless there is none: some drives
/// refuse to take away what they do not have.
fn unless_none(name: &str, error: Errno, is_there: Said<bool>) -> Said<()> {
    match is_there {
        Ok(false) if is_posix_acl(name) => Ok(()),
        _ => Err(error),
    }
}

/// [`set_meta`] of `p` acted on where `at` says (by path, or beneath a
/// job's root: `local::beneath`), all of it on the one [`Entry`] that is there first.
/// The order and why: the module's documentation.
pub fn set_meta_at(at: &super::beneath::Loc, p: &VPath, m: &duet_types::MetaPatch) -> Result<()> {
    guard::assert_not_ui_thread();
    crate::go_on(p)?;
    let entry = Entry::open(at, p, m.mode.is_some())?;
    let mut warnings: Vec<String> = Vec::new();
    let list = m.set_xattrs.get(ACL_ACCESS_XATTR);

    // 1. Closed, if anything comes between this and the mode as asked. Linux has
    // no `lchmod`; `chmodat` always follows a symlink in the last component.
    let has_more = m.uid.is_some()
        || m.gid.is_some()
        || !m.set_xattrs.is_empty()
        || !m.remove_xattrs.is_empty();
    // (A copied one says what kind of entry it is of, too.)
    let asked = m.mode.map(|mode| mode & 0o7777);
    let first = asked.map(|mode| match has_more {
        true => closed(mode, list.is_some()),
        false => mode,
    });
    if let Some(first) = first {
        chmod_or_less(first, |mode| entry.chmod(mode))?;
    }
    // T-10.2.1 crash point: closed, and nothing else yet.
    crate::failpoint::hit("vfs.set_meta.phase_done", 1);

    // 2. Owner and group.
    crate::go_on(p)?;
    let refused = match (m.uid, m.gid) {
        (None, None) => Refused::default(),
        (uid, gid) => {
            let matters = asked.is_some_and(|mode| depends_on_the_owner(mode, list.is_some()));
            let chown = |uid, gid| entry.chown(uid, gid);
            give(uid, gid, matters, chown, || entry.owner())
                .map_err(|e| rustix_err("chownat", p, e))?
        }
    };
    if refused.owner || refused.group {
        warnings.push("the owner or group could not be kept".to_string());
    }

    // 3. Extended attributes, the access lists last: setting one rewrites the
    // owner's bits, and can take away the right to write that `user.` ones need.
    let (mut mode, mut has_list) = (asked, list.is_some());
    for acl_pass in [false, true] {
        for (name, value) in m
            .set_xattrs
            .iter()
            .filter(|(n, _)| is_posix_acl(n) == acl_pass)
        {
            crate::go_on(p)?;
            let access = (name == ACL_ACCESS_XATTR).then(|| AccessList::parse(value));
            let mut cut = None;
            if let Some(Some(list)) = &access {
                let mut list = AccessList(list.0.clone());
                if refused.group {
                    list = list.of_another_group();
                    mode = mode.map(|mode| mode & !0o77 | list.bits());
                }
                // btrfs, f2fs and tmpfs set the mode that goes with a list before the
                // list: for a moment that alone would count.
                if mode.is_some() {
                    list = list.shut();
                }
                cut = Some(list.raw());
            }
            let value = cut.as_ref().unwrap_or(value);
            // (One that could not be read: [`Metadata::acl`].)
            let set = match access.is_some() && value.is_empty() {
                true => Err(Errno::NOTSUP),
                false => entry.set_attribute(name, value),
            };
            if let Err(e) = set {
                // (`EINVAL`: a list that names somebody unknown to a container.)
                let is_unknown = is_posix_acl(name) && e == Errno::INVAL;
                if e == Errno::NOTSUP || e == Errno::PERM || is_unknown {
                    if let Some(list) = access {
                        // (One that was there is not to stand in for it: one the folder
                        // gave would get its mask back with the mode below, and let in
                        // whom the source kept out. If it stays, the change fails.)
                        match entry.remove_attribute(name) {
                            Ok(()) | Err(Errno::NODATA | Errno::NOTSUP) => {}
                            Err(e) => {
                                let is_there = entry.has_attribute(name);
                                unless_none(name, e, is_there)
                                    .map_err(|e| rustix_err("lremovexattr", p, e))?
                            }
                        }
                        has_list = false;
                        mode = asked.map(|mode| match list {
                            Some(list) => list.without(mode),
                            None => mode & !0o77,
                        });
                    }
                    warnings.push(format!(
                        "xattr {name:?} could not be set (unsupported or denied on this \
                         filesystem): {e}"
                    ));
                    continue;
                }
                return Err(rustix_err("lsetxattr", p, e));
            }
        }
        for name in m
            .remove_xattrs
            .iter()
            .filter(|n| is_posix_acl(n) == acl_pass)
        {
            crate::go_on(p)?;
            match entry.remove_attribute(name) {
                // Not there, or a filesystem that has none.
                Ok(()) | Err(Errno::NODATA | Errno::NOTSUP) => {}
                Err(e) => {
                    let is_there = entry.has_attribute(name);
                    unless_none(name, e, is_there).map_err(|e| rustix_err("lremovexattr", p, e))?
                }
            }
        }
    }

    // T-10.2.1 crash point: the access list, shut.
    crate::failpoint::hit("vfs.set_meta.list_set", 0);

    // 4. The mode as asked, or what is left of it.
    if let Some(mut mode) = mode {
        if refused.owner {
            mode &= !0o4000;
        }
        if refused.group {
            mode &= !0o2000;
            if !has_list {
                let both = (mode >> 3) & mode & 0o7;
                mode = mode & !0o77 | both << 3 | both;
            }
        }
        if first != Some(mode) || list.is_some() {
            chmod_or_less(mode, |mode| entry.chmod(mode))?;
        }
    }
    // T-10.2.1 crash point: everything but the times.
    crate::failpoint::hit("vfs.set_meta.phase_done", 2);

    // 5. Times.
    if m.modified.is_some() || m.accessed.is_some() {
        let times = Timestamps {
            last_access: m.accessed.map(to_timespec).unwrap_or_else(omit_timespec),
            last_modification: m.modified.map(to_timespec).unwrap_or_else(omit_timespec),
        };
        crate::go_on(p)?;
        entry
            .set_times(&times)
            .map_err(|e| rustix_err("utimensat", p, e))?;
    }
    // T-10.2.1 crash point: everything applied.
    crate::failpoint::hit("vfs.set_meta.phase_done", 3);

    for w in &warnings {
        // See module doc comment: no logging dependency yet, this is the
        // documented interim sink for "recorded warning, not a hard
        // error."
        eprintln!("duet-vfs local::meta::set_meta: {w}");
    }
    Ok(())
}

/// Whether the open file has an access list. In doubt it has.
pub(super) fn has_access_list(file: impl std::os::fd::AsFd) -> bool {
    let mut nowhere = [0u8; 0];
    !matches!(
        fs::fgetxattr(file, ACL_ACCESS_XATTR, &mut nowhere),
        Err(Errno::NODATA | Errno::NOTSUP)
    )
}

#[cfg(test)]
mod tests {
    use duet_types::{MetaPatch, UnixPathBuf};
    use tempfile::TempDir;

    use super::*;
    use crate::local::pathutil::local_path;
    use rustix::fs::CWD;

    fn vp(dir: &TempDir, name: &str) -> VPath {
        VPath::local(UnixPathBuf::new(&format!("{}/{}", dir.path().display(), name)).unwrap())
    }

    /// T-3.1.5 AC: round-trip test -- set then get preserves mode, times,
    /// ownership (to the same uid/gid the test runs as, since arbitrary
    /// chown needs privilege this environment doesn't have), and a plain
    /// xattr.
    #[test]
    fn round_trip_mode_times_owner_and_xattr() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"content").unwrap();
        let target = vp(&dir, "f.txt");
        let path = local_path(&target).unwrap();

        let my_uid = rustix::process::getuid().as_raw();
        let my_gid = rustix::process::getgid().as_raw();

        let patch = MetaPatch {
            mode: Some(0o640),
            uid: Some(my_uid),
            gid: Some(my_gid),
            modified: Some(Timestamp::new(1_700_000_000, 123_000_000)),
            accessed: Some(Timestamp::new(1_600_000_000, 0)),
            set_xattrs: BTreeMap::from([("user.duet.test".to_string(), b"hello-xattr".to_vec())]),
            remove_xattrs: Vec::new(),
        };
        set_meta(&target, &patch).unwrap();

        let st = fs::statat(CWD, &path, AtFlags::SYMLINK_NOFOLLOW).unwrap();
        assert_eq!(st.st_mode & 0o777, 0o640);
        assert_eq!(st.st_uid, my_uid);
        assert_eq!(st.st_gid, my_gid);
        assert_eq!(st.st_mtime, 1_700_000_000);
        assert_eq!(st.st_atime, 1_600_000_000);

        let xattrs = get_all_xattrs(&path).unwrap();
        assert_eq!(
            xattrs.get("user.duet.test").map(Vec::as_slice),
            Some(b"hello-xattr".as_slice())
        );

        let mut md = Metadata::minimal(duet_types::EntryKind::File);
        enrich(&mut md, &path, ListFields::XATTRS);
        assert_eq!(
            md.xattrs.unwrap().get("user.duet.test").map(Vec::as_slice),
            Some(b"hello-xattr".as_slice())
        );
    }

    /// T-5.1.6: proves the apply-order fix, gated on actually running as
    /// root -- confirmed empirically while writing this test that an
    /// *unprivileged* `chown` clears setuid/setgid on Linux unconditionally
    /// (even a no-op chown to the caller's own current uid/gid), regardless
    /// of whether it runs before or after `chmod`. That's expected kernel
    /// behaviour (`should_remove_suid`, gated on the caller lacking
    /// `CAP_FSETID`), not something this ordering fix changes or could ever
    /// change for an unprivileged caller -- the fix's actual benefit is
    /// specifically for a *privileged* process (root, which normally holds
    /// `CAP_FSETID`, so its `chown` does *not* clear these bits): applying
    /// ownership before mode (this module's behaviour before T-5.1.6) would
    /// still be *safe* for root today, but the fix matters the moment
    /// ownership is applied through a path that ever runs without
    /// `CAP_FSETID` while still being able to `chown` (a `setcap`'d
    /// helper, say) -- not reproducible in this unprivileged dev/CI
    /// environment, so this test degrades to a recorded skip rather than a
    /// false pass or a spurious failure, per this codebase's existing
    /// precedent for privilege/environment-dependent behaviour (see e.g.
    /// this module's own ACL/SELinux tests).
    #[test]
    fn setuid_bit_survives_ownership_application_when_privileged() {
        if rustix::process::getuid().as_raw() != 0 {
            eprintln!(
                "setuid_bit_survives_ownership_application_when_privileged: not running as \
                 root -- skipping. An unprivileged chown clears setuid/setgid unconditionally \
                 on Linux regardless of apply order (confirmed directly while writing this \
                 test), so this ordering fix's benefit can only be observed running \
                 privileged. Recorded, not a test failure."
            );
            return;
        }

        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"content").unwrap();
        let target = vp(&dir, "f.txt");
        let path = local_path(&target).unwrap();

        let my_uid = rustix::process::getuid().as_raw();
        let my_gid = rustix::process::getgid().as_raw();

        let patch = MetaPatch {
            mode: Some(0o4750), // setuid + rwxr-x---
            uid: Some(my_uid),
            gid: Some(my_gid),
            ..Default::default()
        };
        set_meta(&target, &patch).unwrap();

        let st = fs::statat(CWD, &path, AtFlags::SYMLINK_NOFOLLOW).unwrap();
        assert_eq!(
            st.st_mode & 0o7777,
            0o4750,
            "the setuid bit must survive when a privileged process applies ownership last"
        );
    }

    /// The order-independent regression case *is* fully testable
    /// unprivileged: `set_meta` must apply `mode` before attempting
    /// ownership at all, so a setuid bit survives whenever the patch
    /// carries no `uid`/`gid` (the common case for a plain, same-owner
    /// copy) -- no chown call happens, so nothing can clear it.
    #[test]
    fn setuid_bit_survives_when_the_patch_has_no_ownership_change() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"content").unwrap();
        let target = vp(&dir, "f.txt");
        let path = local_path(&target).unwrap();

        let patch = MetaPatch {
            mode: Some(0o4750), // setuid + rwxr-x---
            ..Default::default()
        };
        set_meta(&target, &patch).unwrap();

        let st = fs::statat(CWD, &path, AtFlags::SYMLINK_NOFOLLOW).unwrap();
        assert_eq!(st.st_mode & 0o7777, 0o4750);
    }

    /// T-3.1.5 AC: "unsupported attributes degrade with a recorded
    /// warning, not a hard error." Removing a nonexistent xattr is the one
    /// deterministic, environment-independent way to exercise the
    /// degrade-not-fail path without depending on a specific filesystem's
    /// ACL/SELinux support (which varies -- see the module/task doc
    /// comments): `set_meta` must not fail the whole call over it.
    #[test]
    fn remove_nonexistent_xattr_does_not_fail_the_call() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"x").unwrap();
        let target = vp(&dir, "f.txt");
        let patch = MetaPatch {
            remove_xattrs: vec!["user.duet.does-not-exist".to_string()],
            ..Default::default()
        };
        set_meta(&target, &patch).unwrap();
    }

    /// T-5.1.6: an unprivileged `chown` to a uid the caller doesn't own
    /// (root's, here -- reliably not-ours in any dev/CI environment this
    /// test actually runs unprivileged in) must degrade the same way an
    /// unsupported xattr already does: a recorded warning, not a hard
    /// failure of the whole call -- and everything *before* ownership in
    /// the apply order (mode, in this case) must still have taken effect.
    /// This is what makes it safe for `plan_copy`/`plan_move` (T-5.1.6) to
    /// unconditionally attempt ownership preservation on every copy,
    /// rather than needing to pre-check privilege itself.
    #[test]
    fn chown_to_an_unowned_uid_degrades_instead_of_failing_the_whole_call() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"x").unwrap();
        let target = vp(&dir, "f.txt");
        let path = local_path(&target).unwrap();
        let my_uid = rustix::process::getuid().as_raw();
        assert_ne!(
            my_uid, 0,
            "this test assumes it's not already running as root"
        );

        let patch = MetaPatch {
            mode: Some(0o640),
            uid: Some(0), // root -- not ours, and we're not privileged to claim it
            ..Default::default()
        };
        set_meta(&target, &patch).unwrap();

        let st = fs::statat(CWD, &path, AtFlags::SYMLINK_NOFOLLOW).unwrap();
        assert_eq!(
            st.st_mode & 0o777,
            0o640,
            "mode must still have been applied even though ownership was denied"
        );
        assert_eq!(
            st.st_uid, my_uid,
            "the failed chown must not have partially applied"
        );
    }

    /// A read-only source (mode `0444`) with a `user.*` xattr: `set_meta`
    /// applies the mode first, and the kernel then refuses `setxattr` in
    /// the `user.` namespace on a file its owner cannot write (`EACCES`).
    /// Copying such a file used to fail outright; the xattr must land and
    /// the mode must end up exactly as asked.
    #[test]
    fn xattrs_land_on_a_file_whose_new_mode_is_read_only() {
        let dir = TempDir::new().unwrap();
        if skip_without_user_xattrs(
            dir.path(),
            "xattrs_land_on_a_file_whose_new_mode_is_read_only",
        ) {
            return;
        }
        std::fs::write(dir.path().join("f"), b"x").unwrap();
        let target = vp(&dir, "f");
        set_meta(
            &target,
            &MetaPatch {
                mode: Some(0o444),
                set_xattrs: BTreeMap::from([("user.duet.test".to_string(), b"ro".to_vec())]),
                ..Default::default()
            },
        )
        .unwrap();
        let path = local_path(&target).unwrap();
        assert_eq!(
            get_xattr_raw(&path, "user.duet.test").unwrap().as_deref(),
            Some(b"ro".as_slice())
        );
        assert_eq!(fs::stat(&path).unwrap().st_mode & 0o7777, 0o444);
    }

    /// `DUET_REQUIRE_XATTRS=1` (set in CI) turns "this machine cannot store
    /// a POSIX ACL or a `user.` xattr here" from a recorded skip into a
    /// failure, so the tests that need them cannot pass by not running.
    fn xattrs_required() -> bool {
        std::env::var_os("DUET_REQUIRE_XATTRS").is_some_and(|v| v == "1")
    }

    /// Whether `dir`'s filesystem stores `user.` xattrs. tmpfs only does
    /// from Linux 6.6; before that `setxattr` answers `EOPNOTSUPP`.
    fn user_xattrs_supported(dir: &Path) -> bool {
        let probe = dir.join(".user-xattr-probe");
        std::fs::write(&probe, b"").unwrap();
        let result = fs::lsetxattr(&probe, "user.duet.probe", b"1", XattrFlags::empty());
        std::fs::remove_file(&probe).unwrap();
        match result {
            Ok(()) => true,
            Err(Errno::NOTSUP) => false,
            Err(e) => panic!("probing user xattr support in {}: {e}", dir.display()),
        }
    }

    /// Skips the calling test (returns `true`) when `dir` holds no `user.`
    /// xattrs and `DUET_REQUIRE_XATTRS` does not demand them.
    fn skip_without_user_xattrs(dir: &Path, test: &str) -> bool {
        if user_xattrs_supported(dir) {
            return false;
        }
        assert!(
            !xattrs_required(),
            "DUET_REQUIRE_XATTRS=1 but {} stores no user. xattrs",
            dir.display()
        );
        eprintln!(
            "skipping {test}: {} stores no user. xattrs (tmpfs before Linux 6.6); set \
             DUET_REQUIRE_XATTRS=1 to make this a failure",
            dir.display()
        );
        true
    }

    /// A `TempDir` on tmpfs (`/dev/shm`), where ACL support is a kernel
    /// build option (`CONFIG_TMPFS_POSIX_ACL`) that every mainstream
    /// distribution and GitHub's runners enable.
    fn tmpfs_tempdir() -> Option<TempDir> {
        const TMPFS_MAGIC: i64 = 0x0102_1994;
        let dir = TempDir::new_in("/dev/shm").ok()?;
        (fs::statfs(dir.path()).ok()?.f_type == TMPFS_MAGIC).then_some(dir)
    }

    /// A non-trivial POSIX access ACL in the kernel's xattr encoding
    /// (`linux/posix_acl_xattr.h`: a little-endian `u32` version 2, then
    /// `{u16 tag, u16 perm, u32 id}` entries sorted by tag): owner
    /// `owner_perm` (an `rwx` octal digit),
    /// a named-user entry for `uid` with `r--`, group `r--`, mask `r--`,
    /// other `---`. The named entry is what makes it non-trivial -- an ACL
    /// with only the three base entries is just `st_mode`, and the kernel
    /// folds it into the mode instead of storing it.
    fn named_user_acl(uid: u32, owner_perm: u16) -> Vec<u8> {
        const UNDEFINED_ID: u32 = u32::MAX;
        let entries: [(u16, u16, u32); 5] = [
            (0x01, owner_perm, UNDEFINED_ID), // ACL_USER_OBJ
            (0x02, 4, uid),                   // ACL_USER
            (0x04, 4, UNDEFINED_ID),          // ACL_GROUP_OBJ
            (0x10, 4, UNDEFINED_ID),          // ACL_MASK
            (0x20, 0, UNDEFINED_ID),          // ACL_OTHER
        ];
        let mut out = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in entries {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&perm.to_le_bytes());
            out.extend_from_slice(&id.to_le_bytes());
        }
        out
    }

    const NO_ID: u32 = u32::MAX;

    /// Rights for the owner, `named` users, the group, the mask and others.
    fn list(named: &[(u32, u16)], group: u16, mask: u16, others: u16) -> AccessList {
        let mut entries = vec![(0x01, 6, NO_ID)];
        entries.extend(named.iter().map(|(id, rights)| (0x02, *rights, *id)));
        entries.extend([(0x04, group, NO_ID), (0x10, mask, NO_ID)]);
        entries.push((0x20, others, NO_ID));
        AccessList(entries)
    }

    fn mode_and_group(path: &Path) -> (u32, u32) {
        let st = fs::stat(path).unwrap();
        (st.st_mode & 0o7777, st.st_gid)
    }

    /// (Only root gives a file to root's group.)
    #[test]
    fn a_group_that_cannot_be_kept_leaves_its_rights_to_nobody() {
        if rustix::process::getuid().is_root() {
            eprintln!("skipping: root may give files to any group");
            return;
        }
        for (mode, left) in [
            (0o640, 0o600),
            (0o660, 0o600),
            (0o664, 0o644),
            (0o604, 0o600),
            (0o644, 0o644),
            (0o444, 0o444),
            (0o440, 0o400),
            (0o750, 0o700),
            (0o2755, 0o755),
        ] {
            for folder in [false, true] {
                let dir = TempDir::new().unwrap();
                let path = dir.path().join("it");
                match folder {
                    true => std::fs::create_dir(&path).unwrap(),
                    false => std::fs::write(&path, b"x").unwrap(),
                }
                let patch = MetaPatch {
                    gid: Some(0),
                    ..MetaPatch::default().with_mode(mode)
                };
                set_meta(&vp(&dir, "it"), &patch).unwrap();
                assert_eq!(mode_and_group(&path).0, left, "{mode:o} {folder}");
            }
        }
    }

    /// Without root the owner is refused, and the group may be any of one's own.
    #[test]
    fn the_group_is_kept_where_the_owner_is_not() {
        let mine = rustix::process::getegid();
        let others = rustix::process::getgroups().unwrap();
        let other = others.into_iter().find(|gid| *gid != mine);
        let (Some(other), false) = (other, rustix::process::getuid().is_root()) else {
            eprintln!("skipping: root, or a user of one group only");
            return;
        };
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("it");
        std::fs::write(&path, b"x").unwrap();
        let patch = MetaPatch {
            uid: Some(0),
            gid: Some(other.as_raw()),
            ..MetaPatch::default().with_mode(0o4640)
        };
        set_meta(&vp(&dir, "it"), &patch).unwrap();
        // (And no program of root's is one of mine.)
        assert_eq!(mode_and_group(&path), (0o640, other.as_raw()));
    }

    /// What the drive says to `chown` of the owner and group, and of the group alone;
    /// whose the entry is then; and what is taken for refused.
    #[test]
    fn what_a_drive_says_of_the_owner_is_checked() {
        use std::cell::RefCell;
        let (yes, all) = (Ok(()), (1000, 100));
        for (says, matters, is_now, refused, asked) in [
            // (Not looked at: nothing depends on it.)
            ([yes, yes], false, all, (false, false), 1),
            ([yes, yes], true, all, (true, true), 1),
            ([yes, yes], true, (0, 998), (false, false), 1),
            ([Err(Errno::PERM), yes], true, (1000, 998), (true, false), 2),
            (
                [Err(Errno::INVAL), yes],
                true,
                (1000, 998),
                (true, false),
                2,
            ),
            ([Err(Errno::INVAL); 2], false, all, (true, true), 2),
            ([Err(Errno::OVERFLOW); 2], true, all, (true, true), 2),
            ([Err(Errno::INVAL); 2], true, (0, 998), (false, false), 2),
        ] {
            let calls = RefCell::new(Vec::new());
            let chown = |uid: Option<u32>, gid| {
                calls.borrow_mut().push((uid, gid));
                says[usize::from(uid.is_none())]
            };
            let got = give(Some(0), Some(998), matters, chown, || Ok(is_now)).unwrap();
            assert_eq!((got.owner, got.group), refused, "{says:?} {is_now:?}");
            let expected = [(Some(0), Some(998)), (None, Some(998))];
            assert_eq!(calls.into_inner(), expected[..asked], "{says:?}");
        }
        for says in [[Err(Errno::IO); 2], [Err(Errno::PERM), Err(Errno::IO)]] {
            let chown = |uid: Option<u32>, _| says[usize::from(uid.is_none())];
            let got = give(Some(0), Some(998), true, chown, || Ok(all));
            assert_eq!(got.err(), Some(Errno::IO));
        }
        for (mode, has_list, matters) in [
            (0o644, false, false),
            (0o777, false, false),
            (0o640, false, true),
            (0o664, false, true),
            (0o2755, false, true),
            (0o4755, false, true),
            (0o600, false, false),
            (0o600, true, true),
        ] {
            assert_eq!(depends_on_the_owner(mode, has_list), matters, "{mode:o}");
        }
    }

    /// Some drives refuse to take away a list that is not there.
    #[test]
    fn an_error_taking_away_a_list_counts_if_there_is_one() {
        let dir = tmpfs_tempdir().unwrap_or_else(|| TempDir::new().unwrap());
        let path = dir.path().join("it");
        std::fs::write(&path, b"x").unwrap();
        let p = vp(&dir, "it");
        let at = crate::local::beneath::Loc::by_path(&p).unwrap();
        let entry = Entry::open(&at, &p, false).unwrap();
        let refused = |name| unless_none(name, Errno::PERM, entry.has_attribute(name));
        assert_eq!(refused(ACL_ACCESS_XATTR), Ok(()));
        assert_eq!(refused("user.other"), Err(Errno::PERM));
        if !stores_lists(dir.path()) {
            return;
        }
        let raw = list(&[(1, 4)], 4, 4, 0).raw();
        fs::lsetxattr(&path, ACL_ACCESS_XATTR, &raw, XattrFlags::empty()).unwrap();
        assert_eq!(refused(ACL_ACCESS_XATTR), Err(Errno::PERM));
        let unknown = unless_none(ACL_ACCESS_XATTR, Errno::PERM, Err(Errno::IO));
        assert_eq!(unknown, Err(Errno::PERM));
    }

    /// What is put at the path while its predecessor is changed is left alone.
    #[test]
    fn a_change_stays_with_what_it_began_on() {
        let dir = tmpfs_tempdir().unwrap_or_else(|| TempDir::new().unwrap());
        let (path, p) = (dir.path().join("it"), vp(&dir, "it"));
        let write = |mode| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&path, b"x").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        write(0o644);
        let at = crate::local::beneath::Loc::by_path(&p).unwrap();
        let entry = Entry::open(&at, &p, true).unwrap();
        std::fs::rename(&path, dir.path().join("old")).unwrap();
        write(0o600);
        let before = std::fs::metadata(&path).unwrap();
        let (uid, gid) = entry.owner().unwrap();
        entry.chown(Some(uid), Some(gid)).unwrap();
        if stores_lists(dir.path()) {
            let raw = list(&[(1, 4)], 4, 4, 0).raw();
            entry.set_attribute(ACL_ACCESS_XATTR, &raw).unwrap();
            assert_eq!(entry.has_attribute(ACL_ACCESS_XATTR), Ok(true));
            entry.remove_attribute(ACL_ACCESS_XATTR).unwrap();
            assert_eq!(entry.has_attribute(ACL_ACCESS_XATTR), Ok(false));
            entry.set_attribute(ACL_ACCESS_XATTR, &raw).unwrap();
            assert_eq!(get_xattr_raw(&path, ACL_ACCESS_XATTR), Ok(None));
        }
        entry.chmod(0o664).unwrap();
        let time = to_timespec(Timestamp { secs: 7, nanos: 0 });
        let times = Timestamps {
            last_access: time,
            last_modification: time,
        };
        entry.set_times(&times).unwrap();
        use std::os::unix::fs::MetadataExt;
        let now = std::fs::metadata(&path).unwrap();
        let all = |m: &std::fs::Metadata| (m.ino(), m.mode(), m.ctime(), m.ctime_nsec(), m.mtime());
        assert_eq!(all(&now), all(&before));
        let old = std::fs::metadata(dir.path().join("old")).unwrap();
        assert_eq!((old.mode() & 0o777, old.mtime()), (0o664, 7));
    }

    /// Nor does a call begin on anything that nobody waits for any more.
    #[test]
    fn a_call_that_was_given_up_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicBool;
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("it"), b"x").unwrap();
        let path = dir.path().join("it");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let patch = duet_types::MetaPatch {
            mode: Some(0o664),
            ..Default::default()
        };
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        for (is_given_up, then) in [(true, 0o600), (false, 0o664)] {
            let flag = std::sync::Arc::new(AtomicBool::new(is_given_up));
            let done = async { set_meta(&vp(&dir, "it"), &patch) };
            let runtime = tokio::runtime::Builder::new_current_thread();
            let runtime = { runtime }.build().unwrap();
            let done = runtime.block_on(crate::until_given_up(flag, done));
            assert_eq!(done.is_err(), is_given_up);
            assert_eq!(mode(), then);
        }
    }

    #[test]
    fn a_list_that_cannot_be_kept_lets_in_nobody_it_kept_out() {
        for (list, mode, left) in [
            // (The mode's bits for the group are the mask.)
            (list(&[(1, 4)], 0, 4, 0), 0o640, 0o600),
            (list(&[(1, 4)], 4, 4, 0), 0o640, 0o640),
            (list(&[(1, 0)], 4, 4, 4), 0o644, 0o600),
            (list(&[(1, 7)], 6, 4, 4), 0o644, 0o644),
            (list(&[(1, 7)], 0, 7, 4), 0o674, 0o600),
        ] {
            assert_eq!(list.without(mode), left, "{mode:o}");
        }
        let cut = list(&[(1, 4)], 4, 4, 0).of_another_group();
        assert_eq!(cut.0, list(&[(1, 4)], 0, 4, 0).0);
        assert_eq!(cut.bits(), 0o40);
        let raw = cut.raw();
        assert_eq!(AccessList::parse(&raw).unwrap().0, cut.0);
        assert!(AccessList::parse(&raw[..raw.len() - 1]).is_none());
        assert!(AccessList::parse(b"").is_none());
    }

    /// While it is set a list lets in nobody but the owner, and the mode as asked
    /// makes it what it is to be, with a mask and without.
    #[test]
    fn a_list_is_shut_until_the_mode_is_set() {
        let plain = |group, others| {
            let nobody = u32::MAX;
            AccessList(vec![
                (1, 6, nobody),
                (4, group, nobody),
                (0x20, others, nobody),
            ])
        };
        let named = list(&[(1, 7)], 4, 5, 4);
        assert_eq!(
            AccessList(named.0.clone()).shut().0,
            list(&[(1, 7)], 4, 0, 0).0
        );
        assert_eq!(plain(4, 4).shut().0, plain(0, 0).0);
        for list in [
            list(&[(1, 7)], 4, 5, 4),
            list(&[(1, 0)], 4, 4, 0),
            plain(4, 0),
        ] {
            let dir = tmpfs_tempdir().unwrap_or_else(|| TempDir::new().unwrap());
            if !stores_lists(dir.path()) {
                return;
            }
            let path = dir.path().join("it");
            std::fs::write(&path, b"x").unwrap();
            let mode = 0o600 | list.bits();
            let raw = list.raw();
            let patch = MetaPatch {
                set_xattrs: BTreeMap::from([(ACL_ACCESS_XATTR.to_string(), raw.clone())]),
                ..MetaPatch::default().with_mode(mode)
            };
            set_meta(&vp(&dir, "it"), &patch).unwrap();
            // (The kernel keeps one that says no more than a mode as that.)
            let kept = list.of(AccessList::MASK).map(|_| raw);
            assert_eq!(get_xattr_raw(&path, ACL_ACCESS_XATTR).unwrap(), kept);
            assert_eq!(mode_and_group(&path).0, mode);
        }
    }

    /// What is not known to have no list is closed to all but its owner.
    #[test]
    fn a_list_that_cannot_be_read_is_not_taken_for_none() {
        assert_eq!(or_unknown(Ok(None)), None);
        assert_eq!(or_unknown(Err(Errno::IO)), Some(Vec::new()));
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("it");
        std::fs::write(&path, b"x").unwrap();
        let mut patch = MetaPatch::default().with_mode(0o644);
        let unknown = (ACL_ACCESS_XATTR.to_string(), Vec::new());
        patch.set_xattrs.extend([unknown]);
        set_meta(&vp(&dir, "it"), &patch).unwrap();
        assert_eq!(mode_and_group(&path).0, 0o600);
    }

    #[test]
    fn a_drive_without_setuid_gets_the_rest_of_the_mode() {
        use duet_types::{ErrorKind, VfsError};
        let refusing = |refused: u32, kind| {
            move |mode: u32| match mode & refused {
                0 => Ok(()),
                _ => Err(Box::new(VfsError::new(kind, "no"))),
            }
        };
        let no = ErrorKind::Permission;
        assert!(chmod_or_less(0o4755, refusing(0o7000, no)).is_ok());
        assert!(chmod_or_less(0o4755, refusing(0o7777, no)).is_err());
        assert!(chmod_or_less(0o755, refusing(0o777, no)).is_err());
        assert!(chmod_or_less(0o4755, refusing(0o7000, ErrorKind::Fatal)).is_err());
    }

    /// `false`, and a word about it, where access lists cannot be stored.
    fn stores_lists(dir: &Path) -> bool {
        let probe = dir.join(".acl-probe");
        std::fs::write(&probe, b"").unwrap();
        let raw = list(&[(1, 4)], 4, 4, 0).raw();
        let set = fs::lsetxattr(&probe, ACL_ACCESS_XATTR, &raw, XattrFlags::empty());
        std::fs::remove_file(&probe).unwrap();
        assert!(set.is_ok() || !xattrs_required(), "{set:?}");
        if set.is_err() {
            eprintln!("skipping: no access lists in {}", dir.display());
        }
        set.is_ok()
    }

    #[test]
    fn a_list_goes_on_without_the_rights_of_a_group_that_cannot_be_kept() {
        let dir = tmpfs_tempdir().unwrap_or_else(|| TempDir::new().unwrap());
        if !stores_lists(dir.path()) || rustix::process::getuid().is_root() {
            return;
        }
        let path = dir.path().join("it");
        std::fs::write(&path, b"x").unwrap();
        let patch = MetaPatch {
            gid: Some(0),
            set_xattrs: BTreeMap::from([(
                ACL_ACCESS_XATTR.to_string(),
                list(&[(1, 4)], 4, 4, 0).raw(),
            )]),
            ..MetaPatch::default().with_mode(0o640)
        };
        set_meta(&vp(&dir, "it"), &patch).unwrap();
        let now = get_xattr_raw(&path, ACL_ACCESS_XATTR).unwrap().unwrap();
        assert_eq!(now, list(&[(1, 4)], 0, 4, 0).raw());
        assert_eq!(mode_and_group(&path).0, 0o640);
    }

    /// A folder can give what is made in it a list that lets somebody in.
    #[test]
    fn a_list_got_from_the_folder_is_taken_away_if_asked() {
        let dir = tmpfs_tempdir().unwrap_or_else(|| TempDir::new().unwrap());
        if !stores_lists(dir.path()) {
            return;
        }
        let default = list(&[(1, 5)], 5, 5, 0).raw();
        let of_folder = "system.posix_acl_default";
        fs::lsetxattr(dir.path(), of_folder, &default, XattrFlags::empty()).unwrap();
        let path = dir.path().join("it");
        std::fs::write(&path, b"x").unwrap();
        assert!(get_xattr_raw(&path, ACL_ACCESS_XATTR).unwrap().is_some());
        let mut patch = MetaPatch::default().with_mode(0o640);
        set_meta(&vp(&dir, "it"), &patch).unwrap();
        assert!(get_xattr_raw(&path, ACL_ACCESS_XATTR).unwrap().is_some());
        patch.remove_xattrs.push(ACL_ACCESS_XATTR.to_string());
        set_meta(&vp(&dir, "it"), &patch).unwrap();
        assert_eq!(get_xattr_raw(&path, ACL_ACCESS_XATTR).unwrap(), None);
        assert_eq!(mode_and_group(&path).0, 0o640);
    }

    thread_local! {
        /// What setting and taking away the access list of an entry answer instead,
        /// on this thread ([`list_faults`]).
        static LIST_FAULTS: std::cell::Cell<Option<(Errno, Errno)>> =
            const { std::cell::Cell::new(None) };
    }

    /// For [`Entry`]: the errors to answer a call about the access list `name` with.
    pub(super) fn list_faults(name: &str) -> Option<(Errno, Errno)> {
        let faults = LIST_FAULTS.with(std::cell::Cell::get);
        faults.filter(|_| name == ACL_ACCESS_XATTR)
    }

    /// Found by the audit: the source's list could not be set (`EINVAL`, a container
    /// that does not know whom it names), and taking away the one the copy got from its
    /// folder failed as well (`EIO`). That went unsaid, and the mode as asked gave the
    /// folder's list its mask back: whom the folder names could read a copy that the
    /// source kept them out of, and the job ended clean. Now the change fails, and the
    /// copy stays closed.
    #[test]
    fn a_list_got_from_the_folder_that_cannot_be_taken_away_fails_the_change() {
        let dir = tmpfs_tempdir().unwrap_or_else(|| TempDir::new().unwrap());
        if !stores_lists(dir.path()) {
            return;
        }
        // The folder lets user 1 read what is made in it.
        let default = list(&[(1, 5)], 5, 5, 0).raw();
        let of_folder = "system.posix_acl_default";
        fs::lsetxattr(dir.path(), of_folder, &default, XattrFlags::empty()).unwrap();
        let path = dir.path().join("it");
        std::fs::write(&path, b"x").unwrap();
        assert!(get_xattr_raw(&path, ACL_ACCESS_XATTR).unwrap().is_some());
        // The source lets user 2 in, and user 1 not.
        let patch = MetaPatch {
            set_xattrs: BTreeMap::from([(
                ACL_ACCESS_XATTR.to_string(),
                list(&[(2, 4)], 4, 4, 0).raw(),
            )]),
            ..MetaPatch::default().with_mode(0o640)
        };
        LIST_FAULTS.with(|faults| faults.set(Some((Errno::INVAL, Errno::IO))));
        let done = set_meta(&vp(&dir, "it"), &patch);
        LIST_FAULTS.with(|faults| faults.set(None));
        let now = get_xattr_raw(&path, ACL_ACCESS_XATTR).unwrap();
        assert!(done.is_err(), "it went through, with {now:?}");
        // Still as closed as it was made: the folder's list has no mask to let user 1 in.
        assert_eq!(mode_and_group(&path).0 & 0o077, 0, "{now:?}");
    }

    /// The read-only case again, with an ACL whose owner entry is `r--`
    /// as well: the ACL rewrites the owner bits when it is set, so it has
    /// to land after the `user.` xattr, not in name order before it.
    #[test]
    fn a_read_only_acl_does_not_lock_out_the_user_xattrs() {
        let Some(dir) = tmpfs_tempdir() else {
            assert!(
                !xattrs_required(),
                "DUET_REQUIRE_XATTRS=1 but /dev/shm is not a tmpfs"
            );
            eprintln!("skipping a_read_only_acl_does_not_lock_out_the_user_xattrs: no tmpfs");
            return;
        };
        if skip_without_user_xattrs(
            dir.path(),
            "a_read_only_acl_does_not_lock_out_the_user_xattrs",
        ) {
            return;
        }
        std::fs::write(dir.path().join("f"), b"x").unwrap();
        let target = vp(&dir, "f");
        let path = local_path(&target).unwrap();
        let acl = named_user_acl(rustix::process::getuid().as_raw(), 4);
        let result = set_meta(
            &target,
            &MetaPatch {
                mode: Some(0o440),
                set_xattrs: BTreeMap::from([
                    (ACL_ACCESS_XATTR.to_string(), acl.clone()),
                    ("user.duet.test".to_string(), b"ro".to_vec()),
                ]),
                ..Default::default()
            },
        );
        result.unwrap();
        if get_xattr_raw(&path, ACL_ACCESS_XATTR).unwrap().is_none() && !xattrs_required() {
            eprintln!(
                "skipping a_read_only_acl_does_not_lock_out_the_user_xattrs: tmpfs here stores \
                 no POSIX ACLs"
            );
            return;
        }
        assert_eq!(
            get_xattr_raw(&path, ACL_ACCESS_XATTR).unwrap().as_deref(),
            Some(acl.as_slice())
        );
        assert_eq!(
            get_xattr_raw(&path, "user.duet.test").unwrap().as_deref(),
            Some(b"ro".as_slice())
        );
        assert_eq!(fs::stat(&path).unwrap().st_mode & 0o7777, 0o440);
    }

    /// FR-OPS-05 / T-5.1.6: an access ACL survives the path a copy takes --
    /// read the source with [`enrich`], hand its xattrs to [`set_meta`] on
    /// the destination (`planner::metadata_to_patch` does exactly this),
    /// and read the destination back. Unlike the test this replaces, every
    /// outcome but "byte-identical ACL on the destination" fails: the ACL
    /// is non-trivial, so the kernel cannot fold it away, and an
    /// `EOPNOTSUPP` only skips when `DUET_REQUIRE_XATTRS` is unset.
    #[test]
    fn acl_survives_enrich_then_set_meta_on_tmpfs() {
        let Some(dir) = tmpfs_tempdir() else {
            assert!(
                !xattrs_required(),
                "DUET_REQUIRE_XATTRS=1 but /dev/shm is not a tmpfs"
            );
            eprintln!("skipping acl_survives_enrich_then_set_meta_on_tmpfs: no tmpfs at /dev/shm");
            return;
        };
        std::fs::write(dir.path().join("src"), b"x").unwrap();
        std::fs::write(dir.path().join("dst"), b"x").unwrap();
        let src = local_path(&vp(&dir, "src")).unwrap();
        let acl = named_user_acl(rustix::process::getuid().as_raw(), 6);

        match fs::lsetxattr(&src, ACL_ACCESS_XATTR, &acl, XattrFlags::empty()) {
            Ok(()) => {}
            Err(Errno::NOTSUP) if !xattrs_required() => {
                eprintln!(
                    "skipping acl_survives_enrich_then_set_meta_on_tmpfs: this kernel's tmpfs \
                     has no POSIX ACL support (CONFIG_TMPFS_POSIX_ACL); set DUET_REQUIRE_XATTRS=1 \
                     to make this a failure"
                );
                return;
            }
            Err(e) => panic!("setting a valid access ACL on tmpfs failed: {e}"),
        }

        let mut src_md = Metadata::minimal(duet_types::EntryKind::File);
        enrich(&mut src_md, &src, ListFields::all());
        assert_eq!(
            src_md.acl.as_deref(),
            Some(acl.as_slice()),
            "enrich must report the ACL exactly as set"
        );
        let src_mode = fs::stat(&src).unwrap().st_mode & 0o7777;

        let patch = MetaPatch {
            mode: Some(src_mode),
            set_xattrs: src_md.xattrs.clone().unwrap_or_default(),
            ..Default::default()
        };
        assert!(
            patch.set_xattrs.contains_key(ACL_ACCESS_XATTR),
            "listxattr must include the ACL, or a copy never carries it: {:?}",
            patch.set_xattrs.keys()
        );
        set_meta(&vp(&dir, "dst"), &patch).unwrap();

        let dst = local_path(&vp(&dir, "dst")).unwrap();
        let mut dst_md = Metadata::minimal(duet_types::EntryKind::File);
        enrich(&mut dst_md, &dst, ListFields::all());
        assert_eq!(
            dst_md.acl, src_md.acl,
            "the destination's ACL must be byte-identical to the source's"
        );
        assert_eq!(fs::stat(&dst).unwrap().st_mode & 0o7777, src_mode);
    }

    /// FR-OPS-05: "label present on the source => the same label on the
    /// destination". Setting `security.selinux` needs `CAP_SYS_ADMIN`
    /// unless an SELinux policy allows the relabel, so this test cannot
    /// plant a label; it checks whatever the system gave a fresh file. On
    /// a machine without SELinux the source has no label, the implication
    /// holds vacuously and the test says so; on an SELinux machine it
    /// fails if the label is not carried.
    #[test]
    fn selinux_label_on_the_source_is_carried_to_the_destination() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("src"), b"x").unwrap();
        std::fs::write(dir.path().join("dst"), b"x").unwrap();
        let src = local_path(&vp(&dir, "src")).unwrap();
        let mut src_md = Metadata::minimal(duet_types::EntryKind::File);
        enrich(&mut src_md, &src, ListFields::all());
        let Some(label) = src_md.selinux_label.clone() else {
            eprintln!(
                "selinux_label_on_the_source_is_carried_to_the_destination: the source has no \
                 {SELINUX_XATTR} label (no SELinux here); nothing to carry"
            );
            return;
        };

        set_meta(
            &vp(&dir, "dst"),
            &MetaPatch {
                set_xattrs: src_md.xattrs.clone().unwrap_or_default(),
                ..Default::default()
            },
        )
        .unwrap();
        let mut dst_md = Metadata::minimal(duet_types::EntryKind::File);
        enrich(
            &mut dst_md,
            &local_path(&vp(&dir, "dst")).unwrap(),
            ListFields::SELINUX,
        );
        assert_eq!(dst_md.selinux_label, Some(label));
    }
}
