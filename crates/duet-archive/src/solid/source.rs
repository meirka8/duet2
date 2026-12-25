// SPDX-License-Identifier: MIT
//! The container as a blocking reader for decoders.

use std::io::{self, Read, Seek, SeekFrom};

use duet_types::{ErrorKind, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::MountSource;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::runtime::Handle;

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

/// How often (in decompressed bytes) a read checks its cancel flag.
pub const CANCEL_GRAIN: usize = 64 * 1024;
