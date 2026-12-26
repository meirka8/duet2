//! `LocalFs` — the `FileSystem` implementation for the real local Linux
//! filesystem. Assembled from the `local::*` submodules, each owning one
//! `T-3.1.x` slice (see their own doc comments for the design rationale).

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, MetaPatch, Metadata, Result, VPath, VfsError};
use futures_core::stream::BoxStream;
use std::sync::Arc;

use rustix::fs::Mode as RustixMode;

use crate::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    Mode, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle, VolumeStats, WriteOpts,
};

use super::beneath::{Loc, Roots};
use super::readdir;
use super::statx;

/// The local Linux filesystem backend. Stateless today (no per-instance
/// configuration yet) — T-3.1.7's per-mount property cache lives in
/// `local::probe` itself (a process-wide cache keyed by `st_dev`, not
/// per-`LocalFs`-instance state, since every `LocalFs` addresses the same
/// real filesystems regardless of how many instances exist).
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalFs;

impl LocalFs {
    /// T-3.1.7: measured (not assumed) properties of the filesystem
    /// containing `dir` -- `st_dev`, rotational/reflink/case-sensitivity
    /// detection, cached per mount. Not part of the `FileSystem` trait
    /// (which has no per-path `caps()` — see `local::probe`'s module doc
    /// comment) — an inherent method on the concrete backend for callers
    /// (a future status-bar "SSD/HDD" indicator, the copy engine's
    /// strategy ladder, ...) that specifically need `LocalFs` detail
    /// beyond the trait's backend-wide `Caps`.
    pub fn probe_fs_properties(&self, dir: &VPath) -> Result<super::FsProps> {
        super::probe::probe(dir)
    }
}

/// `LocalFs` itself: every path by its full path. A confined view with no
/// roots resolves exactly that way.
static UNCONFINED: Confined = Confined {
    roots: Roots::EMPTY,
};

/// What [`FileSystem::confined`] returns for `LocalFs`: the same backend,
/// with every path strictly below one of its roots resolved beneath that
/// root without following a symlink in a folder on the way (see
/// `local::beneath`). `LocalFs` is this view with no roots.
#[derive(Debug, Clone)]
struct Confined {
    roots: Roots,
}

/// Delegates every method to [`UNCONFINED`], the one implementation.
#[async_trait]
impl FileSystem for LocalFs {
    fn scheme(&self) -> &'static str {
        UNCONFINED.scheme()
    }

    fn caps(&self) -> Caps {
        UNCONFINED.caps()
    }

    fn caps_for(&self, p: &VPath) -> Caps {
        UNCONFINED.caps_for(p)
    }

    fn confined(&self, roots: &[crate::ConfineRoot]) -> Option<Arc<dyn FileSystem>> {
        UNCONFINED.confined(roots)
    }

    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        UNCONFINED.read_dir(p, opts)
    }

    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        UNCONFINED.stat(p, follow).await
    }

    async fn stat_fresh(&self, p: &VPath) -> Result<Metadata> {
        UNCONFINED.stat_fresh(p).await
    }

    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        UNCONFINED.volume_stats(p).await
    }

    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        UNCONFINED.open_read(p).await
    }

    async fn open_regular(&self, p: &VPath) -> Result<Option<Box<dyn AsyncReadSeek>>> {
        UNCONFINED.open_regular(p).await
    }

    async fn open_regular_with_metadata(
        &self,
        p: &VPath,
    ) -> Result<Option<(Box<dyn AsyncReadSeek>, Metadata)>> {
        UNCONFINED.open_regular_with_metadata(p).await
    }

    async fn hold_off_writers(&self, p: &VPath) -> Result<crate::Writers> {
        UNCONFINED.hold_off_writers(p).await
    }

    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        UNCONFINED.open_write(p, o).await
    }

    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
        UNCONFINED.create_dir(p, mode).await
    }

    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
        UNCONFINED.remove(p, kind).await
    }

    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
        UNCONFINED.rename(from, to, flags).await
    }

    async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
        UNCONFINED.link(source, dest).await
    }

    async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
        UNCONFINED.symlink(target, link_path).await
    }

    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        UNCONFINED.set_meta(p, m).await
    }

    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        UNCONFINED.watch(p)
    }

    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        UNCONFINED.server_side_copy(from, to, on_progress).await
    }

    async fn sync(&self, p: &VPath) -> Result<()> {
        UNCONFINED.sync(p).await
    }

    async fn sync_published(&self, p: &VPath) -> Result<()> {
        UNCONFINED.sync_published(p).await
    }

    async fn confirm_flushed(&self, p: &VPath) -> Result<()> {
        UNCONFINED.confirm_flushed(p).await
    }

    async fn entry_is_only_a_name(&self, dir: &VPath) -> bool {
        UNCONFINED.entry_is_only_a_name(dir).await
    }

    async fn journal_is_certain(&self, p: &VPath) -> bool {
        UNCONFINED.journal_is_certain(p).await
    }

    async fn drive_of(&self, p: &VPath) -> Result<crate::Drive> {
        UNCONFINED.drive_of(p).await
    }

    async fn mount_inside(&self, folders: &[VPath]) -> Result<Option<(usize, String)>> {
        UNCONFINED.mount_inside(folders).await
    }

    async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
        UNCONFINED.sync_fs(p).await
    }

    async fn flush_drive(&self, p: &VPath) -> Result<()> {
        UNCONFINED.flush_drive(p).await
    }

    async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn SyncHandle>>> {
        UNCONFINED.sync_handle(p).await
    }

    fn sync_handles_supported(&self) -> bool {
        UNCONFINED.sync_handles_supported()
    }

    fn pending_writeback_bytes(&self) -> Option<u64> {
        UNCONFINED.pending_writeback_bytes()
    }

    fn pending_writeback_upper_bound(&self) -> Option<u64> {
        UNCONFINED.pending_writeback_upper_bound()
    }

    async fn device_of(&self, p: &VPath) -> Result<crate::DeviceIdentity> {
        UNCONFINED.device_of(p).await
    }

    async fn entry_identity(&self, p: &VPath) -> Result<crate::EntryIdentity> {
        UNCONFINED.entry_identity(p).await
    }

    async fn numbers_are_lent(&self, p: &VPath) -> bool {
        UNCONFINED.numbers_are_lent(p).await
    }

    async fn file_identity(&self, p: &VPath) -> Result<Option<crate::FileIdentity>> {
        UNCONFINED.file_identity(p).await
    }

    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        UNCONFINED.exchange_replace_supported(p).await
    }

    async fn may_miss_new_names(&self, p: &VPath) -> bool {
        UNCONFINED.may_miss_new_names(p).await
    }
}

impl Confined {
    /// The magic number of the filesystem `p` is on; `None`: not known.
    fn f_type(&self, p: &VPath) -> Option<i64> {
        super::guard::assert_not_ui_thread();
        // Through the same confined open as every other call, and of `p`
        // itself (its parent could be on another filesystem).
        let at = self.roots.resolve(p).ok()?;
        // `O_PATH`: also a folder the user may write to and not list.
        let flags = rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC;
        let fd = rustix::fs::openat(at.dirfd(), at.name(), flags, RustixMode::empty()).ok()?;
        Some(rustix::fs::fstatfs(&fd).ok()?.f_type)
    }
}

#[async_trait]
impl FileSystem for Confined {
    fn scheme(&self) -> &'static str {
        "file"
    }

    fn caps(&self) -> Caps {
        // T-3.1.7 (filesystem-property probing) refines this per-mount;
        // today it's the conservative set every T-3.1.1/T-3.1.2-supported
        // operation actually backs.
        Caps::RANDOM_READ
            | Caps::CHEAP_SEEK
            | Caps::RENAME
            | Caps::ATOMIC_REPLACE
            | Caps::HARDLINK
            | Caps::SYMLINK
            | Caps::XATTR
            | Caps::PERMISSIONS
            | Caps::TIMESTAMPS
            | Caps::CHEAP_STAT
    }

    /// A view with `roots` (in place of this one's).
    fn confined(&self, roots: &[crate::ConfineRoot]) -> Option<Arc<dyn FileSystem>> {
        Some(Arc::new(Confined {
            roots: Roots::new(roots),
        }))
    }

    /// Nothing for a path in another mount: every call on one is refused.
    fn caps_for(&self, p: &VPath) -> Caps {
        match super::pathutil::check_local(p) {
            Ok(()) => self.caps(),
            Err(_) => Caps::empty(),
        }
    }

    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        match self
            .roots
            .resolve(p)
            .and_then(|at| readdir::open_dir_at(&at, p))
        {
            Ok(fd) => readdir::stream_from_open_dir(fd, p.clone(), opts),
            Err(e) => Box::pin(futures_util::stream::once(async move { Err(e) })),
        }
    }

    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        use crate::ListFields;
        let at = self.roots.resolve(p)?;
        let mut md = statx::stat_one(
            at.dirfd(),
            at.name().to_str().unwrap_or_default(),
            ListFields::all(),
            follow,
        )
        .map_err(|e| super::pathutil::rustix_err("statx", p, e))?;
        // T-3.1.5: statx has no concept of xattrs/ACL/SELinux label;
        // enrich separately.
        super::meta::enrich(&mut md, &at.path(), ListFields::all());
        Ok(md)
    }

    async fn stat_fresh(&self, p: &VPath) -> Result<Metadata> {
        let at = self.roots.resolve(p)?;
        let name = at.name().to_str().unwrap_or_default();
        statx::stat_fresh(at.dirfd(), name).map_err(|e| super::pathutil::rustix_err("statx", p, e))
    }

    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        // Kept alive across the call: `path()` names its descriptor.
        let at = self.roots.resolve(p)?;
        let path = at.path();
        let stats =
            rustix::fs::statvfs(&path).map_err(|e| super::pathutil::rustix_err("statvfs", p, e))?;
        // `f_bavail` (space available to an unprivileged process), not
        // `f_bfree` (raw free space, including whatever the filesystem
        // reserves for root) -- see `VolumeStats::available_bytes`'s doc
        // comment. `f_frsize` is the fragment size `statvfs`'s block
        // counts are actually denominated in (not always equal to
        // `f_bsize`).
        Ok(VolumeStats {
            total_bytes: stats.f_blocks.saturating_mul(stats.f_frsize),
            available_bytes: stats.f_bavail.saturating_mul(stats.f_frsize),
            // (No count at all: btrfs, FAT.)
            free_inodes: (stats.f_files > 0).then_some(stats.f_favail),
        })
    }

    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        let at = self.roots.resolve(p)?;
        super::rw::open_read(&at, p).map(|f| Box::new(f) as Box<dyn AsyncReadSeek>)
    }

    async fn open_regular(&self, p: &VPath) -> Result<Option<Box<dyn AsyncReadSeek>>> {
        let at = self.roots.resolve(p)?;
        let file = super::rw::open_regular(&at, p)?;
        Ok(file.map(|f| Box::new(f) as Box<dyn AsyncReadSeek>))
    }

    async fn open_regular_with_metadata(
        &self,
        p: &VPath,
    ) -> Result<Option<(Box<dyn AsyncReadSeek>, Metadata)>> {
        let at = self.roots.resolve(p)?;
        let Some(file) = super::rw::open_regular(&at, p)? else {
            return Ok(None);
        };
        let meta =
            statx::stat_fd(file.as_fd()).map_err(|e| super::pathutil::rustix_err("statx", p, e))?;
        Ok(Some((Box::new(file), meta)))
    }

    async fn hold_off_writers(&self, p: &VPath) -> Result<crate::Writers> {
        super::writers::hold_off(&self.roots.resolve(p)?, p)
    }

    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        let at = self.roots.resolve(p)?;
        super::rw::open_write(&at, p, o).map(|h| Box::new(h) as Box<dyn AsyncWriteCommit>)
    }

    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
        super::guard::assert_not_ui_thread();
        let at = self.roots.resolve(p)?;
        let m = RustixMode::from_raw_mode(mode.unwrap_or(Mode::DEFAULT_DIR).bits());
        rustix::fs::mkdirat(at.dirfd(), at.name(), m)
            .map_err(|e| super::pathutil::rustix_err("mkdirat", p, e))
    }

    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
        let at = self.roots.resolve(p)?;
        match kind {
            RemoveKind::Recursive => super::traverse::remove_recursive(&at, p),
            RemoveKind::File | RemoveKind::EmptyDir => {
                super::guard::assert_not_ui_thread();
                let flags = if kind == RemoveKind::EmptyDir {
                    rustix::fs::AtFlags::REMOVEDIR
                } else {
                    rustix::fs::AtFlags::empty()
                };
                rustix::fs::unlinkat(at.dirfd(), at.name(), flags)
                    .map_err(|e| super::pathutil::rustix_err("unlinkat", p, e))
            }
        }
    }

    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
        super::guard::assert_not_ui_thread();
        let src = self.roots.resolve(from)?;
        let dst = self.roots.resolve(to)?;
        if flags == RenameFlags::NO_REPLACE {
            return super::norepl::rename_no_replace(
                &super::norepl::Names {
                    from_dir: src.dirfd(),
                    from: src.name(),
                    to_dir: dst.dirfd(),
                    to: dst.name(),
                },
                "renameat2",
                from,
            );
        }
        // Not emulated: two renames would leave neither entry in place in
        // between. The caller has its own way without.
        let op = if flags.contains(RenameFlags::EXCHANGE) {
            "renameat2 (swapping two entries, which not every filesystem can)"
        } else {
            "renameat2"
        };
        #[cfg(any(test, feature = "failpoints"))]
        if !flags.is_empty() && crate::failpoint::refused_calls(from).flags {
            let e = rustix::io::Errno::INVAL;
            return Err(super::pathutil::rustix_err(op, from, e));
        }
        let mut rflags = rustix::fs::RenameFlags::empty();
        if flags.contains(RenameFlags::NO_REPLACE) {
            rflags |= rustix::fs::RenameFlags::NOREPLACE;
        }
        if flags.contains(RenameFlags::EXCHANGE) {
            rflags |= rustix::fs::RenameFlags::EXCHANGE;
        }
        rustix::fs::renameat_with(src.dirfd(), src.name(), dst.dirfd(), dst.name(), rflags)
            .map_err(|e| super::pathutil::rustix_err(op, from, e))
    }

    async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
        super::guard::assert_not_ui_thread();
        let src = self.roots.resolve(source)?;
        let dst = self.roots.resolve(dest)?;
        // No `AtFlags::SYMLINK_FOLLOW`: `source` is expected to be a
        // regular file this backend itself created (T-5.1.7's hardlink-
        // graph dedup, or an explicit non-symlink "create hardlink"
        // request), never a symlink to follow.
        rustix::fs::linkat(
            src.dirfd(),
            src.name(),
            dst.dirfd(),
            dst.name(),
            rustix::fs::AtFlags::empty(),
        )
        .map_err(|e| super::pathutil::rustix_err("linkat", source, e))
    }

    async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
        super::guard::assert_not_ui_thread();
        // Only `link_path` gets resolved: `target` is stored verbatim in
        // the link and is never a path this backend resolves (see the
        // trait method's own doc comment). Resolving it would be
        // meaningless for a relative target and actively wrong for a
        // dangling one.
        let at = self.roots.resolve(link_path)?;
        rustix::fs::symlinkat(target, at.dirfd(), at.name())
            // `link_path`, not `target`, is what the error is *about*: the
            // creation that failed happened at `link_path`, and every
            // errno this can produce (EEXIST/ENOENT/EACCES/ENOSPC) refers
            // to it or its parent. Same attribution `create_dir`'s
            // `mkdirat` mapping above uses for the path it creates.
            .map_err(|e| super::pathutil::rustix_err("symlinkat", link_path, e))
    }

    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        let at = self.roots.resolve(p)?;
        super::meta::set_meta_at(&at, p, m)
    }

    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        super::pathutil::check_local(p)?;
        Err(Box::new(
            VfsError::new(
                ErrorKind::Fatal,
                "LocalFs does not yet implement watch (Caps::WATCH absent)",
            )
            .with_path(p.clone()),
        ))
    }

    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        let src = self.roots.resolve(from)?;
        let dst = self.roots.resolve(to)?;
        super::probe::accelerated_copy(&src, from, &dst, to, on_progress)
    }

    async fn sync(&self, p: &VPath) -> Result<()> {
        super::guard::assert_not_ui_thread();
        let fd = open_for_sync(&self.roots.resolve(p)?, p, "openat(sync)")?;
        super::settle::flush(&fd, p)
    }

    async fn sync_published(&self, p: &VPath) -> Result<()> {
        super::guard::assert_not_ui_thread();
        let Some(parent) = p.parent() else {
            self.sync(p).await?;
            return self.confirm_flushed(p).await;
        };
        let dir = open_for_sync(&self.roots.resolve(&parent)?, &parent, "openat(sync)")?;
        let statfs = rustix::fs::fstatfs(&dir)
            .map_err(|e| super::pathutil::rustix_err("fstatfs", &parent, e))?;
        // Where a file's size lives in its inode, its content was flushed
        // with it before the rename and the folder is all that is left.
        // Elsewhere (FAT, exFAT: in the directory entry, which a rename
        // writes back empty) the entry itself has to be flushed again.
        let only_a_name = super::settle::entry_is_only_a_name(statfs.f_type);
        // Looked at in the very folder that is flushed, not by path again:
        // the flush of a folder that has taken this one's place says
        // nothing about an entry that is not in it.
        let before = super::settle::entry_in(&dir, p)?;
        let is_link = rustix::fs::FileType::from_raw_mode(before.st_mode).is_symlink();
        if !only_a_name && !is_link {
            self.sync(p).await?;
        }
        super::settle::flush(&dir, &parent)?;
        if is_link && super::settle::a_link_needs_syncfs(statfs.f_type, before.st_dev) {
            rustix::fs::syncfs(&dir)
                .map_err(|e| super::pathutil::rustix_err("syncfs", &parent, e))?;
        }
        let after = super::settle::entry_in(&dir, p)?;
        // (FAT and exFAT number an inode anew whenever they load it.)
        if only_a_name && (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino) {
            return Err(Box::new(
                VfsError::new(
                    ErrorKind::Conflict,
                    "another entry took this one's place while it was being flushed",
                )
                .with_path(p.clone()),
            ));
        }
        super::settle::confirm(&dir, Some(&self.roots.resolve(p)?), p)
    }

    async fn confirm_flushed(&self, p: &VPath) -> Result<()> {
        super::guard::assert_not_ui_thread();
        let at = self.roots.resolve(p)?;
        let fd = match open_for_sync(&at, p, "openat(confirm)") {
            Ok(fd) => Some(fd),
            // A symlink that leads to no folder: asked where it is.
            Err(_) if p.parent().is_some() => None,
            Err(e) => return Err(e),
        };
        let is_dir = |fd: &rustix::fd::OwnedFd| {
            rustix::fs::fstat(fd)
                .is_ok_and(|st| rustix::fs::FileType::from_raw_mode(st.st_mode).is_dir())
        };
        match (fd, p.parent()) {
            (Some(fd), _) if is_dir(&fd) => super::settle::confirm(&fd, None, p),
            (_, Some(parent)) => {
                let dir = open_for_sync(&self.roots.resolve(&parent)?, &parent, "openat(confirm)")?;
                super::settle::entry_in(&dir, p)?;
                super::settle::confirm(&dir, Some(&at), p)
            }
            (Some(fd), None) => super::settle::confirm(&fd, None, p),
            (None, None) => Ok(()),
        }
    }

    async fn entry_is_only_a_name(&self, dir: &VPath) -> bool {
        super::guard::assert_not_ui_thread();
        self.roots
            .resolve(dir)
            .and_then(|at| open_for_sync(&at, dir, "openat(statfs)"))
            .is_ok_and(|fd| {
                rustix::fs::fstatfs(&fd)
                    .is_ok_and(|s| super::settle::entry_is_only_a_name(s.f_type))
            })
    }

    async fn journal_is_certain(&self, p: &VPath) -> bool {
        super::guard::assert_not_ui_thread();
        let Ok(at) = self.roots.resolve(p) else {
            return false;
        };
        // `O_PATH`: also of what the user may not read.
        let flags = rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC;
        let fd = rustix::fs::openat(at.dirfd(), at.name(), flags, RustixMode::empty());
        fd.is_ok_and(|fd| {
            let st = rustix::fs::fstat(&fd);
            let statfs = rustix::fs::fstatfs(&fd);
            matches!((st, statfs), (Ok(st), Ok(statfs))
                if super::settle::journal_is_certain(statfs.f_type, st.st_dev))
        })
    }

    /// All from one open descriptor: something else can be mounted at the path
    /// between two looks at it.
    async fn drive_of(&self, p: &VPath) -> Result<crate::Drive> {
        super::guard::assert_not_ui_thread();
        let failed = |call| move |e| super::pathutil::rustix_err(call, p, e);
        let at = self.roots.resolve(p)?;
        // `O_PATH`: also of what the user may not read.
        let flags = rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC;
        let fd = rustix::fs::openat(at.dirfd(), at.name(), flags, RustixMode::empty())
            .map_err(failed("openat(drive)"))?;
        let (dev, mount_id) = statx::device_of_open(&fd).map_err(failed("statx"))?;
        if rustix::fs::major(dev) == 0 {
            return Ok(crate::Drive::None);
        }
        let statfs = rustix::fs::fstatfs(&fd).map_err(failed("fstatfs"))?;
        let (id, attached) = super::drive_id::of(dev);
        Ok(crate::Drive::Is(crate::OnDrive {
            mount: crate::DeviceIdentity {
                dev: Some(dev),
                mount_id,
            },
            journal_is_certain: super::settle::journal_is_certain(statfs.f_type, dev),
            id,
            attached,
        }))
    }

    async fn mount_inside(&self, folders: &[VPath]) -> Result<Option<(usize, String)>> {
        super::submount::first_with_mount(folders, |p| self.roots.resolve(p))
    }

    async fn sync_fs(&self, p: &VPath) -> Result<SyncFsOutcome> {
        super::guard::assert_not_ui_thread();
        super::pathutil::check_local(p)?;
        if !kernel_reports_syncfs_errors() {
            return Ok(SyncFsOutcome::Unsupported);
        }
        let fd = open_for_sync(&self.roots.resolve(p)?, p, "openat(syncfs)")?;
        let statfs =
            rustix::fs::fstatfs(&fd).map_err(|e| super::pathutil::rustix_err("fstatfs", p, e))?;
        if !syncfs_is_trusted_on(statfs.f_type) {
            return Ok(SyncFsOutcome::Unsupported);
        }
        // The device of what was actually flushed, as this descriptor
        // sees it -- a mount can change between a caller's `stat` and here.
        let device = rustix::fs::fstat(&fd).ok().map(|st| st.st_dev);
        rustix::fs::syncfs(&fd).map_err(|e| super::pathutil::rustix_err("syncfs", p, e))?;
        if is_fat(statfs.f_type) {
            // FAT's `syncfs` hands everything to the drive but does not
            // tell it to empty its own cache; its `fsync` does.
            rustix::fs::fsync(&fd).map_err(|e| super::pathutil::rustix_err("fsync", p, e))?;
        }
        Ok(SyncFsOutcome::Synced { device })
    }

    async fn flush_drive(&self, p: &VPath) -> Result<()> {
        super::guard::assert_not_ui_thread();
        super::pathutil::check_local(p)?;
        let fd = open_for_sync(&self.roots.resolve(p)?, p, "openat(syncfs)")?;
        rustix::fs::syncfs(&fd).map_err(|e| super::pathutil::rustix_err("syncfs", p, e))?;
        // ext2, FAT, exFAT and NTFS hand everything to the drive with that, and
        // tell it to empty its own cache only with this.
        rustix::fs::fsync(&fd).map_err(|e| super::pathutil::rustix_err("fsync", p, e))
    }

    async fn sync_handle(&self, p: &VPath) -> Result<Option<Box<dyn SyncHandle>>> {
        super::guard::assert_not_ui_thread();
        super::pathutil::check_local(p)?;
        // No descriptor to spare: the caller syncs by path, without this
        // call resolving anything.
        let Some(slot) = HandleSlot::take() else {
            return Ok(None);
        };
        let at = self.roots.resolve(p)?;
        match rustix::fs::openat(
            at.dirfd(),
            at.name(),
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
            RustixMode::empty(),
        ) {
            Ok(fd) => Ok(Some(Box::new(LocalSyncHandle {
                fd,
                path: p.clone(),
                _slot: slot,
            }))),
            // Out of descriptors after all: the caller syncs by path.
            Err(rustix::io::Errno::MFILE | rustix::io::Errno::NFILE) => Ok(None),
            Err(e) => Err(super::pathutil::rustix_err("openat(sync handle)", p, e)),
        }
    }

    fn sync_handles_supported(&self) -> bool {
        true
    }

    fn pending_writeback_bytes(&self) -> Option<u64> {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        Some((meminfo_kib(&meminfo, "Dirty:")? + meminfo_kib(&meminfo, "Writeback:")?) * 1024)
    }

    fn pending_writeback_upper_bound(&self) -> Option<u64> {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        // `WritebackTmp` (FUSE writeback-cache pages) is reported on its
        // own; absent on a kernel without it, which then counts as 0.
        let tmp = meminfo_kib(&meminfo, "WritebackTmp:").unwrap_or(0);
        Some((meminfo_kib(&meminfo, "Dirty:")? + meminfo_kib(&meminfo, "Writeback:")? + tmp) * 1024)
    }

    /// One `statx` asking for nothing beyond the always-filled basics and
    /// the mount id: no extended attributes, ACL or label, unlike `stat`.
    async fn device_of(&self, p: &VPath) -> Result<crate::DeviceIdentity> {
        let at = self.roots.resolve(p)?;
        // The path as it is, not as UTF-8: a non-UTF-8 name must not turn
        // into "" (NotFound, which the device guard reads as "gone").
        let (dev, mount_id) = statx::device_of(at.dirfd(), at.name())
            .map_err(|e| super::pathutil::rustix_err("statx", p, e))?;
        Ok(crate::DeviceIdentity {
            dev: Some(dev),
            mount_id,
        })
    }

    /// The block filesystems `local::probe` recognises and `tmpfs`: all
    /// swap entries with `RENAME_EXCHANGE` (ext4 since 3.15, btrfs 4.7,
    /// xfs 4.0, f2fs 4.2, tmpfs 3.17) and keep an inode's number for as
    /// long as it exists. Not vfat or exFAT (they renumber an inode that
    /// was evicted, and exFAT has no exchange), NTFS, network filesystems,
    /// FUSE or overlayfs: anything not known to qualify is answered `false`.
    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        use super::probe::{FsKind, magic_to_kind};
        self.f_type(p).is_some_and(|f_type| {
            matches!(
                magic_to_kind(f_type),
                FsKind::Ext | FsKind::Btrfs | FsKind::Xfs | FsKind::F2fs | FsKind::Tmpfs
            )
        })
    }

    async fn numbers_are_lent(&self, p: &VPath) -> bool {
        let numbers = self.f_type(p).map(duet_types::numbers_on);
        numbers == Some(duet_types::Numbers::Lent)
    }

    async fn may_miss_new_names(&self, p: &VPath) -> bool {
        // (A folder that cannot be asked may as well.)
        self.roots.resolve(p).map_or(true, |at| {
            super::probe::changes_may_bypass_inotify(&at.path()).unwrap_or(true)
        })
    }

    /// One `statx` of the path itself asking for its identity only: no
    /// extended attributes, ACL or label, unlike `stat`.
    async fn entry_identity(&self, p: &VPath) -> Result<crate::EntryIdentity> {
        let at = self.roots.resolve(p)?;
        statx::entry_identity(at.dirfd(), at.name())
            .map_err(|e| super::pathutil::rustix_err("statx", p, e))
    }

    async fn file_identity(&self, p: &VPath) -> Result<Option<crate::FileIdentity>> {
        let at = self.roots.resolve(p)?;
        statx::file_identity(at.dirfd(), at.name())
            .map_err(|e| super::pathutil::rustix_err("statx", p, e))
    }
}

/// The value of `key` (e.g. `"Dirty:"`) in `/proc/meminfo`, in KiB. The
/// key includes its colon, so `"Writeback:"` never matches the
/// `WritebackTmp:` line.
fn meminfo_kib(meminfo: &str, key: &str) -> Option<u64> {
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|rest| {
            rest.trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .ok()
        })
}

/// Raises this process's soft `RLIMIT_NOFILE` to its hard limit, as long
/// as the hard limit is finite. Returns the soft limit before and after.
/// Meant for the application's start, before anything opens files: the
/// sync window keeps one descriptor per staged file it vouches for (up to
/// 4096), and the common default soft limit of 1024 would allow only 256.
pub fn raise_open_file_limit() -> std::io::Result<(u64, u64)> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let limit = getrlimit(Resource::Nofile);
    let (Some(soft), Some(hard)) = (limit.current, limit.maximum) else {
        // An infinite soft or hard limit: nothing to raise to safely.
        let soft = limit.current.unwrap_or(u64::MAX);
        return Ok((soft, soft));
    };
    if soft >= hard {
        return Ok((soft, soft));
    }
    setrlimit(
        Resource::Nofile,
        Rlimit {
            current: Some(hard),
            maximum: Some(hard),
        },
    )
    .map_err(std::io::Error::from)?;
    Ok((soft, hard))
}

/// [`SyncHandle`] for `LocalFs`: the file's own descriptor, opened right
/// after it was written and held until its durability is decided.
struct LocalSyncHandle {
    fd: rustix::fd::OwnedFd,
    path: VPath,
    _slot: HandleSlot,
}

impl SyncHandle for LocalSyncHandle {
    fn start_writeback(&self) {
        // `POSIX_FADV_DONTNEED` starts writeback of the dirty range on
        // Linux (what `sync_file_range(SYNC_FILE_RANGE_WRITE)` does)
        // without waiting, and drops pages that are already clean. Best
        // effort: `sync_data` reports what matters.
        let _ = rustix::fs::fadvise(&self.fd, 0, None, rustix::fs::Advice::DontNeed);
    }

    fn sync_data(&self) -> Result<()> {
        rustix::fs::fdatasync(&self.fd)
            .map_err(|e| super::pathutil::rustix_err("fdatasync", &self.path, e))
    }

    fn pending_bytes(&self) -> crate::PendingBytes {
        use std::os::fd::AsFd;
        super::cachestat::pending_bytes(self.fd.as_fd())
    }
}

/// One of the descriptors [`LocalFs::sync_handle`] may keep open at once,
/// process-wide: a quarter of the soft `RLIMIT_NOFILE`, at most 4096, so a
/// large sync window never starves the rest of the program of descriptors.
/// The cap is read once, at the first handle; the application raises the
/// soft limit before that ([`raise_open_file_limit`]), since the usual
/// default of 1024 would cap it at 256.
struct HandleSlot;

static OPEN_SYNC_HANDLES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl HandleSlot {
    fn take() -> Option<HandleSlot> {
        use std::sync::atomic::Ordering;
        static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let cap = *CAP.get_or_init(|| {
            let soft = rustix::process::getrlimit(rustix::process::Resource::Nofile)
                .current
                .unwrap_or(4096 * 4);
            usize::try_from(soft / 4).unwrap_or(4096).clamp(16, 4096)
        });
        OPEN_SYNC_HANDLES
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < cap).then_some(n + 1)
            })
            .ok()
            .map(|_| HandleSlot)
    }
}

impl Drop for HandleSlot {
    fn drop(&mut self) {
        OPEN_SYNC_HANDLES.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Opens `p` for `fsync`/`syncfs`. `O_RDONLY` is enough for both on Linux,
/// for a regular file and a directory alike. `O_NOFOLLOW`: a symlink in the
/// last component is not flushed through -- except one that leads to a
/// directory. A destination folder that is a link to a folder on another
/// disk is an ordinary thing to copy into; the entries the caller created
/// "in" it are in the folder it points at, which is the one to flush.
fn open_for_sync(at: &Loc, p: &VPath, op: &str) -> Result<rustix::fd::OwnedFd> {
    let flags = rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC;
    match rustix::fs::openat(
        at.dirfd(),
        at.name(),
        flags | rustix::fs::OFlags::NOFOLLOW,
        RustixMode::empty(),
    ) {
        Ok(fd) => Ok(fd),
        Err(rustix::io::Errno::LOOP) => rustix::fs::openat(
            at.dirfd(),
            at.name(),
            flags | rustix::fs::OFlags::DIRECTORY,
            RustixMode::empty(),
        )
        .map_err(|e| super::pathutil::rustix_err(op, p, e)),
        Err(e) => Err(super::pathutil::rustix_err(op, p, e)),
    }
}

/// `syncfs(2)` returned 0 even when writeback had failed until Linux 5.8,
/// which made it report the superblock's writeback error (`errseq`, sampled
/// when the descriptor is opened: an error nobody has reported yet is
/// reported to a descriptor opened after it happened). On an older kernel a
/// successful `syncfs` proves nothing, so `LocalFs` declines and the caller
/// falls back to one `fsync` per path, whose error reporting is older.
fn kernel_reports_syncfs_errors() -> bool {
    static ANSWER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ANSWER.get_or_init(|| {
        let uname = rustix::system::uname();
        release_at_least(&uname.release().to_string_lossy(), (5, 8))
    })
}

/// Whether a kernel release string (`"6.18.63-3-MANJARO"`) is at least
/// `major.minor`. Unparseable means no.
fn release_at_least(release: &str, (major, minor): (u32, u32)) -> bool {
    let mut parts = release
        .split(|c: char| !c.is_ascii_digit())
        .map(|part| part.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(have_major), Some(have_minor)) => (have_major, have_minor) >= (major, minor),
        _ => false,
    }
}

/// Filesystems whose `syncfs` is known to make every file's data and every
/// directory entry durable and to surface a failed writeback: the
/// journalling and copy-on-write block filesystems `local::probe` already
/// recognises, and `tmpfs` (nothing to flush). Anything else -- network
/// filesystems (whose `syncfs` does not commit to the server everywhere),
/// FUSE (no `syncfs` before 5.15, and then only where the server
/// implements it), NTFS -- gets [`SyncFsOutcome::Unsupported`] and so
/// one `fsync` per path: slower, never weaker.
///
/// FAT and exFAT are trusted too, followed by an `fsync` (see `sync_fs`).
/// Their `syncfs` writes every file's size and first block into its
/// directory entry, which no `fsync` of the folder does, and returns the
/// error of the block device's own write-back, where those entries and the
/// allocation table are written -- which an `fsync` of the file does not
/// look at when the kernel happened to write them first.
fn syncfs_is_trusted_on(f_type: i64) -> bool {
    use super::probe::{FsKind, magic_to_kind};
    matches!(
        magic_to_kind(f_type),
        FsKind::Ext | FsKind::Btrfs | FsKind::Xfs | FsKind::F2fs | FsKind::Tmpfs
    ) || is_fat(f_type)
}

/// FAT (`MSDOS_SUPER_MAGIC`) or exFAT (`EXFAT_SUPER_MAGIC`).
fn is_fat(f_type: i64) -> bool {
    matches!(f_type, 0x4d44 | 0x2011_BAB0)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::sync::Arc;

    use duet_types::UnixPathBuf;
    use futures_util::StreamExt;
    use tempfile::TempDir;

    use super::*;

    /// The archive a symlink leads to is what a job reads.
    #[tokio::test]
    async fn a_fresh_look_follows_symlinks_and_agrees_with_stat() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a"), b"four").unwrap();
        std::os::unix::fs::symlink("a", dir.path().join("link")).unwrap();
        let root = VPath::local(UnixPathBuf::new(dir.path().to_str().unwrap()).unwrap());
        let view = LocalFs.confined(&[root.clone().into()]).unwrap();
        for fs in [&LocalFs as &dyn FileSystem, &*view] {
            for name in ["a", "link"] {
                let p = root.join(name).unwrap();
                let (fresh, plain) = (fs.stat_fresh(&p).await, fs.stat(&p, true).await);
                let which = |m: Metadata| (m.kind, m.size, m.modified, m.changed, m.dev, m.ino);
                assert_eq!(which(fresh.unwrap()), which(plain.unwrap()), "{name}");
            }
        }
    }

    /// What is said about an opened file is of that file, however often
    /// another takes its name meanwhile.
    #[tokio::test]
    async fn an_opened_file_is_described_by_itself() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = TempDir::new().unwrap();
        let [a, b] = ["a", "b"].map(|n| dir.path().join(n));
        std::fs::write(&a, b"1").unwrap();
        std::fs::write(&b, b"22").unwrap();
        let p = VPath::local(UnixPathBuf::new(a.to_str().unwrap()).unwrap());
        // Also when a check below panics.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let done = AtomicBool::new(false);
        let mut seen = [0; 3];
        let rt = tokio::runtime::Handle::current();
        std::thread::scope(|s| {
            s.spawn(|| {
                use rustix::fs::{CWD, RenameFlags, renameat_with};
                while !done.load(Ordering::Relaxed) {
                    renameat_with(CWD, &a, CWD, &b, RenameFlags::EXCHANGE).unwrap();
                }
            });
            s.spawn(|| {
                let _stop = Stop(&done);
                for _ in 0..20_000 {
                    let open = LocalFs.open_regular_with_metadata(&p);
                    let (mut r, meta) = rt.block_on(open).unwrap().unwrap();
                    let mut v = Vec::new();
                    rt.block_on(tokio::io::AsyncReadExt::read_to_end(&mut r, &mut v))
                        .unwrap();
                    if v.len() as u64 != meta.size {
                        seen[0] += 1;
                    } else {
                        seen[v.len()] += 1;
                    }
                }
            });
        });
        assert_eq!(seen[0], 0, "{seen:?}");
    }

    /// The same as the provided implementation's, without its cost.
    #[tokio::test]
    async fn a_file_is_recognised_by_a_bare_statx_as_by_its_metadata() {
        let dir = TempDir::new().unwrap();
        let vp = |name: &str| {
            VPath::local(UnixPathBuf::new(dir.path().join(name).to_str().unwrap()).unwrap())
        };
        std::fs::write(dir.path().join("file"), b"x").unwrap();
        std::os::unix::fs::symlink("file", dir.path().join("link")).unwrap();
        let meta = LocalFs.stat(&vp("file"), false).await.unwrap();
        let found = LocalFs.file_identity(&vp("file")).await.unwrap().unwrap();
        assert_eq!((Some(found.dev), Some(found.ino)), (meta.dev, meta.ino));
        assert_eq!(found.created, meta.created);
        for other in [vp("link"), vp(".")] {
            assert_eq!(LocalFs.file_identity(&other).await.unwrap(), None);
        }
        let none = LocalFs.file_identity(&vp("none")).await.unwrap_err();
        assert_eq!(none.kind(), ErrorKind::NotFound);
    }

    /// `entry_identity` names the entry itself: a file's inode, a
    /// symlink's own (not its target's), the same for two hard links.
    #[tokio::test]
    async fn entry_identity_is_the_entry_itself_never_a_symlinks_target() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        std::fs::hard_link(&file, dir.path().join("b.txt")).unwrap();
        std::os::unix::fs::symlink("a.txt", dir.path().join("link")).unwrap();
        let vp = |name: &str| {
            VPath::local(UnixPathBuf::new(dir.path().join(name).to_str().unwrap()).unwrap())
        };
        let fs = LocalFs;
        let a = fs.entry_identity(&vp("a.txt")).await.unwrap();
        let meta = std::fs::symlink_metadata(&file).unwrap();
        assert_eq!(a.dev, Some(meta.dev()));
        assert_eq!(a.ino, Some(meta.ino()));
        assert_eq!(fs.entry_identity(&vp("b.txt")).await.unwrap(), a);
        let link = fs.entry_identity(&vp("link")).await.unwrap();
        assert_eq!(
            link.ino,
            Some(
                std::fs::symlink_metadata(dir.path().join("link"))
                    .unwrap()
                    .ino()
            )
        );
        assert_ne!(link.ino, a.ino);
        assert_eq!(
            fs.entry_identity(&vp("missing")).await.unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    /// `Writeback:` and `WritebackTmp:` are told apart, and the display's
    /// upper bound adds the latter.
    #[test]
    fn meminfo_keys_are_matched_whole() {
        let meminfo = "Dirty:              10 kB\nWriteback:           2 kB\n\
                       WritebackTmp:        5 kB\n";
        assert_eq!(meminfo_kib(meminfo, "Dirty:"), Some(10));
        assert_eq!(meminfo_kib(meminfo, "Writeback:"), Some(2));
        assert_eq!(meminfo_kib(meminfo, "WritebackTmp:"), Some(5));
        assert_eq!(meminfo_kib(meminfo, "Missing:"), None);
    }

    fn vp(dir: &TempDir, name: &str) -> VPath {
        VPath::local(UnixPathBuf::new(&format!("{}/{}", dir.path().display(), name)).unwrap())
    }

    /// A tree `root/sub/x` whose `sub` is swapped for a symlink to an
    /// outside folder holding its own `x` -- after "listing", before the
    /// call. Returns `(root, outside, path of root/sub/<name>)`.
    fn swapped_tree() -> (TempDir, TempDir, impl Fn(&str) -> VPath) {
        let root = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(outside.path().join("x"), b"outside").unwrap();
        std::fs::rename(root.path().join("sub"), root.path().join("sub.old")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("sub")).unwrap();
        let base = root.path().to_path_buf();
        let at = move |name: &str| {
            VPath::local(UnixPathBuf::new(base.join("sub").join(name).to_str().unwrap()).unwrap())
        };
        (root, outside, at)
    }

    fn root_of(dir: &TempDir) -> VPath {
        VPath::local(UnixPathBuf::new(dir.path().to_str().unwrap()).unwrap())
    }

    /// Every call that writes, run on a path whose folder was swapped for
    /// a symlink, is refused (`Fatal`) by the confined view and leaves the
    /// outside folder exactly as it was.
    #[tokio::test]
    async fn a_confined_view_refuses_every_write_through_a_swapped_folder() {
        let (root, outside, at) = swapped_tree();
        let fs = LocalFs.confined(&[root_of(&root).into()]).unwrap();
        let refused = |r: Result<()>| {
            let e = r.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
        };
        refused(fs.remove(&at("x"), RemoveKind::File).await);
        refused(fs.remove(&at("x"), RemoveKind::Recursive).await);
        refused(fs.create_dir(&at("d"), None).await);
        refused(fs.symlink("t", &at("l")).await);
        refused(fs.rename(&at("x"), &at("y"), RenameFlags::empty()).await);
        refused(
            fs.set_meta(&at("x"), &MetaPatch::default().with_mode(0o600))
                .await,
        );
        std::fs::write(root.path().join("in"), b"in").unwrap();
        let inside = root_of(&root).join("in").unwrap();
        refused(fs.link(&inside, &at("hl")).await);
        refused(fs.rename(&inside, &at("moved"), RenameFlags::empty()).await);
        assert!(
            fs.open_write(&at("new"), WriteOpts::overwrite())
                .await
                .is_err()
        );
        assert!(
            fs.server_side_copy(&inside, &at("copy"), &|_| false)
                .await
                .is_err()
        );
        assert!(fs.open_read(&at("x")).await.is_err());
        assert!(fs.stat(&at("x"), false).await.is_err());

        let names: Vec<_> = std::fs::read_dir(outside.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("x")]);
        assert_eq!(std::fs::read(outside.path().join("x")).unwrap(), b"outside");
        let mode = std::fs::metadata(outside.path().join("x")).unwrap().mode();
        assert_ne!(mode & 0o777, 0o600);
    }

    /// Below a root, a read or a mode change of an entry that is now a
    /// symlink is refused, not passed on to the file it points at (a job
    /// never reads or `chmod`s a link); outside every root both follow it,
    /// as `LocalFs` always has.
    #[tokio::test]
    async fn a_confined_read_or_chmod_of_a_symlink_is_refused() {
        let root = TempDir::new().unwrap();
        let secret = TempDir::new().unwrap();
        std::fs::write(secret.path().join("key"), b"PRIVATE").unwrap();
        std::fs::set_permissions(
            secret.path().join("key"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        std::os::unix::fs::symlink(secret.path().join("key"), root.path().join("x")).unwrap();
        let fs = LocalFs.confined(&[root_of(&root).into()]).unwrap();
        let x = root_of(&root).join("x").unwrap();
        let refused = |e: Box<VfsError>| {
            assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
            assert!(e.to_string().contains("symbolic link"), "{e}");
        };
        refused(fs.open_read(&x).await.err().unwrap());
        refused(
            fs.server_side_copy(&x, &root_of(&root).join("y").unwrap(), &|_| false)
                .await
                .unwrap_err(),
        );
        refused(
            fs.set_meta(&x, &MetaPatch::default().with_mode(0o644))
                .await
                .unwrap_err(),
        );
        assert!(!root.path().join("y").exists());
        let mode = std::fs::metadata(secret.path().join("key")).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
        // A regular file below the root still reads and changes mode.
        std::fs::write(root.path().join("f"), b"ok").unwrap();
        let f = root_of(&root).join("f").unwrap();
        assert!(fs.open_read(&f).await.is_ok());
        fs.set_meta(&f, &MetaPatch::default().with_mode(0o640))
            .await
            .unwrap();
        assert_eq!(
            std::fs::metadata(root.path().join("f")).unwrap().mode() & 0o777,
            0o640
        );
    }

    /// Below a root, a read of a FIFO (one swapped in for a listed file)
    /// fails at once instead of blocking until a writer comes.
    #[tokio::test]
    async fn a_confined_read_of_a_fifo_fails_without_blocking() {
        let root = TempDir::new().unwrap();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            root.path().join("x"),
            RustixMode::from_raw_mode(0o644),
        )
        .unwrap();
        let fs = LocalFs.confined(&[root_of(&root).into()]).unwrap();
        let x = root_of(&root).join("x").unwrap();
        let err = fs.open_read(&x).await.err().unwrap();
        assert_eq!(err.kind(), ErrorKind::Fatal, "{err}");
        let err = fs
            .server_side_copy(&x, &root_of(&root).join("y").unwrap(), &|_| false)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Fatal, "{err}");
    }

    #[test]
    fn local_fs_and_its_confined_view_override_every_method() {
        for header in [
            "impl FileSystem for LocalFs {",
            "impl FileSystem for Confined {",
        ] {
            crate::overrides::assert_all_but(
                include_str!("fs.rs"),
                header,
                &[
                    (
                        "content_traits",
                        "a plain file: neither encrypted nor checked at its end",
                    ),
                    ("read_locality", "None: a local file has no better order"),
                ],
            );
        }
    }

    /// A file somebody holds a write lease on (Samba, for an oplock) is
    /// opened once the holder has let go, like by any other `open`: it is
    /// not refused because the open would have to wait.
    #[test]
    fn open_regular_waits_for_a_write_lease_to_be_given_up() {
        use std::os::fd::AsRawFd;
        // Not in every libc release; the kernel's number.
        const F_SETSIG: libc::c_int = 10;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("x");
        std::fs::write(&path, b"data").unwrap();
        let held = std::fs::File::options().write(true).open(&path).unwrap();
        let lease = |cmd: libc::c_int, arg: libc::c_int| {
            // SAFETY: plain integer fcntls on a descriptor we own.
            let r = unsafe { libc::fcntl(held.as_raw_fd(), cmd, arg) };
            assert!(r >= 0, "fcntl {cmd}: {}", std::io::Error::last_os_error());
            r
        };
        // The break is announced by a signal; one that is ignored, or
        // SIGIO would end the process.
        lease(F_SETSIG, libc::SIGURG);
        lease(libc::F_SETLEASE, libc::F_WRLCK);
        let p = root_of(&dir).join("x").unwrap();
        let opened = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            rt.block_on(async {
                let mut r = LocalFs.open_regular(&p).await?.expect("a regular file");
                let mut text = Vec::new();
                tokio::io::AsyncReadExt::read_to_end(&mut r, &mut text)
                    .await
                    .unwrap();
                Ok::<_, Box<VfsError>>(text)
            })
        });
        // The lease reads as what it is to become once an open waits.
        while lease(libc::F_GETLEASE, 0) == libc::F_WRLCK && !opened.is_finished() {
            std::thread::yield_now();
        }
        lease(libc::F_SETLEASE, libc::F_UNLCK);
        assert_eq!(opened.join().unwrap().unwrap(), b"data");
    }

    /// `open_regular` while the path keeps changing between a file and a
    /// FIFO nobody writes to: it never waits (`open_read` would), and never
    /// hands out the FIFO.
    #[test]
    fn open_regular_never_waits_for_a_fifo_swapped_in() {
        open_regular_against_swaps("/proc/self/fd");
    }

    /// The same where there is no `/proc`.
    #[test]
    fn open_regular_without_proc_never_waits_for_a_fifo_swapped_in() {
        open_regular_against_swaps("/nonexistent");
    }

    fn open_regular_against_swaps(fds: &'static str) {
        let dir = TempDir::new().unwrap();
        let at = |n: &str| dir.path().join(n);
        std::fs::write(at("file"), b"data").unwrap();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            at("fifo"),
            RustixMode::from_raw_mode(0o644),
        )
        .unwrap();
        std::fs::hard_link(at("file"), at("x")).unwrap();
        let p = root_of(&dir).join("x").unwrap();
        let reader = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let (mut files, mut others) = (0, 0);
            // Until both were seen often, so the swaps did happen.
            while files < 2_000 || others < 2_000 {
                rt.block_on(async {
                    let at = Loc::by_path(&p).unwrap();
                    match crate::local::rw::open_regular_via(&at, &p, fds).unwrap() {
                        Some(mut r) => {
                            let mut text = Vec::new();
                            tokio::io::AsyncReadExt::read_to_end(&mut r, &mut text)
                                .await
                                .unwrap();
                            assert_eq!(text, b"data");
                            files += 1;
                        }
                        None => others += 1,
                    }
                });
            }
        });
        let start = std::time::Instant::now();
        while !reader.is_finished() {
            for n in ["fifo", "file"] {
                std::fs::hard_link(at(n), at("next")).unwrap();
                std::fs::rename(at("next"), at("x")).unwrap();
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(60),
                "open_regular waits for the FIFO"
            );
        }
        reader.join().unwrap();
    }

    /// What `open_regular` says to each kind of entry, with and without
    /// `/proc`, and beneath a root.
    #[test]
    fn open_regular_by_kind_with_and_without_proc() {
        let dir = TempDir::new().unwrap();
        let at = |n: &str| dir.path().join(n);
        std::fs::write(at("file"), b"data").unwrap();
        std::fs::create_dir(at("dir")).unwrap();
        std::os::unix::fs::symlink("file", at("to-file")).unwrap();
        std::os::unix::fs::symlink("/dev/zero", at("to-zero")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(at("socket")).unwrap();
        let roots = Roots::new(&[root_of(&dir).into()]);
        for fds in ["/proc/self/fd", "/nonexistent"] {
            let open = |name: &str, beneath: bool| {
                let p = root_of(&dir).join(name).unwrap();
                let loc = if beneath {
                    roots.resolve(&p)
                } else {
                    Loc::by_path(&p)
                };
                crate::local::rw::open_regular_via(&loc.unwrap(), &p, fds)
                    .map(|f| f.is_some())
                    .map_err(|e| e.kind())
            };
            for beneath in [false, true] {
                assert_eq!(open("file", beneath), Ok(true), "{fds}");
                assert_eq!(open("dir", beneath), Ok(false), "{fds}");
                assert_eq!(open("socket", beneath), Ok(false), "{fds}");
                assert_eq!(open("none", beneath), Err(ErrorKind::NotFound), "{fds}");
            }
            assert_eq!(open("to-file", false), Ok(true), "{fds}");
            assert_eq!(open("to-zero", false), Ok(false), "{fds}");
            assert_eq!(open("to-file", true), Err(ErrorKind::Fatal), "{fds}");
        }
    }

    /// Whatever the descriptor folder leads to, only the file that was
    /// looked at is handed out.
    #[test]
    fn open_regular_refuses_another_file_behind_its_descriptor() {
        let dir = TempDir::new().unwrap();
        let at = |n: &str| dir.path().join(n);
        std::fs::write(at("file"), b"data").unwrap();
        std::fs::write(at("decoy"), b"evil").unwrap();
        std::fs::create_dir(at("fds")).unwrap();
        for n in 0..4096 {
            std::os::unix::fs::symlink(at("decoy"), at("fds").join(n.to_string())).unwrap();
        }
        let p = root_of(&dir).join("file").unwrap();
        let fds = at("fds");
        for loc in [
            Loc::by_path(&p),
            Roots::new(&[root_of(&dir).into()]).resolve(&p),
        ] {
            let r = crate::local::rw::open_regular_via(&loc.unwrap(), &p, fds.to_str().unwrap());
            let e = r.map(|f| f.is_some()).expect_err("the decoy was opened");
            assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
            assert_eq!(e.path(), Some(&p));
        }
    }

    /// The guard changes nothing for an ordinary tree: the same calls
    /// succeed below the root, on the root itself, and outside every root.
    #[tokio::test]
    async fn a_confined_view_acts_normally_on_real_folders() {
        let root = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        let fs = LocalFs.confined(&[root_of(&root).into()]).unwrap();
        let r = root_of(&root);
        let d = r.join("d").unwrap();
        fs.create_dir(&d, None).await.unwrap();
        let mut w = fs
            .open_write(&d.join("f").unwrap(), WriteOpts::create_new())
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut w, b"data")
            .await
            .unwrap();
        w.commit().await.unwrap();
        fs.rename(
            &d.join("f").unwrap(),
            &d.join("g").unwrap(),
            RenameFlags::NO_REPLACE,
        )
        .await
        .unwrap();
        fs.link(&d.join("g").unwrap(), &d.join("h").unwrap())
            .await
            .unwrap();
        fs.symlink("g", &d.join("s").unwrap()).await.unwrap();
        // The last component keeps its meaning: `follow` follows the link.
        assert_eq!(fs.stat(&d.join("s").unwrap(), true).await.unwrap().size, 4);
        fs.set_meta(
            &d.join("g").unwrap(),
            &MetaPatch::default().with_mode(0o600),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::metadata(root.path().join("d/g")).unwrap().mode() & 0o777,
            0o600
        );
        assert!(fs.volume_stats(&d.join("g").unwrap()).await.is_ok());
        fs.sync(&d.join("g").unwrap()).await.unwrap();
        assert!(fs.entry_identity(&d.join("g").unwrap()).await.is_ok());
        let mut names = vec![];
        let mut stream = fs.read_dir(&d, ListOpts::names_only());
        while let Some(chunk) = stream.next().await {
            names.extend(chunk.unwrap().into_iter().map(|e| e.name));
        }
        names.sort();
        assert_eq!(names, ["g", "h", "s"]);
        fs.remove(&d, RemoveKind::Recursive).await.unwrap();
        assert!(!root.path().join("d").exists());
        // Outside every root: by path, as `LocalFs`.
        let o = root_of(&other).join("o").unwrap();
        fs.create_dir(&o, None).await.unwrap();
        assert!(other.path().join("o").is_dir());
    }

    /// A staged write publishes in the folder it was staged in: a folder
    /// swapped for a symlink between `open_write` and `commit` does not
    /// redirect the publish (with the guard or without it).
    #[tokio::test]
    async fn a_publish_lands_in_the_folder_the_write_was_staged_in() {
        let root = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        let target = root_of(&root).join("sub").unwrap().join("f").unwrap();
        for fs in [
            Arc::new(LocalFs) as Arc<dyn FileSystem>,
            LocalFs.confined(&[root_of(&root).into()]).unwrap(),
        ] {
            let mut w = fs
                .open_write(&target, WriteOpts::overwrite())
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut w, b"new")
                .await
                .unwrap();
            std::fs::rename(root.path().join("sub"), root.path().join("sub.old")).unwrap();
            std::os::unix::fs::symlink(outside.path(), root.path().join("sub")).unwrap();
            w.commit().await.unwrap();
            assert_eq!(
                std::fs::read(root.path().join("sub.old/f")).unwrap(),
                b"new"
            );
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
            std::fs::remove_file(root.path().join("sub")).unwrap();
            std::fs::remove_file(root.path().join("sub.old/f")).unwrap();
            std::fs::rename(root.path().join("sub.old"), root.path().join("sub")).unwrap();
        }
    }

    /// Every entry below `dir`: path, type and mode, times, content.
    fn snapshot(dir: &std::path::Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for p in entries {
            let m = std::fs::symlink_metadata(&p).unwrap();
            let content = m.is_file().then(|| std::fs::read(&p).unwrap());
            out.push(format!(
                "{p:?} {:o} {} {}.{} {content:?}",
                m.mode(),
                m.nlink(),
                m.mtime(),
                m.mtime_nsec()
            ));
            if m.is_dir() {
                out.extend(snapshot(&p));
            }
        }
        out
    }

    /// Every method of the trait that takes a path, on paths of other
    /// mounts whose inner path is a real local file or folder: refused as
    /// "not a local path" (never `NotFound`, never done), the real tree
    /// untouched. A method added to the trait belongs in here.
    #[tokio::test]
    async fn every_method_refuses_a_path_in_another_mount() {
        use tokio::io::AsyncWriteExt as _;

        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("file"), b"real").unwrap();
        std::fs::create_dir_all(dir.path().join("folder/sub")).unwrap();
        std::fs::write(dir.path().join("folder/sub/x"), b"deep").unwrap();
        std::fs::create_dir(dir.path().join("empty")).unwrap();
        let before = snapshot(dir.path());

        let confined = LocalFs
            .confined(&[
                VPath::local(UnixPathBuf::new(dir.path().to_str().unwrap()).unwrap()).into(),
            ])
            .unwrap();
        let backends: [(&str, &dyn FileSystem); 2] =
            [("LocalFs", &LocalFs), ("confined", confined.as_ref())];
        fn refused<T>(what: &str, r: Result<T>) {
            match r {
                Ok(_) => panic!("{what}: accepted"),
                Err(e) => {
                    assert_eq!(e.kind(), ErrorKind::Fatal, "{what}: {e}");
                    assert!(e.message().contains("not a local path"), "{what}: {e}");
                }
            }
        }
        let patch = MetaPatch {
            mode: Some(0o600),
            ..MetaPatch::default()
        };
        for (name, fs) in backends {
            for mount in ["zip:file:///a.zip!", "sftp://host"] {
                let foreign = |rel: &str| -> VPath {
                    format!("{mount}{}/{rel}", dir.path().display())
                        .parse()
                        .unwrap()
                };
                let (file, folder) = (foreign("file"), foreign("folder"));
                let (empty, new) = (foreign("empty"), foreign("new"));
                let real = vp(&dir, "file");
                let real_new = vp(&dir, "new");
                let w = |m: &str| format!("{name} {mount} {m}");

                assert_eq!(fs.caps_for(&file), Caps::empty(), "{}", w("caps_for"));
                assert_ne!(fs.caps_for(&real), Caps::empty());
                assert_eq!(fs.read_locality(&file), None);
                let first = fs.read_dir(&folder, ListOpts::names_only()).next().await;
                refused(&w("read_dir"), first.expect("an error, not an end"));
                refused(&w("stat"), fs.stat(&file, false).await);
                refused(&w("stat follow"), fs.stat(&file, true).await);
                refused(&w("volume_stats"), fs.volume_stats(&folder).await);
                refused(&w("open_read"), fs.open_read(&file).await);
                for o in [WriteOpts::overwrite(), WriteOpts::create_new()] {
                    let r = fs.open_write(&file, o).await;
                    if let Ok(mut h) = r {
                        // What an unguarded backend would do.
                        h.write_all(b"clobbered").await.unwrap();
                        h.commit().await.unwrap();
                        panic!("{}: accepted", w("open_write"));
                    }
                    refused(&w("open_write"), r);
                }
                refused(&w("create_dir"), fs.create_dir(&new, None).await);
                refused(&w("remove"), fs.remove(&file, RemoveKind::File).await);
                refused(
                    &w("remove empty"),
                    fs.remove(&empty, RemoveKind::EmptyDir).await,
                );
                refused(
                    &w("remove tree"),
                    fs.remove(&folder, RemoveKind::Recursive).await,
                );
                let plain = RenameFlags::empty();
                refused(&w("rename from"), fs.rename(&file, &real_new, plain).await);
                refused(&w("rename to"), fs.rename(&real, &new, plain).await);
                refused(&w("link from"), fs.link(&file, &real_new).await);
                refused(&w("link to"), fs.link(&real, &new).await);
                refused(&w("symlink"), fs.symlink("target", &new).await);
                refused(&w("set_meta"), fs.set_meta(&file, &patch).await);
                refused(&w("watch"), fs.watch(&folder));
                refused(
                    &w("copy from"),
                    fs.server_side_copy(&file, &real_new, &|_| true).await,
                );
                refused(
                    &w("copy to"),
                    fs.server_side_copy(&real, &new, &|_| true).await,
                );
                refused(&w("sync"), fs.sync(&file).await);
                refused(&w("sync_published"), fs.sync_published(&file).await);
                refused(&w("confirm_flushed"), fs.confirm_flushed(&file).await);
                refused(&w("sync_fs"), fs.sync_fs(&folder).await);
                refused(&w("sync_handle"), fs.sync_handle(&file).await);
                refused(&w("device_of"), fs.device_of(&file).await);
                refused(&w("entry_identity"), fs.entry_identity(&file).await);
                refused(&w("probe"), LocalFs.probe_fs_properties(&folder));
            }
        }
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn constructs_as_boxed_and_arced_trait_object() {
        let _boxed: Box<dyn FileSystem> = Box::new(LocalFs);
        let _arced: Arc<dyn FileSystem> = Arc::new(LocalFs);
    }

    #[tokio::test]
    async fn read_dir_end_to_end_through_the_trait() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"hi").unwrap();
        let root = VPath::local(UnixPathBuf::new(dir.path().to_str().unwrap()).unwrap());
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let mut stream = fs.read_dir(&root, ListOpts::names_only());
        let mut names = vec![];
        while let Some(chunk) = stream.next().await {
            for e in chunk.unwrap() {
                names.push(e.name);
            }
        }
        assert_eq!(names, vec!["a.txt".to_string()]);
    }

    #[tokio::test]
    async fn stat_reports_size_and_kind() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"hello").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let md = fs.stat(&vp(&dir, "a.txt"), false).await.unwrap();
        assert_eq!(md.size, 5);
        assert_eq!(md.kind, duet_types::EntryKind::File);
    }

    #[tokio::test]
    async fn stat_missing_path_is_not_found() {
        let dir = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let err = fs.stat(&vp(&dir, "missing"), false).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn create_dir_then_remove_round_trips() {
        let dir = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let target = vp(&dir, "newdir");
        fs.create_dir(&target, None).await.unwrap();
        assert!(dir.path().join("newdir").is_dir());
        fs.remove(&target, RemoveKind::EmptyDir).await.unwrap();
        assert!(!dir.path().join("newdir").exists());
    }

    #[tokio::test]
    async fn rename_moves_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("old.txt"), b"x").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        fs.rename(
            &vp(&dir, "old.txt"),
            &vp(&dir, "new.txt"),
            RenameFlags::empty(),
        )
        .await
        .unwrap();
        assert!(!dir.path().join("old.txt").exists());
        assert!(dir.path().join("new.txt").exists());
    }

    #[tokio::test]
    async fn rename_no_replace_conflicts_on_existing_destination() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"b").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let err = fs
            .rename(
                &vp(&dir, "a.txt"),
                &vp(&dir, "b.txt"),
                RenameFlags::NO_REPLACE,
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Conflict);
    }

    #[tokio::test]
    async fn link_creates_a_second_name_for_the_same_inode() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"shared content").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);

        fs.link(&vp(&dir, "a.txt"), &vp(&dir, "b.txt"))
            .await
            .unwrap();

        let a_meta = std::fs::metadata(dir.path().join("a.txt")).unwrap();
        let b_meta = std::fs::metadata(dir.path().join("b.txt")).unwrap();
        assert_eq!(
            a_meta.ino(),
            b_meta.ino(),
            "both names must resolve to the same inode"
        );
        assert_eq!(a_meta.nlink(), 2);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "shared content"
        );

        // Writing through either name must be visible through the other --
        // they share one inode, not two copies of the same bytes.
        std::fs::write(dir.path().join("a.txt"), b"changed").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "changed"
        );
    }

    #[tokio::test]
    async fn link_reports_not_found_for_a_missing_source() {
        let dir = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let err = fs
            .link(&vp(&dir, "missing.txt"), &vp(&dir, "b.txt"))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn link_reports_conflict_for_an_existing_destination() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"b").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let err = fs
            .link(&vp(&dir, "a.txt"), &vp(&dir, "b.txt"))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Conflict);
    }

    /// The defining property of `symlink` versus `link`: the target is
    /// stored verbatim and never validated, so a *relative*, *nonexistent*
    /// target must succeed and must round-trip byte-for-byte.
    #[tokio::test]
    async fn symlink_creates_a_link_pointing_at_the_given_target() {
        let dir = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);

        fs.symlink("../nonexistent-sibling", &vp(&dir, "dangling"))
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_link(dir.path().join("dangling")).unwrap(),
            std::path::Path::new("../nonexistent-sibling"),
            "the target must be stored exactly as given, not resolved or rewritten"
        );
        assert!(
            !dir.path().join("dangling").exists(),
            "`exists()` follows the link -- a deliberately dangling symlink is still a success"
        );
        assert!(dir.path().join("dangling").symlink_metadata().is_ok());
    }

    /// `lstat` semantics (`follow: false`) must report the link itself, not
    /// whatever it points at -- the property directory listings and
    /// `nav.follow_symlink` already depend on everywhere.
    #[tokio::test]
    async fn symlink_stats_as_a_symlink_without_following_it() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("real.txt"), b"target content").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let link_path = vp(&dir, "alias.txt");

        fs.symlink("real.txt", &link_path).await.unwrap();

        let lstat = fs.stat(&link_path, false).await.unwrap();
        assert_eq!(lstat.kind, duet_types::EntryKind::Symlink);
        // Sanity check the other direction: with `follow: true` the very
        // same path resolves through to the regular file it names.
        let stat = fs.stat(&link_path, true).await.unwrap();
        assert_eq!(stat.kind, duet_types::EntryKind::File);
        assert_eq!(stat.size, 14);
    }

    #[tokio::test]
    async fn symlink_reports_conflict_for_an_existing_link_path() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("taken"), b"x").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let err = fs
            .symlink("whatever", &vp(&dir, "taken"))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Conflict);
    }

    #[tokio::test]
    async fn symlink_reports_not_found_when_the_parent_directory_is_missing() {
        let dir = TempDir::new().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let err = fs
            .symlink("whatever", &vp(&dir, "no-such-dir/link"))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert_eq!(
            err.path(),
            Some(&vp(&dir, "no-such-dir/link")),
            "the error must be attributed to the link path being created, not the target"
        );
    }

    #[tokio::test]
    async fn server_side_copy_on_tmpfs_copies_content() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("src.txt"), b"copy me").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let outcome = fs
            .server_side_copy(&vp(&dir, "src.txt"), &vp(&dir, "dst.txt"), &|_| false)
            .await
            .unwrap();
        match outcome {
            CopyOutcome::Copied { bytes, reflinked } => {
                assert_eq!(bytes, 7);
                // tmpfs does not implement FICLONE (confirmed by
                // local::probe::tests::probes_tmpfs_correctly); this must
                // have gone through the copy_file_range fallback.
                assert!(!reflinked);
            }
            other => panic!("expected an accelerated copy on tmpfs, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(dir.path().join("dst.txt")).unwrap(),
            b"copy me"
        );
    }

    #[tokio::test]
    async fn server_side_copy_conflicts_when_destination_exists() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("src.txt"), b"x").unwrap();
        std::fs::write(dir.path().join("dst.txt"), b"already here").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFs);
        let err = fs
            .server_side_copy(&vp(&dir, "src.txt"), &vp(&dir, "dst.txt"), &|_| false)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Conflict);
        assert_eq!(
            std::fs::read(dir.path().join("dst.txt")).unwrap(),
            b"already here"
        );
    }

    #[tokio::test]
    async fn sync_fs_flushes_a_trusted_filesystem_and_names_a_missing_path() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"data").unwrap();
        let fs = LocalFs;
        // `$TMPDIR` is tmpfs or ext4 on every machine this suite runs on,
        // both trusted, on a kernel newer than 5.8.
        let dev = std::fs::metadata(dir.path()).unwrap().dev();
        assert_eq!(
            fs.sync_fs(&vp(&dir, "a.txt")).await.unwrap(),
            SyncFsOutcome::Synced { device: Some(dev) }
        );
        let root = VPath::local(UnixPathBuf::new(dir.path().to_str().unwrap()).unwrap());
        assert_eq!(
            fs.sync_fs(&root).await.unwrap(),
            SyncFsOutcome::Synced { device: Some(dev) }
        );
        let handle = fs.sync_handle(&vp(&dir, "a.txt")).await.unwrap().unwrap();
        handle.start_writeback();
        handle.sync_data().unwrap();
        assert!(fs.sync_handle(&vp(&dir, "missing")).await.is_err());
        assert!(fs.pending_writeback_bytes().is_some());
        assert!(fs.pending_writeback_upper_bound().is_some());
        let err = fs.sync_fs(&vp(&dir, "missing")).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn sync_follows_a_symlink_only_to_a_directory() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::fs::write(dir.path().join("file"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("to-dir")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("file"), dir.path().join("to-file")).unwrap();
        let fs = LocalFs;
        fs.sync(&vp(&dir, "to-dir")).await.unwrap();
        assert!(matches!(
            fs.sync_fs(&vp(&dir, "to-dir")).await.unwrap(),
            SyncFsOutcome::Synced { device: Some(_) }
        ));
        assert!(fs.sync(&vp(&dir, "to-file")).await.is_err());
        assert!(fs.sync_fs(&vp(&dir, "to-file")).await.is_err());
    }

    #[test]
    fn the_open_file_limit_is_raised_to_the_hard_limit() {
        let (before, after) = raise_open_file_limit().unwrap();
        assert!(after >= before);
        let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
        if let (Some(soft), Some(hard)) = (limit.current, limit.maximum) {
            assert_eq!(soft, hard);
        }
    }

    #[test]
    fn kernel_release_parsing_needs_both_major_and_minor() {
        assert!(release_at_least("6.18.63-3-MANJARO", (5, 8)));
        assert!(release_at_least("5.8.0", (5, 8)));
        assert!(!release_at_least("5.7.19-generic", (5, 8)));
        assert!(!release_at_least("4.19.0", (5, 8)));
        assert!(!release_at_least("garbage", (5, 8)));
        assert!(!release_at_least("6", (5, 8)));
    }

    #[test]
    fn only_known_filesystems_are_trusted_with_syncfs() {
        assert!(syncfs_is_trusted_on(0xEF53)); // ext4
        assert!(syncfs_is_trusted_on(0x9123_683e)); // btrfs
        assert!(syncfs_is_trusted_on(0x0102_1994)); // tmpfs
        assert!(!syncfs_is_trusted_on(0x6969)); // NFS
        assert!(!syncfs_is_trusted_on(0x6573_5546)); // FUSE
        assert!(syncfs_is_trusted_on(0x4d44)); // FAT
        assert!(syncfs_is_trusted_on(0x2011_BAB0)); // exFAT
        assert!(!syncfs_is_trusted_on(0x7366_746e)); // NTFS
    }

    /// `$TMPDIR` is tmpfs on a workstation but the ext4 root disk on a CI
    /// runner, so this probes `/dev/shm` (tmpfs on every mainstream Linux)
    /// and skips loudly if even that isn't one -- same helper as
    /// `probe::tests::tmpfs_tempdir`.
    #[test]
    fn probe_fs_properties_reports_tmpfs() {
        let Ok(dir) = TempDir::new_in("/dev/shm") else {
            eprintln!("skipping probe_fs_properties_reports_tmpfs: no /dev/shm");
            return;
        };
        let root = VPath::local(UnixPathBuf::new(dir.path().to_str().unwrap()).unwrap());
        let fs = LocalFs;
        let props = fs.probe_fs_properties(&root).unwrap();
        if props.kind != crate::local::FsKind::Tmpfs {
            eprintln!("skipping probe_fs_properties_reports_tmpfs: /dev/shm is not tmpfs here");
            return;
        }
        assert_eq!(props.kind, crate::local::FsKind::Tmpfs);
    }
}
