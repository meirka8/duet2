//! `BlockingSource` — a synchronous `Read + Seek` over a container's async
//! reader, for providers built on blocking parser libraries (`zip`,
//! `sevenz-rust2`, `cdfs`, ...).

use std::cell::Cell;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use duet_types::{ErrorKind, Result, VfsError};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::runtime::Handle;

use super::provider::{CancelToken, MountSource, OpenPhase, OpenProgress};
use crate::AsyncReadSeek;

thread_local! {
    /// Set while a [`BlockingSource::run`] closure runs on this thread.
    static IN_RUN: Cell<bool> = const { Cell::new(false) };
}

/// The marker inside the `io::Error` a cancelled [`BlockingSource`]
/// returns. Deliberately not `io::ErrorKind::Interrupted`, which
/// `read_exact`, `read_to_end`, `io::copy` and most parsers retry forever.
#[derive(Debug)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("opening the archive was cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Adapts a container reader for a blocking parser.
///
/// The only way to get one is [`BlockingSource::run`], which opens the
/// container, moves to the runtime's blocking pool and calls the parser
/// there: every `read`/`seek` blocks that pool thread on the async reader.
/// Outside `run` (on an async task, where blocking would deadlock or
/// panic) `read`/`seek` return an error instead.
///
/// A nested mount whose parent is itself served by a blocking provider
/// occupies one blocking-pool thread per nesting level while it reads
/// (bounded by `vfs.max_nesting`).
///
/// Cancellation (`MountOptions::cancel`) does not interrupt a read in
/// progress; every later `read`/`seek` fails with an error the parser
/// cannot mistake for a retryable one, and `run` reports the whole open as
/// cancelled (`ErrorKind::Retryable`). Dropping the future `run` returns
/// (the user left the archive mid-open) has the same effect on the parse
/// still running on the pool, without cancelling the caller's token.
pub struct BlockingSource {
    inner: Box<dyn AsyncReadSeek>,
    handle: Handle,
    cancel: CancelToken,
    /// Set when the `run` future is dropped before the parse finished.
    abandoned: Arc<AtomicBool>,
    /// Told the furthest byte read (`MountOptions::progress`).
    progress: Option<OpenProgress>,
    /// Where the next read starts.
    pos: u64,
    /// The open counts as going on until `inner` is closed (so declared
    /// after it).
    _busy: Option<super::BusyGuard>,
}

/// Marks the parse abandoned unless `run` saw it finish.
struct AbandonOnDrop {
    flag: Arc<AtomicBool>,
    finished: bool,
}

impl Drop for AbandonOnDrop {
    fn drop(&mut self) {
        if !self.finished {
            self.flag.store(true, Ordering::SeqCst);
        }
    }
}

/// Clears `IN_RUN` when the parser returns or panics, so a pool thread
/// is never left marked as inside `run`.
struct InRunScope;

impl InRunScope {
    fn enter() -> Self {
        IN_RUN.with(|f| f.set(true));
        InRunScope
    }
}

impl Drop for InRunScope {
    fn drop(&mut self) {
        IN_RUN.with(|f| f.set(false));
    }
}

impl BlockingSource {
    /// Opens `src`'s container and runs `parse` on it on the blocking pool.
    /// Errors the parser makes from this source's `io::Error`s should go
    /// through [`Self::io_error`]; whatever `parse` returns, an open
    /// cancelled meanwhile is reported as cancelled.
    pub async fn run<T, F>(src: &MountSource, parse: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut BlockingSource) -> Result<T> + Send + 'static,
    {
        src.options.cancel.check()?;
        // It was a regular file a moment ago; a FIFO is not waited for.
        let inner = src.fs.open_regular(&src.path).await?.ok_or_else(|| {
            Box::new(
                VfsError::new(
                    ErrorKind::Retryable,
                    "the archive is no longer a regular file; open it again",
                )
                .with_path(src.path.clone()),
            )
        })?;
        let handle = Handle::current();
        let cancel = src.options.cancel.clone();
        let abandoned = Arc::new(AtomicBool::new(false));
        let mut guard = AbandonOnDrop {
            flag: abandoned.clone(),
            finished: false,
        };
        let progress = src.options.progress.clone();
        if let Some(p) = &progress {
            p.begin(OpenPhase::Reading, src.size);
        }
        let mut source = BlockingSource {
            inner,
            handle: handle.clone(),
            cancel: cancel.clone(),
            abandoned,
            progress,
            pos: 0,
            _busy: src.options.busy.clone(),
        };
        let joined = handle
            .spawn_blocking(move || {
                let _scope = InRunScope::enter();
                parse(&mut source)
            })
            .await;
        guard.finished = true;
        let result = joined.map_err(|e| {
            Box::new(VfsError::new(
                ErrorKind::Fatal,
                super::errand::why_not_read(&e),
            ))
        })?;
        match result {
            Err(_) if cancel.is_cancelled() => Err(Self::io_error(io::Error::other(Cancelled))),
            other => other,
        }
    }

    /// Converts an `io::Error` from this source (or a parser wrapping one)
    /// into a `VfsError`, keeping cancellation recognisable.
    pub fn io_error(e: io::Error) -> Box<VfsError> {
        if e.get_ref().is_some_and(|inner| inner.is::<Cancelled>()) {
            return Box::new(VfsError::new(
                ErrorKind::Retryable,
                "opening the archive was cancelled",
            ));
        }
        Box::new(VfsError::from_io(e))
    }

    /// Tells whether anybody still waits for the parse: for work between
    /// two reads that takes long. Every read checks by itself.
    pub fn cancel_probe(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let (cancel, abandoned) = (self.cancel.clone(), self.abandoned.clone());
        move || cancel.is_cancelled() || abandoned.load(Ordering::SeqCst)
    }

    /// The error of an open that was cancelled, as every read gives it.
    pub fn cancelled_error() -> Box<VfsError> {
        Self::io_error(io::Error::other(Cancelled))
    }

    fn check(&self) -> io::Result<()> {
        if !IN_RUN.with(|f| f.get()) {
            return Err(io::Error::other(
                "BlockingSource used outside BlockingSource::run",
            ));
        }
        if self.cancel.is_cancelled() || self.abandoned.load(Ordering::SeqCst) {
            return Err(io::Error::other(Cancelled));
        }
        Ok(())
    }
}

impl Read for BlockingSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        let BlockingSource { inner, handle, .. } = self;
        let n = handle.block_on(inner.read(buf))?;
        self.pos += n as u64;
        if let Some(p) = &self.progress {
            p.reached(self.pos);
        }
        Ok(n)
    }
}

impl Seek for BlockingSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.check()?;
        let BlockingSource { inner, handle, .. } = self;
        self.pos = handle.block_on(inner.seek(pos))?;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use duet_types::{MountId, UnixPathBuf, VPath};

    use super::*;
    use crate::FileSystem;
    use crate::memfs::MemFs;
    use crate::mount::MountOptions;

    fn source(data: &[u8], options: MountOptions) -> MountSource {
        let fs = MemFs::new();
        fs.put("/c", data);
        MountSource {
            id: MountId::local(),
            fs: Arc::new(fs) as Arc<dyn FileSystem>,
            path: VPath::local(UnixPathBuf::new("/c").unwrap()),
            size: data.len() as u64,
            spilled: false,
            confidential: false,
            options,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn reads_and_seeks_inside_run() {
        let src = source(b"0123456789", MountOptions::default());
        let out = BlockingSource::run(&src, |r| {
            r.seek(SeekFrom::Start(6))
                .map_err(BlockingSource::io_error)?;
            let mut s = String::new();
            r.read_to_string(&mut s).map_err(BlockingSource::io_error)?;
            Ok(s)
        })
        .await
        .unwrap();
        assert_eq!(out, "6789");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn progress_is_the_furthest_byte_read_and_a_seek_alone_is_none() {
        let progress = OpenProgress::new();
        let options = MountOptions {
            progress: Some(progress.clone()),
            ..MountOptions::default()
        };
        assert_eq!(progress.get(), None);
        let src = source(&[1u8; 100], options);
        let seen = progress.clone();
        BlockingSource::run(&src, move |r| {
            let at = || seen.get().unwrap();
            assert_eq!(
                (at().phase, at().done, at().total),
                (OpenPhase::Reading, 0, 100)
            );
            let mut ten = [0u8; 10];
            r.read_exact(&mut ten).map_err(BlockingSource::io_error)?;
            assert_eq!(at().done, 10);
            r.seek(SeekFrom::Start(50))
                .map_err(BlockingSource::io_error)?;
            assert_eq!(at().done, 10, "nothing was read there yet");
            r.read_exact(&mut ten).map_err(BlockingSource::io_error)?;
            assert_eq!(at().done, 60);
            r.seek(SeekFrom::Start(0))
                .map_err(BlockingSource::io_error)?;
            r.read_exact(&mut ten).map_err(BlockingSource::io_error)?;
            assert_eq!(at().done, 60, "reading back is not going back");
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn cancellation_stops_read_exact_and_read_to_end_instead_of_spinning() {
        let options = MountOptions::default();
        let cancel = options.cancel.clone();
        let src = source(&[1u8; 64], options);
        let err = BlockingSource::run(&src, move |r| {
            let mut four = [0u8; 4];
            r.read_exact(&mut four).map_err(BlockingSource::io_error)?;
            cancel.cancel();
            let e = r.read_exact(&mut four).unwrap_err();
            assert_ne!(e.kind(), io::ErrorKind::Interrupted);
            let mut rest = Vec::new();
            let e = r.read_to_end(&mut rest).unwrap_err();
            assert_ne!(e.kind(), io::ErrorKind::Interrupted);
            assert_eq!(BlockingSource::io_error(e).kind(), ErrorKind::Retryable);
            // A parser that maps the error to something else is still
            // reported as cancelled by `run`.
            Err::<(), _>(Box::new(VfsError::new(ErrorKind::Fatal, "parser gave up")))
        })
        .await
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Retryable);
        assert!(err.to_string().contains("cancelled"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_open_stops_the_blocking_parse() {
        let options = MountOptions::default();
        let token = options.cancel.clone();
        let src = source(&[7u8; 16], options);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            BlockingSource::run(&src, move |r| {
                started_tx.send(()).unwrap();
                // A parser that keeps reading until its source fails.
                let mut b = [0u8; 1];
                let e = loop {
                    match r.read(&mut b) {
                        Ok(_n) => continue,
                        Err(e) => break e,
                    }
                };
                done_tx.send(BlockingSource::io_error(e).kind()).unwrap();
                Ok(())
            })
            .await
        });
        tokio::task::spawn_blocking(move || started_rx.recv().unwrap())
            .await
            .unwrap();
        task.abort();
        let kind = tokio::task::spawn_blocking(move || done_rx.recv().unwrap())
            .await
            .unwrap();
        assert_eq!(
            kind,
            ErrorKind::Retryable,
            "the parse saw the open abandoned"
        );
        assert!(!token.is_cancelled(), "the caller's token is left alone");
    }

    #[test]
    fn a_panicking_parser_does_not_leave_the_pool_thread_marked() {
        // One blocking thread, so the second task runs where the first
        // panicked.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let src = source(b"x", MountOptions::default());
            let err = BlockingSource::run(&src, |_| -> Result<()> { panic!("parser bug") })
                .await
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Fatal);
            // It can have names out of the archive.
            assert!(!err.to_string().contains("parser bug"), "{err}");
            let marked = tokio::task::spawn_blocking(|| IN_RUN.with(|f| f.get()))
                .await
                .unwrap();
            assert!(!marked, "IN_RUN left set after a panic");
        });
    }

    #[tokio::test]
    async fn outside_run_reads_fail_instead_of_panicking() {
        let mut s = BlockingSource {
            inner: Box::new(std::io::Cursor::new(vec![0u8; 4])),
            handle: Handle::current(),
            cancel: CancelToken::new(),
            abandoned: Arc::new(AtomicBool::new(false)),
            progress: None,
            pos: 0,
            _busy: None,
        };
        let e = s.read(&mut [0u8; 4]).unwrap_err();
        assert!(e.to_string().contains("outside"), "{e}");
        assert!(s.seek(SeekFrom::Start(0)).is_err());
    }
}
