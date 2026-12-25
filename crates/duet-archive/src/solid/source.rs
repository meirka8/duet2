// SPDX-License-Identifier: MIT
//! The container as a blocking reader for decoders.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use duet_types::{ErrorKind, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::MountSource;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::runtime::Handle;

use super::budget::abandoned;

/// A `VfsError` as an `io::Error` that keeps what matters of its kind
/// (`Retryable` becomes `TimedOut`, which maps back to `Retryable` and
/// which no reader retries in a loop).
// Callers hold the `Box` every `Result` carries.
#[allow(clippy::boxed_local)]
pub fn vfs_to_io(e: Box<VfsError>) -> io::Error {
    let kind = match e.kind() {
        ErrorKind::NotFound => io::ErrorKind::NotFound,
        ErrorKind::Permission => io::ErrorKind::PermissionDenied,
        ErrorKind::Retryable => io::ErrorKind::TimedOut,
        ErrorKind::Memory => io::ErrorKind::OutOfMemory,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, *e)
}

/// The container read synchronously, from a blocking-pool thread.
pub struct SyncSource {
    inner: Box<dyn AsyncReadSeek>,
    handle: Handle,
}

impl SyncSource {
    /// Opens `src`'s container (the framework checks it is still the file
    /// that was indexed). Blocks: call from the blocking pool only.
    pub fn open(handle: &Handle, src: &MountSource) -> io::Result<Self> {
        let inner = handle
            .block_on(crate::container::open_container(src))
            .map_err(vfs_to_io)?;
        Ok(SyncSource {
            inner,
            handle: handle.clone(),
        })
    }
}

impl Read for SyncSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let SyncSource { inner, handle } = self;
        handle.block_on(inner.read(buf))
    }
}

impl Seek for SyncSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let SyncSource { inner, handle } = self;
        handle.block_on(inner.seek(pos))
    }
}

/// Whom a decoder works for: it goes from one reader to the next, and each
/// has a flag that says it is gone.
#[derive(Debug, Clone, Default)]
pub struct Caller(Arc<CallerState>);

#[derive(Debug, Default)]
struct CallerState {
    gone: Mutex<Option<Arc<AtomicBool>>>,
    /// Reads of the container since the flag was last looked at.
    reads: AtomicU32,
}

impl Caller {
    pub fn set(&self, gone: &Arc<AtomicBool>) {
        *self.0.gone.lock().unwrap_or_else(|e| e.into_inner()) = Some(gone.clone());
        self.looked();
    }

    pub fn gone(&self) -> bool {
        let gone = self.0.gone.lock().unwrap_or_else(|e| e.into_inner());
        gone.as_ref().is_some_and(|g| g.load(Ordering::Relaxed))
    }

    /// The decoder's output was checked for a caller that is gone.
    pub fn looked(&self) {
        self.0.reads.store(0, Ordering::Relaxed);
    }
}

/// The container, no longer read for a caller that is gone. A decoder can
/// take in any amount without giving anything out (empty zstd frames), so
/// checking its output is not enough.
pub struct Attended<R> {
    inner: R,
    caller: Caller,
    /// Reads still allowed since the last look at the output.
    grace: u32,
}

impl<R> Attended<R> {
    pub fn new(inner: R, caller: Caller, grace: u32) -> Self {
        Attended {
            inner,
            caller,
            grace,
        }
    }
}

impl<R: Read> Read for Attended<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let before = self.caller.0.reads.fetch_add(1, Ordering::Relaxed);
        if before >= self.grace && self.caller.gone() {
            return Err(abandoned());
        }
        self.inner.read(buf)
    }
}

impl<R: Seek> Seek for Attended<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// How often (in decompressed bytes) a read checks its cancel flag.
pub const CANCEL_GRAIN: usize = 64 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_read_for_a_caller_that_is_gone() {
        let caller = Caller::default();
        let mut r = Attended::new(io::repeat(1), caller.clone(), 2);
        let mut b = [0u8; 1];
        assert!((0..10).all(|_| r.read(&mut b).is_ok()), "nobody can go");
        let gone = Arc::new(AtomicBool::new(false));
        caller.set(&gone);
        assert!((0..10).all(|_| r.read(&mut b).is_ok()));
        gone.store(true, Ordering::Relaxed);
        assert!(r.read(&mut b).is_err());
        // Two more after each look at the output.
        caller.looked();
        assert_eq!(
            [(); 3].map(|()| r.read(&mut b).is_ok()),
            [true, true, false]
        );
        // The next one is served.
        caller.set(&Arc::default());
        assert!((0..10).all(|_| r.read(&mut b).is_ok()));
    }

    #[test]
    fn errors_keep_what_matters_on_the_way_through_a_nested_archive() {
        for kind in [
            ErrorKind::NotFound,
            ErrorKind::Permission,
            ErrorKind::Retryable,
            ErrorKind::Memory,
            ErrorKind::Fatal,
        ] {
            let e = vfs_to_io(Box::new(VfsError::new(kind, "why")));
            let e = VfsError::from_io(e);
            assert_eq!(e.kind(), kind);
            assert!(e.message().contains("why"), "{e}");
        }
    }
}
