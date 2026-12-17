//! `BlockingSource` — a synchronous `Read + Seek` over an async reader, for
//! providers built on blocking parser libraries (`zip`, `sevenz-rust2`,
//! `cdfs`, ...).

use std::io::{self, Read, Seek, SeekFrom};

use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::runtime::Handle;

use super::provider::{CancelToken, MountSource};
use crate::AsyncReadSeek;

/// Adapts a container reader for a blocking parser.
///
/// Use it **only inside `spawn_blocking`** (or another thread that may
/// block): every `read`/`seek` blocks that thread on the async reader via
/// [`Handle::block_on`], which panics if called from an async task. A nested
/// mount whose parent is itself served by a blocking provider therefore
/// occupies one blocking-pool thread per nesting level while it reads
/// (bounded by `vfs.max_nesting`).
///
/// Cancellation does not interrupt a read in progress: the parser must
/// check the [`CancelToken`] between steps; `read` also fails with
/// `io::ErrorKind::Interrupted` once the token is cancelled, so a parser
/// that propagates I/O errors stops at its next read.
pub struct BlockingSource {
    inner: Box<dyn AsyncReadSeek>,
    handle: Handle,
    cancel: CancelToken,
}

impl BlockingSource {
    /// Wraps an open reader.
    pub fn new(inner: Box<dyn AsyncReadSeek>, handle: Handle) -> Self {
        BlockingSource {
            inner,
            handle,
            cancel: CancelToken::default(),
        }
    }

    /// Opens `src`'s container and wraps it, carrying `src`'s cancel token.
    /// Call from the async side (`open_index`), then move the result into
    /// `spawn_blocking`.
    pub async fn open(src: &MountSource) -> duet_types::Result<Self> {
        let inner = src.fs.open_read(&src.path).await?;
        Ok(BlockingSource {
            inner,
            handle: Handle::current(),
            cancel: src.options.cancel.clone(),
        })
    }

    /// Uses `cancel` for this source.
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    fn check(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
        } else {
            Ok(())
        }
    }
}

impl Read for BlockingSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        let BlockingSource { inner, handle, .. } = self;
        handle.block_on(inner.read(buf))
    }
}

impl Seek for BlockingSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.check()?;
        let BlockingSource { inner, handle, .. } = self;
        handle.block_on(inner.seek(pos))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn reads_and_seeks_from_a_blocking_thread() {
        let reader: Box<dyn AsyncReadSeek> = Box::new(std::io::Cursor::new(b"0123456789".to_vec()));
        let mut src = BlockingSource::new(reader, Handle::current());
        let out = tokio::task::spawn_blocking(move || {
            src.seek(SeekFrom::Start(6)).unwrap();
            let mut s = String::new();
            src.read_to_string(&mut s).unwrap();
            s
        })
        .await
        .unwrap();
        assert_eq!(out, "6789");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_cancelled_source_refuses_to_read() {
        let reader: Box<dyn AsyncReadSeek> = Box::new(std::io::Cursor::new(vec![1u8; 4]));
        let cancel = CancelToken::new();
        let mut src = BlockingSource::new(reader, Handle::current()).with_cancel(cancel.clone());
        cancel.cancel();
        let err = tokio::task::spawn_blocking(move || src.read(&mut [0u8; 4]).unwrap_err())
            .await
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    }
}
