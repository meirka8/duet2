//! T-3.1.4 — `AsyncReadSeek`/`AsyncWriteCommit` for `LocalFs`.
//!
//! Reads are a thin poll-based wrapper over `std::fs::File` (see the
//! `local` module doc comment on the blocking-in-async-facade
//! architecture this whole crate uses — the actual thread-offload
//! decision belongs to the caller/shell layer, this module's job is only
//! to make the blocking calls it does make go through the T-3.1.6 guard).
//!
//! Writes implement design.md §9.3's crash-safety journal contract
//! directly (`docs/crash-safety.md`, cross-referenced in the doc comments
//! below): `open_write` never touches the destination path at all — it
//! creates a `.duet-partial-<rand>-<name>` sibling (exclusive create,
//! `O_EXCL`) in the same directory and writes there. Only
//! [`AsyncWriteCommit::commit`] ever touches the destination, via a single
//! `renameat2` that atomically publishes the finished write — the
//! `.duet-partial-*` naming convention and the "never write the
//! destination directly" rule together are exactly what makes "an
//! interrupted write leaves either the old file intact or a clearly
//! -marked partial file" (FR-OPS-07) hold *by construction*: a process
//! killed at any point before `commit` runs has, by definition, not yet
//! called the one function that ever touches `dest_path`.

use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_trait::async_trait;
use duet_types::{ErrorKind, Result, VPath, VfsError};
use rustix::fs::{self, AtFlags, FileType, Mode as RustixMode, OFlags};
use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};

use super::beneath::Loc;
use super::guard;
use super::pathutil::{partial_sibling_name, rustix_err};
use crate::{AsyncWriteCommit, CommitOutcome, Mode, WriteOpts};

/// The read handle `LocalFs::open_read` returns.
pub struct LocalFile {
    file: std::fs::File,
    pending_seek: Option<io::Result<u64>>,
}

impl LocalFile {
    pub(super) fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.file)
    }
}

impl AsyncRead for LocalFile {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        guard::assert_not_ui_thread();
        use std::io::Read;
        let this = self.get_mut();
        match this.file.read(buf.initialize_unfilled()) {
            Ok(n) => {
                buf.advance(n);
                Poll::Ready(Ok(()))
            }
            Err(e) => Poll::Ready(Err(e)),
        }
    }
}

impl AsyncSeek for LocalFile {
    fn start_seek(self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        guard::assert_not_ui_thread();
        use std::io::Seek;
        let this = self.get_mut();
        this.pending_seek = Some(this.file.seek(position));
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        let this = self.get_mut();
        match this.pending_seek.take() {
            Some(r) => Poll::Ready(r),
            None => {
                use std::io::Seek;
                Poll::Ready(this.file.stream_position())
            }
        }
    }
}

/// Opens `p` for reading. Rejects directories up front (`Conflict`,
/// matching `FileSystem::open_read`'s documented `EISDIR` behaviour)
/// rather than deferring to the first `read()` call's error, since a
/// directory opens successfully on Linux (`O_RDONLY` with no `O_DIRECTORY`
/// requirement) and only fails once actually read from.
///
/// `at` says where `p` is acted on (by path, or beneath a job's root:
/// `local::beneath`).
///
/// Beneath a root (a job's read) a symlink in the last component is not
/// followed but refused: a job reads only regular files it listed as
/// such (it copies a link as a link), so a link there was swapped in since
/// and could point anywhere -- at a file only the user may read.
pub fn open_read(at: &Loc, p: &VPath) -> Result<LocalFile> {
    guard::assert_not_ui_thread();
    // Beneath a root also `O_NONBLOCK`, cleared once the open is known to
    // be of a regular file: a FIFO swapped in for a listed file would
    // otherwise block the open, and the job, until a writer came.
    let (stat_flags, nofollow) = if at.is_beneath() {
        (
            AtFlags::SYMLINK_NOFOLLOW,
            OFlags::NOFOLLOW | OFlags::NONBLOCK,
        )
    } else {
        (AtFlags::empty(), OFlags::empty())
    };
    let st =
        fs::statat(at.dirfd(), at.name(), stat_flags).map_err(|e| rustix_err("statat", p, e))?;
    if matches!(FileType::from_raw_mode(st.st_mode), FileType::Symlink) {
        return Err(super::beneath::refused_symlink(p));
    }
    if matches!(FileType::from_raw_mode(st.st_mode), FileType::Directory) {
        return Err(Box::new(
            VfsError::new(
                ErrorKind::Conflict,
                "open_read: is a directory; use read_dir instead",
            )
            .with_path(p.clone()),
        ));
    }
    let fd = fs::openat(
        at.dirfd(),
        at.name(),
        OFlags::RDONLY | OFlags::CLOEXEC | nofollow,
        RustixMode::empty(),
    )
    .map_err(|e| match e {
        rustix::io::Errno::LOOP if at.is_beneath() => super::beneath::refused_symlink(p),
        e => rustix_err("open", p, e),
    })?;
    if at.is_beneath() {
        super::beneath::regular_file_blocking(&fd, p)?;
    }
    let file = std::fs::File::from(fd);
    Ok(LocalFile {
        file,
        pending_seek: None,
    })
}

/// Opens `p` for reading if it is a regular file, `None` if it is anything
/// else (`FileSystem::open_regular`). Never waits for the writer of a FIFO
/// and never opens a device, whatever `p` becomes meanwhile: the entry is
/// first held by an `O_PATH` descriptor, which opens nothing, and once that
/// is known to be a regular file, that very file is opened through it (and
/// compared: anything else behind the descriptor's name is refused).
///
/// The open itself is an ordinary blocking one: with `O_NONBLOCK` a file
/// somebody holds a write lease on (Samba, for an oplock) fails with
/// `EAGAIN` instead of waiting until the holder lets go.
///
/// Beneath a root a symlink is refused, as by [`open_read`].
pub fn open_regular(at: &Loc, p: &VPath) -> Result<Option<LocalFile>> {
    open_regular_via(at, p, "/proc/self/fd")
}

/// [`open_regular`], with the folder of this process's descriptors.
pub(super) fn open_regular_via(at: &Loc, p: &VPath, fds: &str) -> Result<Option<LocalFile>> {
    guard::assert_not_ui_thread();
    let nofollow = if at.is_beneath() {
        OFlags::NOFOLLOW
    } else {
        OFlags::empty()
    };
    let entry = fs::openat(
        at.dirfd(),
        at.name(),
        OFlags::PATH | OFlags::CLOEXEC | nofollow,
        RustixMode::empty(),
    )
    .map_err(|e| rustix_err("open", p, e))?;
    let st = fs::fstat(&entry).map_err(|e| rustix_err("fstat", p, e))?;
    match FileType::from_raw_mode(st.st_mode) {
        FileType::RegularFile => {}
        FileType::Symlink => return Err(super::beneath::refused_symlink(p)),
        _ => return Ok(None),
    }
    let file = match fs::openat(
        fs::CWD,
        format!("{fds}/{}", entry.as_raw_fd()),
        OFlags::RDONLY | OFlags::CLOEXEC,
        RustixMode::empty(),
    ) {
        Ok(fd) => fd,
        // No `/proc` here (a bare chroot).
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => {
            return open_regular_by_name(at, p, nofollow);
        }
        Err(e) => return Err(rustix_err("open", p, e)),
    };
    // Something else mounted over `/proc` could lead anywhere.
    let opened = fs::fstat(&file).map_err(|e| rustix_err("fstat", p, e))?;
    if (opened.st_dev, opened.st_ino) != (st.st_dev, st.st_ino) {
        return Err(Box::new(
            VfsError::new(
                ErrorKind::Fatal,
                format!("refused: {fds} led to another file than the one asked for"),
            )
            .with_path(p.clone()),
        ));
    }
    Ok(Some(LocalFile {
        file: std::fs::File::from(file),
        pending_seek: None,
    }))
}

/// [`open_regular`] without `/proc`, for a `p` just seen to be a regular
/// file: opens it by name once more, `O_NONBLOCK` in case it is a FIFO by
/// now, and looks at what was opened. A file under a write lease is then
/// `Retryable` (the attempt has asked the holder to let go).
fn open_regular_by_name(at: &Loc, p: &VPath, nofollow: OFlags) -> Result<Option<LocalFile>> {
    let fd = match fs::openat(
        at.dirfd(),
        at.name(),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | nofollow,
        RustixMode::empty(),
    ) {
        Ok(fd) => fd,
        // A socket, or a device with nothing behind it, by now.
        Err(rustix::io::Errno::NXIO | rustix::io::Errno::NODEV) => return Ok(None),
        Err(rustix::io::Errno::LOOP) if at.is_beneath() => {
            return Err(super::beneath::refused_symlink(p));
        }
        Err(e) => return Err(rustix_err("open", p, e)),
    };
    let st = fs::fstat(&fd).map_err(|e| rustix_err("fstat", p, e))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Ok(None);
    }
    super::beneath::regular_file_blocking(&fd, p)?;
    Ok(Some(LocalFile {
        file: std::fs::File::from(fd),
        pending_seek: None,
    }))
}

/// The write handle `LocalFs::open_write` returns. See module doc comment
/// for the crash-safety argument this type exists to provide.
pub struct LocalWriteHandle {
    file: std::fs::File,
    /// The folder the staged file was created in; the publish renames
    /// within it, so a folder renamed or swapped for a symlink in the
    /// meantime cannot redirect it.
    dir: Arc<OwnedFd>,
    dest_name: PathBuf,
    temp_name: PathBuf,
    dest_vpath: VPath,
    /// `true` when `WriteOpts::fail_if_exists` was set: `commit` uses
    /// `RENAME_NOREPLACE` so the exclusivity check is atomic against the
    /// final publish, not a separate (racy) check-then-write.
    no_replace: bool,
    /// `WriteOpts::flushed_later`.
    flushed_later: bool,
    bytes_written: u64,
}

impl AsyncWrite for LocalWriteHandle {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        guard::assert_not_ui_thread();
        use std::io::Write;
        let this = self.get_mut();
        match this.file.write(buf) {
            Ok(n) => {
                this.bytes_written += n as u64;
                Poll::Ready(Ok(n))
            }
            Err(e) => Poll::Ready(Err(e)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        guard::assert_not_ui_thread();
        use std::io::Write;
        Poll::Ready(self.get_mut().file.flush())
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Nothing to release beyond an ordinary flush -- publishing
        // happens in `commit`, not on shutdown (see trait doc comment:
        // "there is no close()-and-forget path").
        self.poll_flush(_cx)
    }
}

#[async_trait]
impl AsyncWriteCommit for LocalWriteHandle {
    async fn commit(self: Box<Self>) -> Result<CommitOutcome> {
        guard::assert_not_ui_thread();
        let this = *self;
        // Later, by somebody else, only where that tells the same.
        let flush = match this.flushed_later {
            true => super::close::Flush::IfOnlyToldHere,
            false => super::close::Flush::Always,
        };
        if let Err(e) = super::close::close_staged(this.file, &this.dest_vpath, flush) {
            // As below: nothing names it.
            let _ = fs::unlinkat(&*this.dir, &this.temp_name, AtFlags::empty());
            return Err(e);
        }
        // T-10.2.1 crash point: the staged sibling is complete and durable
        // (unless `flushed_later`) but not yet published under the
        // destination name.
        crate::failpoint::hit("vfs.write.before_publish", 0);

        let published = if this.no_replace {
            super::norepl::rename_no_replace(
                &super::norepl::Names {
                    from_dir: this.dir.as_fd(),
                    from: &this.temp_name,
                    to_dir: this.dir.as_fd(),
                    to: &this.dest_name,
                },
                "renameat2(commit)",
                &this.dest_vpath,
            )
        } else {
            fs::renameat(&*this.dir, &this.temp_name, &*this.dir, &this.dest_name)
                .map_err(|e| rustix_err("renameat(commit)", &this.dest_vpath, e))
        };
        if let Err(e) = published {
            // Best-effort cleanup: don't leave the temp sibling behind.
            // Only that name goes, never what is at the destination.
            let _ = fs::unlinkat(&*this.dir, &this.temp_name, AtFlags::empty());
            return Err(e);
        }
        Ok(CommitOutcome {
            atomic: true,
            bytes_written: this.bytes_written,
        })
    }

    async fn abort(self: Box<Self>) -> Result<()> {
        guard::assert_not_ui_thread();
        let this = *self;
        drop(this.file);
        match fs::unlinkat(&*this.dir, &this.temp_name, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(e) => Err(rustix_err("unlinkat(abort)", &this.dest_vpath, e)),
        }
    }
}

/// Opens `p` for writing per `o` — see [`FileSystem::open_write`]'s
/// documented error buckets and the module doc comment for the crash
/// -safety contract this establishes.
///
/// [`FileSystem::open_write`]: crate::FileSystem::open_write
///
/// `at` says where `p` is acted on (by path, or beneath a job's root:
/// `local::beneath`).
pub fn open_write(at: &Loc, p: &VPath, o: WriteOpts) -> Result<LocalWriteHandle> {
    guard::assert_not_ui_thread();
    let Some((parent_fd, file_name)) = at.split(p)? else {
        return Err(Box::new(
            VfsError::new(ErrorKind::Fatal, "open_write: path has no parent (is root)")
                .with_path(p.clone()),
        ));
    };
    let file_name = file_name.as_os_str();

    if !o.create {
        fs::statat(&*parent_fd, file_name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| rustix_err("statat", p, e))?;
    } else if o.fail_if_exists
        && fs::statat(&*parent_fd, file_name, AtFlags::SYMLINK_NOFOLLOW).is_ok()
    {
        // Friendly up-front check; the real, race-free enforcement is
        // `RENAME_NOREPLACE` at commit time (see `no_replace` above) --
        // this just avoids doing the write at all when we can already
        // tell it's pointless.
        return Err(Box::new(
            VfsError::new(
                ErrorKind::Conflict,
                "open_write: destination already exists (fail_if_exists)",
            )
            .with_path(p.clone()),
        ));
    }

    let mode = RustixMode::from_raw_mode(o.mode.unwrap_or(Mode::DEFAULT_FILE).bits());
    let temp_name = partial_sibling_name(file_name);
    let temp_fd = fs::openat(
        &*parent_fd,
        temp_name.as_os_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        mode,
    )
    .map_err(|e| rustix_err("openat(temp create)", p, e))?;

    let file = std::fs::File::from(temp_fd);

    Ok(LocalWriteHandle {
        file,
        dest_name: PathBuf::from(file_name),
        temp_name: PathBuf::from(temp_name),
        dir: parent_fd,
        dest_vpath: p.clone(),
        no_replace: o.fail_if_exists,
        flushed_later: o.flushed_later,
        bytes_written: 0,
    })
}

#[cfg(test)]
mod tests {
    use duet_types::UnixPathBuf;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

    use super::*;

    fn vp(dir: &TempDir, name: &str) -> VPath {
        VPath::local(UnixPathBuf::new(&format!("{}/{}", dir.path().display(), name)).unwrap())
    }

    /// Like `Result::unwrap_err`, but doesn't require `T: Debug` -- neither
    /// `LocalFile` nor `LocalWriteHandle` implement it (matching
    /// `crate::null`'s tests, which needed the same helper for the same
    /// reason: `Box<dyn AsyncReadSeek>`/`Box<dyn AsyncWriteCommit>` in the
    /// real trait aren't `Debug` either).
    fn expect_err<T>(r: Result<T>) -> Box<VfsError> {
        match r {
            Ok(_) => panic!("expected Err, got Ok"),
            Err(e) => e,
        }
    }

    /// Nothing names the staged file: it goes with a commit that fails.
    #[tokio::test]
    async fn a_commit_whose_flush_fails_leaves_no_staged_file() {
        let dir = TempDir::new().unwrap();
        let p = vp(&dir, "out.txt");
        let staged = || std::fs::read_dir(dir.path()).unwrap().count();
        let open = || {
            open_write(
                &crate::local::beneath::Roots::new(&[]).resolve(&p).unwrap(),
                &p,
                WriteOpts::default(),
            )
        };
        let mut handle = open().unwrap();
        handle.write_all(b"content").await.unwrap();
        assert_eq!(staged(), 1);
        // (What cannot be flushed.)
        handle.file = std::fs::File::open("/dev/null").unwrap();
        expect_err(Box::new(handle).commit().await);
        assert_eq!(staged(), 0);
    }

    /// The caller does it, for many files at once.
    #[tokio::test]
    async fn a_commit_that_is_flushed_later_does_not_flush() {
        let dir = TempDir::new().unwrap();
        let p = vp(&dir, "out.txt");
        let opts = WriteOpts::create_new().with_flushed_later(true);
        let mut handle = open_write(&Loc::by_path(&p).unwrap(), &p, opts).unwrap();
        handle.write_all(b"content").await.unwrap();
        // (What cannot be flushed.)
        handle.file = std::fs::File::open("/dev/null").unwrap();
        Box::new(handle).commit().await.unwrap();
        let written = std::fs::read(dir.path().join("out.txt")).unwrap();
        assert_eq!(written, b"content");
    }

    /// But where nobody else may be told of an error, at the close or only at a
    /// flush, this asks.
    #[tokio::test]
    async fn a_commit_that_is_flushed_later_hears_what_only_it_is_told() {
        let dir = TempDir::new().unwrap();
        for told in [
            crate::failpoint::LATE_ERRORS,
            crate::failpoint::LATE_AT_FSYNC,
        ] {
            let drive = dir.path().join(told);
            std::fs::create_dir(&drive).unwrap();
            for (name, is_lost) in [("lost-EIO", true), ("lost-EINTR", true), ("kept", false)] {
                let p =
                    VPath::local(UnixPathBuf::from_os_lossy(drive.join(name).as_os_str()).unwrap());
                let opts = WriteOpts::overwrite().with_flushed_later(true);
                std::fs::write(drive.join(name), b"old").unwrap();
                let mut handle = open_write(&Loc::by_path(&p).unwrap(), &p, opts).unwrap();
                handle.write_all(b"new").await.unwrap();
                let done = Box::new(handle).commit().await;
                let what = format!("{told}, {name}");
                match done {
                    Ok(_) => assert!(!is_lost, "{what}"),
                    Err(e) => assert!(is_lost && crate::local::was_not_kept(&e), "{what}: {e}"),
                }
                let expected: &[u8] = if is_lost { b"old" } else { b"new" };
                assert_eq!(std::fs::read(drive.join(name)).unwrap(), expected, "{what}");
            }
            let left = std::fs::read_dir(&drive).unwrap().count();
            assert_eq!(left, 3, "{told}: a scratch file is left");
        }
    }

    #[tokio::test]
    async fn write_then_commit_publishes_atomically() {
        let dir = TempDir::new().unwrap();
        let target = vp(&dir, "out.txt");
        let mut handle = open_write(
            &Loc::by_path(&target).unwrap(),
            &target,
            WriteOpts::overwrite(),
        )
        .unwrap();
        handle.write_all(b"hello world").await.unwrap();
        let outcome = Box::new(handle).commit().await.unwrap();
        assert!(outcome.atomic);
        assert_eq!(outcome.bytes_written, 11);
        assert_eq!(
            std::fs::read(dir.path().join("out.txt")).unwrap(),
            b"hello world"
        );
        // No stray partial file left behind after a successful commit.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(".duet-partial-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "leftover partial files: {leftovers:?}"
        );
    }

    /// T-3.1.4 AC: "a killed write ... leaves the original file intact and
    /// a `.duet-partial-*` file behind." Simulates a `SIGKILL` (which
    /// never runs `Drop`) via `mem::forget` on a handle that has written
    /// partial data but never called `commit`/`abort` -- exactly the state
    /// a real kill -9 mid-write leaves behind, since a killed process runs
    /// no destructors either.
    #[tokio::test]
    async fn killed_write_leaves_original_intact_and_partial_marked() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("out.txt"), b"ORIGINAL CONTENT").unwrap();
        let target = vp(&dir, "out.txt");

        let mut handle = open_write(
            &Loc::by_path(&target).unwrap(),
            &target,
            WriteOpts::overwrite(),
        )
        .unwrap();
        handle
            .write_all(b"only some of the new bytes")
            .await
            .unwrap();
        // Simulate SIGKILL: no commit, no abort, no Drop side effects.
        std::mem::forget(handle);

        // The original destination is completely untouched.
        assert_eq!(
            std::fs::read(dir.path().join("out.txt")).unwrap(),
            b"ORIGINAL CONTENT"
        );
        // A .duet-partial-* sibling exists, holding the partial write.
        let partials: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(".duet-partial-"))
            .collect();
        assert_eq!(
            partials.len(),
            1,
            "expected exactly one partial file: {partials:?}"
        );
        let partial_content = std::fs::read(dir.path().join(&partials[0])).unwrap();
        assert_eq!(partial_content, b"only some of the new bytes");
    }

    #[tokio::test]
    async fn abort_removes_temp_file_leaves_original_intact() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("out.txt"), b"ORIGINAL").unwrap();
        let target = vp(&dir, "out.txt");
        let mut handle = open_write(
            &Loc::by_path(&target).unwrap(),
            &target,
            WriteOpts::overwrite(),
        )
        .unwrap();
        handle.write_all(b"discarded").await.unwrap();
        Box::new(handle).abort().await.unwrap();

        assert_eq!(
            std::fs::read(dir.path().join("out.txt")).unwrap(),
            b"ORIGINAL"
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(".duet-partial-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[tokio::test]
    async fn create_new_fails_if_exists_via_atomic_rename_noreplace() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("out.txt"), b"already here").unwrap();
        let target = vp(&dir, "out.txt");
        let err = expect_err(open_write(
            &Loc::by_path(&target).unwrap(),
            &target,
            WriteOpts::create_new(),
        ));
        assert_eq!(err.kind(), ErrorKind::Conflict);
    }

    #[tokio::test]
    async fn create_false_on_missing_destination_is_not_found() {
        let dir = TempDir::new().unwrap();
        let target = vp(&dir, "missing.txt");
        let err = expect_err(open_write(
            &Loc::by_path(&target).unwrap(),
            &target,
            WriteOpts {
                create: false,
                ..WriteOpts::overwrite()
            },
        ));
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn open_read_reads_full_contents_and_seeks() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("in.txt"), b"0123456789").unwrap();
        let mut file = open_read(
            &Loc::by_path(&vp(&dir, "in.txt")).unwrap(),
            &vp(&dir, "in.txt"),
        )
        .unwrap();
        let mut buf = String::new();
        file.read_to_string(&mut buf).await.unwrap();
        assert_eq!(buf, "0123456789");

        file.seek(io::SeekFrom::Start(3)).await.unwrap();
        let mut rest = String::new();
        file.read_to_string(&mut rest).await.unwrap();
        assert_eq!(rest, "3456789");
    }

    #[tokio::test]
    async fn open_read_on_directory_is_conflict() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        let err = expect_err(open_read(
            &Loc::by_path(&vp(&dir, "d")).unwrap(),
            &vp(&dir, "d"),
        ));
        assert_eq!(err.kind(), ErrorKind::Conflict);
    }

    #[tokio::test]
    async fn open_read_missing_file_is_not_found() {
        let dir = TempDir::new().unwrap();
        let err = expect_err(open_read(
            &Loc::by_path(&vp(&dir, "missing.txt")).unwrap(),
            &vp(&dir, "missing.txt"),
        ));
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }
}
