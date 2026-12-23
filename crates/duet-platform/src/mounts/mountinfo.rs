// SPDX-License-Identifier: MIT
//! `/proc/self/mountinfo`: parsing, the "is this worth showing?" filter, and
//! a change watcher that waits on `POLLPRI` instead of polling.
//!
//! Format (proc(5)), one mount per line, space separated:
//!
//! ```text
//! 36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 - ext3 /dev/root rw,errors=continue
//! (1)(2)(3)   (4)   (5)      (6)      (7)   (8) (9)     (10)        (11)
//! ```
//!
//! (7) is zero or more optional fields closed by the `-` separator (8).
//! The kernel escapes space, tab, newline and backslash in paths as `\ooo`
//! octal, so a field never contains a raw space. Mount points are chosen by
//! whoever mounts (an unprivileged FUSE mount names its own), so the parser
//! treats every line as untrusted: a malformed line is skipped, never a
//! panic, and paths stay bytes (`OsString`) rather than being forced
//! through UTF-8.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use futures_util::FutureExt;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

/// Largest mountinfo read. A host with tens of thousands of container
/// mounts is a few MiB; anything past this is not a mount table.
const MAX_MOUNTINFO_BYTES: u64 = 64 * 1024 * 1024;

/// One line of mountinfo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// (1) Unique id of the mount (may be reused after unmount).
    pub mount_id: u32,
    /// (2) Id of the parent mount.
    pub parent_id: u32,
    /// (3) `st_dev` major of files on this filesystem.
    pub dev_major: u32,
    /// (3) `st_dev` minor.
    pub dev_minor: u32,
    /// (4) Directory within the filesystem that forms the root of this
    /// mount: `/` normally, a subdirectory for bind mounts, the subvolume
    /// path for btrfs subvolume mounts.
    pub root: PathBuf,
    /// (5) Mount point, relative to the process's root.
    pub mount_point: PathBuf,
    /// (6) Per-mount options (`rw`, `nosuid`, ...).
    pub mount_options: String,
    /// (7) Optional `tag[:value]` fields (`shared:1`, `master:2`, ...).
    pub optional_fields: Vec<String>,
    /// (9) Filesystem type, `type[.subtype]` (`ext4`, `fuse.sshfs`).
    pub fs_type: String,
    /// (10) Filesystem-specific source (`/dev/sda1`, `host:/export`,
    /// `none`).
    pub source: OsString,
    /// (11) Per-superblock options.
    pub super_options: String,
}

impl MountEntry {
    /// The mount is read-only (per-mount `ro`).
    pub fn is_read_only(&self) -> bool {
        self.mount_options.split(',').any(|o| o == "ro")
    }
}

/// Parse a whole mountinfo file. Lines that do not have the shape of a
/// mountinfo line are skipped (and logged at debug level): the table is
/// best-effort, and one odd line must not hide every other mount.
pub fn parse_mountinfo(data: &[u8]) -> Vec<MountEntry> {
    data.split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            let parsed = parse_line(line);
            if parsed.is_none() {
                tracing::debug!(
                    line = ?String::from_utf8_lossy(line),
                    "skipping malformed mountinfo line"
                );
            }
            parsed
        })
        .collect()
}

fn parse_line(line: &[u8]) -> Option<MountEntry> {
    let mut fields = line.split(|&b| b == b' ');
    let mount_id = parse_u32(fields.next()?)?;
    let parent_id = parse_u32(fields.next()?)?;
    let (dev_major, dev_minor) = {
        let dev = fields.next()?;
        let colon = dev.iter().position(|&b| b == b':')?;
        (parse_u32(&dev[..colon])?, parse_u32(&dev[colon + 1..])?)
    };
    let root = PathBuf::from(OsString::from_vec(unescape(fields.next()?)));
    let mount_point = PathBuf::from(OsString::from_vec(unescape(fields.next()?)));
    let mount_options = text_field(fields.next()?);
    let mut optional_fields = Vec::new();
    loop {
        let field = fields.next()?;
        if field == b"-" {
            break;
        }
        optional_fields.push(text_field(field));
    }
    let fs_type = text_field(fields.next()?);
    let source = OsString::from_vec(unescape(fields.next()?));
    // (11) is always present on current kernels; tolerate its absence.
    let super_options = match fields.next() {
        Some(f) => text_field(f),
        None => String::new(),
    };
    if fields.next().is_some() || fs_type.is_empty() || !mount_point.is_absolute() {
        return None;
    }
    Some(MountEntry {
        mount_id,
        parent_id,
        dev_major,
        dev_minor,
        root,
        mount_point,
        mount_options,
        optional_fields,
        fs_type,
        source,
        super_options,
    })
}

fn parse_u32(field: &[u8]) -> Option<u32> {
    if field.is_empty() || !field.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(field).ok()?.parse().ok()
}

/// Option and type fields as text. They are not paths, so a non-UTF-8 byte
/// (a FUSE subtype or a `subvol=` option naming a non-UTF-8 directory) is
/// replaced rather than costing the whole line.
fn text_field(field: &[u8]) -> String {
    String::from_utf8_lossy(&unescape(field)).into_owned()
}

/// Undo the kernel's `\ooo` octal escaping. Only a backslash followed by
/// exactly three octal digits whose value fits a byte is an escape; any
/// other backslash is kept literally.
pub fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        if field[i] == b'\\'
            && let Some(digits) = field.get(i + 1..i + 4)
            && digits.iter().all(|d| (b'0'..=b'7').contains(d))
        {
            let value = digits
                .iter()
                .fold(0u32, |acc, d| acc * 8 + u32::from(d - b'0'));
            if let Ok(byte) = u8::try_from(value) {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(field[i]);
        i += 1;
    }
    out
}

/// Filesystem types that are kernel plumbing, not storage a user browses.
/// `tmpfs` is here too: `/run`, `/dev/shm` and `/run/user/$UID` are noise in
/// a drive list, and `/tmp` is reachable as a directory anyway.
const PSEUDO_FS_TYPES: &[&str] = &[
    "autofs",
    "binfmt_misc",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devpts",
    "devtmpfs",
    "efivarfs",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nfsd",
    "nsfs",
    "proc",
    "pstore",
    "ramfs",
    "rootfs",
    "rpc_pipefs",
    "securityfs",
    "selinuxfs",
    "squashfs",
    "sysfs",
    "tmpfs",
    "tracefs",
    // FUSE helpers that are not user storage. `gvfsd-fuse` is the GVFS
    // root, whose *children* are the mounts (see `gvfs.rs`).
    "fuse.gvfsd-fuse",
    "fuse.portal",
    "fuse.lxcfs",
    "fuse.snapfuse",
];

/// Mount-point subtrees that never hold user-facing volumes, even when the
/// filesystem type is a real one (container layers, snap packages, the
/// system's own plumbing).
const HIDDEN_PREFIXES: &[&str] = &[
    "/proc",
    "/sys",
    "/dev",
    "/run",
    "/snap",
    "/var/lib/docker",
    "/var/lib/containers",
    "/var/lib/kubelet",
    "/var/lib/snapd",
];

/// Subtrees of [`HIDDEN_PREFIXES`] that *are* user-facing: udisks mounts
/// removable media under `/run/media/$USER`.
const VISIBLE_UNDER_HIDDEN: &[&str] = &["/run/media"];

/// Network filesystems (kernel clients and the common FUSE ones).
const NETWORK_FS_TYPES: &[&str] = &[
    "9p",
    "afs",
    "ceph",
    "cifs",
    "davfs",
    "fuse.davfs",
    "fuse.glusterfs",
    "fuse.rclone",
    "fuse.s3fs",
    "fuse.sshfs",
    "glusterfs",
    "ncpfs",
    "nfs",
    "nfs4",
    "smb3",
    "smbfs",
];

/// Whether `fs_type` is a network filesystem.
pub fn is_network_fs(fs_type: &str) -> bool {
    NETWORK_FS_TYPES.contains(&fs_type)
}

/// Whether `fs_type` is a FUSE filesystem (`fuse`, `fuseblk`, `fuse.*`).
pub fn is_fuse_fs(fs_type: &str) -> bool {
    fs_type == "fuse" || fs_type == "fuseblk" || fs_type.starts_with("fuse.")
}

/// Whether a mount belongs in a drive list: not a pseudo filesystem, not
/// under a system subtree, not an AppImage's private `/tmp/.mount_*`.
/// `overlay` only counts as the root filesystem (a container's `/`);
/// elsewhere it is a container layer.
pub fn is_user_visible(entry: &MountEntry) -> bool {
    let fs = entry.fs_type.as_str();
    if PSEUDO_FS_TYPES.contains(&fs) {
        return false;
    }
    let mp = entry.mount_point.as_path();
    if fs == "overlay" && mp != Path::new("/") {
        return false;
    }
    let hidden = HIDDEN_PREFIXES.iter().any(|p| mp.starts_with(p))
        && !VISIBLE_UNDER_HIDDEN.iter().any(|p| mp.starts_with(p));
    if hidden {
        return false;
    }
    let appimage = mp.parent() == Some(Path::new("/tmp"))
        && mp
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(b".mount_"));
    !appimage
}

/// The visible mounts of a table, with over-mounted entries dropped: when
/// two entries share a mount point, only the later (top) one is reachable.
pub fn visible_mounts(entries: &[MountEntry]) -> Vec<MountEntry> {
    let mut out: Vec<MountEntry> = Vec::new();
    for entry in entries.iter().filter(|e| is_user_visible(e)) {
        out.retain(|e| e.mount_point != entry.mount_point);
        out.push(entry.clone());
    }
    out
}

/// Read and parse a mountinfo file. Blocking; call from `spawn_blocking`.
pub fn read_mountinfo(path: &Path) -> io::Result<Vec<MountEntry>> {
    let mut data = Vec::new();
    File::open(path)?
        .take(MAX_MOUNTINFO_BYTES)
        .read_to_end(&mut data)?;
    if data.len() as u64 >= MAX_MOUNTINFO_BYTES {
        tracing::warn!(
            path = %path.display(),
            "mountinfo larger than {MAX_MOUNTINFO_BYTES} bytes; the tail is ignored"
        );
    }
    Ok(parse_mountinfo(&data))
}

/// Waits for changes to a mountinfo file.
///
/// The kernel flags `/proc/<pid>/mountinfo` with `POLLPRI | POLLERR` when
/// the mount namespace's table changes (proc(5)). The watcher keeps one
/// descriptor registered with the Tokio reactor for `PRIORITY` readiness, so
/// waiting costs nothing and no timer runs. A path that cannot be polled
/// that way (a regular file, as in tests) is read once and never reports a
/// change.
#[derive(Debug)]
pub struct MountinfoWatcher {
    path: PathBuf,
    fd: Option<AsyncFd<File>>,
}

impl MountinfoWatcher {
    /// Open `path` and register it for change notification. Must run inside
    /// a Tokio runtime. Opening a procfs file is the only I/O here; callers
    /// are on the core runtime, never the UI thread.
    pub fn new(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let file = File::open(&path)?;
        // SAFETY: `register_with_interest` needs the descriptor to stay
        // open and to be the one `as_raw_fd` returns for as long as the
        // `AsyncFd` lives. A `std::fs::File` owns its descriptor, never
        // changes it, and is only closed by its own drop -- which happens
        // inside the `AsyncFd`'s drop, after deregistration.
        let registered = unsafe { AsyncFd::register_with_interest(file, Interest::PRIORITY) };
        let fd = match registered {
            Ok(fd) => Some(fd),
            Err(err) => {
                let (_file, err) = err.into_parts();
                tracing::info!(
                    path = %path.display(),
                    %err,
                    "mountinfo is not pollable; mount changes will not be noticed"
                );
                None
            }
        };
        Ok(Self { path, fd })
    }

    /// Whether [`Self::changed`] can ever return.
    pub fn is_pollable(&self) -> bool {
        self.fd.is_some()
    }

    /// The watched path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the current table (on the blocking pool).
    pub async fn read(&self) -> io::Result<Vec<MountEntry>> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || read_mountinfo(&path))
            .await
            .map_err(io::Error::other)?
    }

    /// Wait until the table has changed since the last call (or since
    /// [`Self::new`]). Pending forever when the path is not pollable.
    /// Register first, then [`Self::read`]: a change between the two is
    /// then reported, never lost.
    pub async fn changed(&mut self) -> io::Result<()> {
        let Some(fd) = &self.fd else {
            return std::future::pending().await;
        };
        let mut guard = fd.ready(Interest::PRIORITY).await?;
        // The event is consumed by the poll itself (the kernel records the
        // namespace's event counter at poll time); clear Tokio's cached
        // readiness so the next call waits for the next change.
        guard.clear_ready();
        Ok(())
    }

    /// Forget a change reported since the last [`Self::changed`] without
    /// waiting: the caller is about to [`Self::read`] anyway, which sees it.
    /// Used after a settle delay so a burst costs one read, not two.
    pub fn clear_pending(&mut self) {
        if let Some(fd) = &self.fd
            && let Some(Ok(mut guard)) = fd.ready(Interest::PRIORITY).now_or_never()
        {
            guard.clear_ready();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real Fedora/Arch-style table with the cases the parser has to
    /// get right: btrfs subvolumes (same device, different `root`), a bind
    /// mount of a subdirectory, an escaped space (`\040`), a tab and a
    /// backslash in a mount point, overlay, several optional fields, none,
    /// FUSE and GVFS.
    const FIXTURE: &str = concat!(
        "22 1 0:21 / / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw,ssd,space_cache=v2,subvolid=256,subvol=/@\n",
        "23 22 0:21 /@home /home rw,relatime shared:2 - btrfs /dev/nvme0n1p2 rw,ssd,space_cache=v2,subvolid=257,subvol=/@home\n",
        "24 22 0:5 / /dev rw,nosuid shared:3 - devtmpfs devtmpfs rw,size=4096k\n",
        "25 22 0:22 / /proc rw,nosuid,nodev,noexec,relatime shared:4 - proc proc rw\n",
        "26 22 0:23 / /sys rw,nosuid,nodev,noexec,relatime shared:5 - sysfs sysfs rw\n",
        "27 22 0:24 / /run rw,nosuid,nodev shared:6 - tmpfs tmpfs rw,mode=755\n",
        "28 22 259:1 / /boot/efi rw,relatime shared:7 - vfat /dev/nvme0n1p1 rw,fmask=0022\n",
        "29 23 0:21 /@home/me/shared /srv/shared rw,relatime shared:2 - btrfs /dev/nvme0n1p2 rw,subvol=/@home\n",
        "30 27 8:17 / /run/media/me/My\\040Stick rw,nosuid,nodev,relatime shared:8 - vfat /dev/sdb1 rw,uid=1000\n",
        "31 22 0:40 / /mnt/odd\\011tab\\134back rw,relatime - ext4 /dev/sdc1 rw\n",
        "32 22 0:41 / /var/lib/docker/overlay2/abc/merged rw,relatime - overlay overlay rw,lowerdir=/a,upperdir=/b,workdir=/c\n",
        "33 27 0:42 / /run/user/1000/gvfs rw,nosuid,nodev,relatime shared:9 - fuse.gvfsd-fuse gvfsd-fuse rw,user_id=1000\n",
        "34 22 0:43 / /home/me/remote rw,nosuid,nodev,relatime shared:10 master:3 propagate_from:1 - fuse.sshfs me@host:/srv rw,user_id=1000\n",
        "35 22 0:44 / /mnt/nas rw,relatime shared:11 - nfs4 nas:/export rw,vers=4.2\n",
        "36 22 0:45 / /tmp/.mount_AppXyz ro,nosuid,nodev,relatime - fuse.App.AppImage App.AppImage ro\n",
    );

    #[test]
    fn parses_every_well_formed_line() {
        let entries = parse_mountinfo(FIXTURE.as_bytes());
        assert_eq!(entries.len(), 15);
        let root = &entries[0];
        assert_eq!(root.mount_id, 22);
        assert_eq!(root.parent_id, 1);
        assert_eq!((root.dev_major, root.dev_minor), (0, 21));
        assert_eq!(root.root, Path::new("/"));
        assert_eq!(root.mount_point, Path::new("/"));
        assert_eq!(root.fs_type, "btrfs");
        assert_eq!(root.source, "/dev/nvme0n1p2");
        assert_eq!(root.optional_fields, vec!["shared:1".to_owned()]);
        assert!(root.super_options.contains("subvol=/@"));
        assert!(!root.is_read_only());
    }

    #[test]
    fn btrfs_subvolume_keeps_its_root() {
        let entries = parse_mountinfo(FIXTURE.as_bytes());
        let home = entries.iter().find(|e| e.mount_id == 23).unwrap();
        assert_eq!(home.root, Path::new("/@home"));
        assert_eq!(home.mount_point, Path::new("/home"));
        assert_eq!((home.dev_major, home.dev_minor), (0, 21));
    }

    #[test]
    fn bind_mount_of_a_subdirectory() {
        let entries = parse_mountinfo(FIXTURE.as_bytes());
        let bind = entries.iter().find(|e| e.mount_id == 29).unwrap();
        assert_eq!(bind.root, Path::new("/@home/me/shared"));
        assert_eq!(bind.mount_point, Path::new("/srv/shared"));
    }

    #[test]
    fn escapes_are_decoded() {
        let entries = parse_mountinfo(FIXTURE.as_bytes());
        let stick = entries.iter().find(|e| e.mount_id == 30).unwrap();
        assert_eq!(stick.mount_point, Path::new("/run/media/me/My Stick"));
        let odd = entries.iter().find(|e| e.mount_id == 31).unwrap();
        assert_eq!(odd.mount_point, Path::new("/mnt/odd\ttab\\back"));
    }

    #[test]
    fn several_optional_fields() {
        let entries = parse_mountinfo(FIXTURE.as_bytes());
        let sshfs = entries.iter().find(|e| e.mount_id == 34).unwrap();
        assert_eq!(
            sshfs.optional_fields,
            vec!["shared:10", "master:3", "propagate_from:1"]
        );
        assert_eq!(sshfs.fs_type, "fuse.sshfs");
        assert_eq!(sshfs.source, "me@host:/srv");
        let none = entries.iter().find(|e| e.mount_id == 31).unwrap();
        assert!(none.optional_fields.is_empty());
    }

    #[test]
    fn overlay_parses() {
        let entries = parse_mountinfo(FIXTURE.as_bytes());
        let ov = entries.iter().find(|e| e.mount_id == 32).unwrap();
        assert_eq!(ov.fs_type, "overlay");
        assert!(ov.super_options.contains("lowerdir=/a"));
    }

    #[test]
    fn visibility_filter() {
        let entries = parse_mountinfo(FIXTURE.as_bytes());
        let visible: Vec<_> = visible_mounts(&entries)
            .into_iter()
            .map(|e| e.mount_point)
            .collect();
        let expect: Vec<PathBuf> = [
            "/",
            "/home",
            "/boot/efi",
            "/srv/shared",
            "/run/media/me/My Stick",
            "/mnt/odd\ttab\\back",
            "/home/me/remote",
            "/mnt/nas",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(visible, expect);
    }

    #[test]
    fn overlay_root_is_visible() {
        let line = b"100 99 0:50 / / rw,relatime - overlay overlay rw,lowerdir=/l\n";
        let entries = parse_mountinfo(line);
        assert_eq!(visible_mounts(&entries).len(), 1);
    }

    #[test]
    fn overmounted_mount_point_keeps_the_top() {
        let data = b"40 22 8:1 / /mnt/x rw - ext4 /dev/sda1 rw\n\
                     41 40 8:2 / /mnt/x rw - ext4 /dev/sda2 rw\n";
        let visible = visible_mounts(&parse_mountinfo(data));
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].source, "/dev/sda2");
    }

    #[test]
    fn classification() {
        assert!(is_network_fs("nfs4"));
        assert!(is_network_fs("fuse.sshfs"));
        assert!(!is_network_fs("ext4"));
        assert!(is_fuse_fs("fuse.sshfs"));
        assert!(is_fuse_fs("fuseblk"));
        assert!(!is_fuse_fs("fusectl"));
    }

    #[test]
    fn malformed_lines_are_skipped_not_fatal() {
        let data: &[u8] = b"garbage\n\
            1 2 3 / / rw - ext4 /dev/x rw\n\
            1 2 8:1 / / rw shared:1\n\
            x 2 8:1 / / rw - ext4 /dev/x rw\n\
            1 2 8:1 / relative rw - ext4 /dev/x rw\n\
            1 2 8:1 / / rw - ext4 /dev/x rw extra\n\
            1 2 8:1 / / rw - \n\
            \xff\xfe\n\
            50 22 8:1 / /ok rw - ext4 /dev/sda1 rw\n";
        let entries = parse_mountinfo(data);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].mount_point, Path::new("/ok"));
    }

    #[test]
    fn missing_super_options_tolerated() {
        let entries = parse_mountinfo(b"50 22 8:1 / /ok rw - ext4 /dev/sda1\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].super_options, "");
    }

    #[test]
    fn non_utf8_mount_point_stays_bytes() {
        let entries = parse_mountinfo(b"50 22 8:1 / /mnt/\xe9t\xe9 rw - ext4 /dev/sda1 rw\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].mount_point.as_os_str().as_encoded_bytes(),
            b"/mnt/\xe9t\xe9"
        );
    }

    #[test]
    fn non_utf8_options_keep_the_line() {
        let entries =
            parse_mountinfo(b"50 22 0:21 /@\xe9 /mnt/x rw - fuse.my\xff fs rw,subvol=/@\xe9\n");
        assert_eq!(entries.len(), 1);
        assert!(entries[0].super_options.starts_with("rw,subvol=/@"));
        assert!(entries[0].fs_type.starts_with("fuse.my"));
        assert_eq!(entries[0].root.as_os_str().as_encoded_bytes(), b"/@\xe9");
    }

    #[test]
    fn unescape_edge_cases() {
        assert_eq!(unescape(br"a\040b"), b"a b");
        assert_eq!(unescape(br"\134"), b"\\");
        // Not three octal digits: literal.
        assert_eq!(unescape(br"a\04"), br"a\04");
        assert_eq!(unescape(br"a\089"), br"a\089");
        assert_eq!(unescape(br"\"), br"\");
        // Out of byte range (0o400 = 256): literal.
        assert_eq!(unescape(br"\400"), br"\400");
        assert_eq!(unescape(br"\377"), [0xff]);
    }

    #[test]
    fn read_only_detection() {
        let e = &parse_mountinfo(b"50 22 8:1 / /ro ro,relatime - ext4 /dev/sda1 rw\n")[0];
        assert!(e.is_read_only());
    }

    #[test]
    fn reads_live_proc_self_mountinfo() {
        let entries = read_mountinfo(Path::new("/proc/self/mountinfo")).unwrap();
        assert!(entries.iter().any(|e| e.mount_point == Path::new("/")));
    }
}
