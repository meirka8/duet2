//! Handles and streams that keep their mount open while they are in use.
//!
//! The router resolves a path to a backend by taking a lease on its mount.
//! A call that returns at once just drops the lease; one that hands back a
//! reader, a writer or a stream wraps it here so the lease lives exactly
//! as long as the thing returned.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use async_trait::async_trait;
use duet_types::Result;
use futures_core::Stream;
use futures_core::stream::BoxStream;
use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;

use super::table::MountLease;
use crate::{
    AsyncReadSeek, AsyncWriteCommit, CommitOutcome, EntryIdentity, SyncHandle, WriterHold,
};

/// A reader that holds a lease on the mount it reads from.
pub(crate) struct LeasedReader {
    pub(crate) inner: Box<dyn AsyncReadSeek>,
    pub(crate) _lease: MountLease,
}

impl AsyncRead for LeasedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncSeek for LeasedReader {
    fn start_seek(mut self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        Pin::new(&mut self.inner).start_seek(position)
    }

    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Pin::new(&mut self.inner).poll_complete(cx)
    }
}

/// A writer that holds a lease on the mount it writes to until it is
/// committed or aborted.
pub(crate) struct LeasedWriter {
    pub(crate) inner: Box<dyn AsyncWriteCommit>,
    pub(crate) _lease: MountLease,
}

impl AsyncWrite for LeasedWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[async_trait]
impl AsyncWriteCommit for LeasedWriter {
    async fn commit(self: Box<Self>) -> Result<CommitOutcome> {
        let LeasedWriter { inner, _lease } = *self;
        inner.commit().await
    }

    async fn abort(self: Box<Self>) -> Result<()> {
        let LeasedWriter { inner, _lease } = *self;
        inner.abort().await
    }
}

/// A sync handle that holds a lease on its mount.
pub(crate) struct LeasedSyncHandle {
    pub(crate) inner: Box<dyn SyncHandle>,
    pub(crate) _lease: MountLease,
}

impl SyncHandle for LeasedSyncHandle {
    fn start_writeback(&self) {
        self.inner.start_writeback();
    }

    fn sync_data(&self) -> Result<()> {
        self.inner.sync_data()
    }
}

pub(crate) struct LeasedHold {
    pub(crate) inner: Box<dyn WriterHold>,
    pub(crate) _lease: MountLease,
}

impl WriterHold for LeasedHold {
    fn entry(&self) -> EntryIdentity {
        self.inner.entry()
    }

    fn is_undisturbed(&self) -> bool {
        self.inner.is_undisturbed()
    }
}

/// A stream produced by a future that owns everything it borrows from.
///
/// A backend's `read_dir`/`watch` stream borrows the backend; the router
/// only has the backend as an `Arc` it resolved itself, so it cannot hand
/// such a stream back directly. Instead an `async` block owns the `Arc`
/// (and the lease) and forwards the inner stream's items through a
/// one-slot channel; this stream polls that block and the channel
/// together, so no task is spawned and back-pressure is preserved: the
/// block does not read ahead of the consumer by more than one item.
struct Driven<T> {
    driver: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    rx: mpsc::Receiver<T>,
}

impl<T> Stream for Driven<T> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let this = self.get_mut();
        if let Some(driver) = this.driver.as_mut()
            && driver.as_mut().poll(cx).is_ready()
        {
            this.driver = None;
        }
        this.rx.poll_recv(cx)
    }
}

/// Builds a [`Driven`] stream from `body`, which receives the sending half
/// and returns when it has nothing more to send.
pub(crate) fn drive<T, F, Fut>(body: F) -> BoxStream<'static, T>
where
    T: Send + 'static,
    F: FnOnce(mpsc::Sender<T>) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(1);
    Box::pin(Driven {
        driver: Some(Box::pin(body(tx))),
        rx,
    })
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;

    use super::*;

    #[tokio::test]
    async fn driven_stream_yields_everything_in_order_then_ends() {
        let s = drive(|tx| async move {
            for i in 0..100 {
                if tx.send(i).await.is_err() {
                    return;
                }
            }
        });
        let got: Vec<i32> = s.collect().await;
        assert_eq!(got, (0..100).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn dropping_the_stream_stops_the_driver() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let f2 = flag.clone();
        let mut s = drive(move |tx| async move {
            for i in 0..1000 {
                f2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if tx.send(i).await.is_err() {
                    return;
                }
            }
        });
        assert_eq!(s.next().await, Some(0));
        drop(s);
        // One-slot channel: the driver ran at most a couple of items ahead.
        assert!(flag.load(std::sync::atomic::Ordering::SeqCst) <= 3);
    }
}
