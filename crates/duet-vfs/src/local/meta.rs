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
//! # Apply order (corrected by T-5.1.6)
//!
//! Per design.md §9.3, verbatim: mode, then xattrs (ACL/SELinux included),
//! then timestamps, then ownership *last*. Two independent reasons drive
//! this order, not just one:
//! - Timestamps come after xattrs because setting xattrs perturbs `ctime`,
//!   and (within timestamps vs. xattrs) applying whatever the caller
//!   explicitly asked for last means it's the value that actually sticks,
//!   not something the kernel bumped back up afterward.
//! - Ownership comes after *everything*, including timestamps, because
//!   `chown(2)` clears a file's setuid/setgid mode bits as a security
//!   measure when the caller lacks `CAP_FSETID` — applying it any earlier
//!   (this module's own behaviour before T-5.1.6) would silently lose a
//!   setuid/setgid bit `chmod` had just set, for any caller in that
//!   position. See [`set_meta`]'s own doc comment for the full
//!   explanation.
//!
//! Two refinements keep a read-only source copyable (the kernel refuses
//! `user.` xattrs on a file its owner cannot write): when the patch
//! carries xattrs, the mode is applied with the owner-write bit first and
//! exactly as asked once the xattrs are in, and the POSIX ACL xattrs are
//! applied after the others, because setting an ACL rewrites the mode's
//! permission bits too.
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

/// `S_IWUSR`: see step 1 of [`set_meta`].
const OWNER_WRITE: u32 = 0o200;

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
        md.acl = get_xattr_raw(path, ACL_ACCESS_XATTR).ok().flatten();
    }
    if fields.contains(ListFields::SELINUX) {
        md.selinux_label = get_xattr_raw(path, SELINUX_XATTR)
            .ok()
            .flatten()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .map(|s| s.trim_end_matches('\0').to_string());
    }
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

/// `FileSystem::set_meta`'s implementation. See module doc comment for the
/// apply order and the "degrade on unsupported field" contract.
///
/// # Apply order (fixed by T-5.1.6)
///
/// design.md §9.3, verbatim: "mode, then xattrs..., POSIX ACLs, SELinux
/// label, then timestamps *last*..., then ownership if privileged."
/// Ownership genuinely has to be the very last step, not merely "somewhere
/// after mode" -- `chown(2)` on Linux clears a file's setuid/setgid bits as
/// a security measure whenever the caller lacks `CAP_FSETID` (a
/// non-privileged process always lacks it, so its `chown` clears these
/// bits unconditionally -- confirmed directly while building this fix's
/// test coverage; a privileged process normally holds it, so its `chown`
/// leaves them alone). Applying `chown` *before* `chmod` (this function's
/// behaviour before T-5.1.6) would silently lose a setuid/setgid bit
/// `chmod` had just set, for any caller in the "lacks `CAP_FSETID`"
/// position -- exactly the kind of "tricky file" T-5.1.6's own AC
/// (byte-identical `stat` comparison for a corpus of tricky files) exists
/// to catch.
/// `chmod` of the entry `at` names. Linux has no `lchmod`, so by path a
/// symlink there is followed. Beneath a root (a job's change, which never
/// aims a mode at a link) the entry is opened `O_PATH | O_NOFOLLOW` first,
/// a link refused, and the mode set on what was opened, through
/// `/proc/self/fd`: a link swapped in at the last moment cannot pass the
/// change on to the file it points at.
fn chmod_entry(at: &super::beneath::Loc, p: &VPath, mode: u32) -> Result<()> {
    let mode = RustixMode::from_raw_mode(mode);
    if !at.is_beneath() {
        return fs::chmodat(at.dirfd(), at.name(), mode, AtFlags::empty())
            .map_err(|e| rustix_err("chmodat", p, e));
    }
    use std::os::fd::AsRawFd;
    let fd = fs::openat(
        at.dirfd(),
        at.name(),
        fs::OFlags::PATH | fs::OFlags::NOFOLLOW | fs::OFlags::CLOEXEC,
        RustixMode::empty(),
    )
    .map_err(|e| rustix_err("openat(O_PATH)", p, e))?;
    let st = fs::fstat(&fd).map_err(|e| rustix_err("fstat", p, e))?;
    if fs::FileType::from_raw_mode(st.st_mode) == fs::FileType::Symlink {
        return Err(super::beneath::refused_symlink(p));
    }
    let proc = format!("/proc/self/fd/{}", fd.as_raw_fd());
    fs::chmodat(fs::CWD, proc.as_str(), mode, AtFlags::empty())
        .map_err(|e| rustix_err("chmod", p, e))
}

#[cfg(test)]
pub fn set_meta(p: &VPath, m: &duet_types::MetaPatch) -> Result<()> {
    set_meta_at(&super::beneath::Loc::by_path(p)?, p, m)
}

/// [`set_meta`] of `p` acted on where `at` says (by path, or beneath a
/// job's root: `local::beneath`). The extended attributes, which the
/// kernel only sets by path, go through [`super::beneath::Loc::path`].
pub fn set_meta_at(at: &super::beneath::Loc, p: &VPath, m: &duet_types::MetaPatch) -> Result<()> {
    guard::assert_not_ui_thread();
    let path = at.path();
    let mut warnings: Vec<String> = Vec::new();

    // 1. Mode. Linux has no `lchmod`; `chmodat` always follows a symlink
    // in the last component (AtFlags::SYMLINK_NOFOLLOW is rejected with
    // ENOTSUP for chmod specifically -- there is no such thing as
    // permission bits on a symlink itself on Linux).
    //
    // When the patch also carries xattrs, the mode is applied with the
    // owner-write bit added and then again exactly as asked once the
    // xattrs are in (step 2b). The kernel refuses `setxattr`/`removexattr`
    // in the `user.` namespace on a file its owner cannot write (`EACCES`),
    // so a read-only mode applied first made step 2 fail for every
    // read-only source carrying a user xattr; and setting a POSIX ACL
    // rewrites the mode's permission bits (and can drop setgid), so the
    // mode asked for is only certain if it goes on after the ACL. A crash
    // in between leaves the owner able to write a file the source did not
    // let it write -- one of the mixed states the `SetMeta` crash row
    // allows, put right when the patch is applied again.
    let has_xattr_work = !m.set_xattrs.is_empty() || !m.remove_xattrs.is_empty();
    let reapplied_mode = m.mode.filter(|_| has_xattr_work);
    if let Some(mode_bits) = m.mode {
        let first = if reapplied_mode.is_some() {
            mode_bits | OWNER_WRITE
        } else {
            mode_bits
        };
        chmod_entry(at, p, first)?;
    }
    // T-10.2.1 crash point: mode applied, nothing after it yet.
    crate::failpoint::hit("vfs.set_meta.phase_done", 1);

    // 2. Xattrs -- ACL/SELinux included, via whatever name the caller put
    // in `set_xattrs`/`remove_xattrs` (see module doc comment). POSIX ACLs
    // go last: setting one rewrites the mode's owner bits from its owner
    // entry, which can take away the owner-write step 1 kept for the
    // `user.` xattrs.
    for acl_pass in [false, true] {
        for (name, value) in m
            .set_xattrs
            .iter()
            .filter(|(n, _)| is_posix_acl(n) == acl_pass)
        {
            if let Err(e) = fs::lsetxattr(&path, name.as_str(), value, XattrFlags::empty()) {
                if e == Errno::NOTSUP || e == Errno::PERM {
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
            if let Err(e) = fs::lremovexattr(&path, name.as_str()) {
                if e == Errno::NODATA {
                    continue; // Already absent -- removal is a no-op, not an error.
                }
                if e == Errno::NOTSUP {
                    warnings.push(format!(
                        "xattr {name:?} removal unsupported on this filesystem: {e}"
                    ));
                    continue;
                }
                return Err(rustix_err("lremovexattr", p, e));
            }
        }
    }

    // 2b. The mode exactly as asked (see step 1).
    if let Some(mode_bits) = reapplied_mode {
        chmod_entry(at, p, mode_bits)?;
    }

    // T-10.2.1 crash point: mode and xattrs applied, timestamps not yet.
    crate::failpoint::hit("vfs.set_meta.phase_done", 2);

    // 3. Timestamps (see module doc comment for why these come before
    // ownership but after everything else above).
    if m.modified.is_some() || m.accessed.is_some() {
        let times = Timestamps {
            last_access: m.accessed.map(to_timespec).unwrap_or_else(omit_timespec),
            last_modification: m.modified.map(to_timespec).unwrap_or_else(omit_timespec),
        };
        fs::utimensat(at.dirfd(), at.name(), &times, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| rustix_err("utimensat", p, e))?;
    }

    // T-10.2.1 crash point: everything but ownership applied.
    crate::failpoint::hit("vfs.set_meta.phase_done", 3);

    // 4. Ownership, genuinely last (see this function's own doc comment).
    // Degrades on `EPERM`/`ROFS` rather than hard-failing the whole call --
    // an unprivileged process attempting to `chown` to an arbitrary uid/gid
    // (e.g. a plain copy preserving the source's original owner) is the
    // common case now that T-5.1.6 wires this into every copy/move, not an
    // exceptional one; design.md's own "ownership if privileged" already
    // frames this as attempt-and-degrade, not attempt-and-fail.
    if m.uid.is_some() || m.gid.is_some() {
        let uid = m.uid.map(Uid::from_raw);
        let gid = m.gid.map(Gid::from_raw);
        if let Err(e) = fs::chownat(at.dirfd(), at.name(), uid, gid, AtFlags::SYMLINK_NOFOLLOW) {
            if e == Errno::PERM || e == Errno::ROFS {
                warnings.push(format!(
                    "ownership could not be set (not privileged, or a read-only \
                     filesystem): {e}"
                ));
            } else {
                return Err(rustix_err("chownat", p, e));
            }
        }
    }

    for w in &warnings {
        // See module doc comment: no logging dependency yet, this is the
        // documented interim sink for "recorded warning, not a hard
        // error."
        eprintln!("duet-vfs local::meta::set_meta: {w}");
    }
    Ok(())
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
