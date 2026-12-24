// SPDX-License-Identifier: MIT
//! Readers formats build member streams from.
//!
//! - [`RangeReader`]: a stored member, a byte range of the container,
//!   presented as a seekable file of its own. It never yields a byte
//!   outside the range, and a container that ends inside the range is an
//!   error, not a short file.
//! - [`SizeGuard`]: wraps a decompressor's output and fails once it yields
//!   more bytes than the member declared (a header that lies about the size
//!   to slip a bomb past the index's ratio check) or ends short of it.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};

use duet_vfs::AsyncReadSeek;

fn truncated() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the archive ends inside this member (truncated or corrupt archive)",
    )
}

/// `len` bytes of `inner` starting at `base`, as a seekable stream.
pub struct RangeReader {
    inner: Box<dyn AsyncReadSeek>,
    base: u64,
    len: u64,
    /// Position within the range.
    pos: u64,
    /// Where `inner` is relative to `base`, if known.
    inner_pos: Option<u64>,
    /// A seek in progress: the range position it ends at.
    seeking: Option<u64>,
    /// `poll_read` started a seek to `pos` and waits for it.
    repositioning: bool,
    /// See [`RangeReader::failure_flag`].
    failed: Option<Arc<AtomicBool>>,
}

impl RangeReader {
    /// Positions `inner` at `base` and returns the range reader.
    pub async fn new(mut inner: Box<dyn AsyncReadSeek>, base: u64, len: u64) -> io::Result<Self> {
        use tokio::io::AsyncSeekExt;
        base.checked_add(len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "member range overflows"))?;
        inner.seek(io::SeekFrom::Start(base)).await?;
        Ok(RangeReader {
            inner,
            base,
            len,
            pos: 0,
            inner_pos: Some(0),
            seeking: None,
            repositioning: false,
            failed: None,
        })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    /// A flag set once this reader returns an error: the container failed
    /// or is cut short, whatever a layer above makes of it. For a layer
    /// that must tell that from data that decodes wrongly.
    pub(crate) fn failure_flag(&mut self) -> Arc<AtomicBool> {
        self.failed.get_or_insert_default().clone()
    }

    fn note<T>(&self, r: io::Result<T>) -> io::Result<T> {
        if r.is_err()
            && let Some(f) = &self.failed
        {
            f.store(true, Ordering::Relaxed);
        }
        r
    }

    /// The position the next read starts at.
    pub(crate) fn position(&self) -> u64 {
        self.pos
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl AsyncRead for RangeReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let r = ready!(self.as_mut().poll_range(cx, buf));
        Poll::Ready(self.note(r))
    }
}

impl RangeReader {
    fn poll_range(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.seeking.is_some() {
            return Poll::Ready(Err(io::Error::other("read during an unfinished seek")));
        }
        if this.pos >= this.len || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if this.inner_pos != Some(this.pos) {
            // The last seek was past the end, or an earlier read failed:
            // reposition before reading.
            if !this.repositioning {
                Pin::new(&mut this.inner).start_seek(io::SeekFrom::Start(this.base + this.pos))?;
                this.repositioning = true;
            }
            let done = ready!(Pin::new(&mut this.inner).poll_complete(cx));
            this.repositioning = false;
            done?;
            this.inner_pos = Some(this.pos);
        }
        let want = usize::try_from(this.len - this.pos)
            .unwrap_or(usize::MAX)
            .min(buf.remaining());
        let dst = buf.initialize_unfilled_to(want);
        let mut sub = ReadBuf::new(dst);
        match Pin::new(&mut this.inner).poll_read(cx, &mut sub) {
            Poll::Ready(Ok(())) => {
                let n = sub.filled().len();
                if n == 0 {
                    this.inner_pos = None;
                    return Poll::Ready(Err(truncated()));
                }
                buf.advance(n);
                this.pos += n as u64;
                this.inner_pos = Some(this.pos);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => {
                this.inner_pos = None;
                Poll::Ready(Err(e))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncSeek for RangeReader {
    fn start_seek(self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        let target = match position {
            io::SeekFrom::Start(n) => Some(n),
            io::SeekFrom::End(d) => this.len.checked_add_signed(d),
            io::SeekFrom::Current(d) => this.pos.checked_add_signed(d),
        }
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to a negative or overflowing position",
            )
        })?;
        if target >= this.len {
            // At or past the end: nothing to read, so `inner` need not
            // move; `poll_read` returns 0 from here.
            this.pos = target;
            this.seeking = None;
            return Ok(());
        }
        Pin::new(&mut this.inner).start_seek(io::SeekFrom::Start(this.base + target))?;
        this.inner_pos = None;
        this.repositioning = false;
        this.seeking = Some(target);
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        let this = self.get_mut();
        if let Some(target) = this.seeking {
            let done = ready!(Pin::new(&mut this.inner).poll_complete(cx));
            this.seeking = None;
            this.note(done)?;
            this.pos = target;
            this.inner_pos = Some(target);
        }
        Poll::Ready(Ok(this.pos))
    }
}

/// Fails a stream that yields more or fewer than `declared` bytes.
pub struct SizeGuard<R> {
    inner: R,
    declared: u64,
    seen: u64,
}

impl<R> SizeGuard<R> {
    pub fn new(inner: R, declared: u64) -> Self {
        SizeGuard {
            inner,
            declared,
            seen: 0,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for SizeGuard<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        // Ask for one byte more than may come, so an overlong stream is
        // caught at the first byte past the declared size.
        let allowed = this.declared - this.seen;
        let want = usize::try_from(allowed.saturating_add(1))
            .unwrap_or(usize::MAX)
            .min(buf.remaining());
        let dst = buf.initialize_unfilled_to(want);
        let mut sub = ReadBuf::new(dst);
        ready!(Pin::new(&mut this.inner).poll_read(cx, &mut sub))?;
        let n = sub.filled().len() as u64;
        if n == 0 {
            if this.seen < this.declared {
                return Poll::Ready(Err(truncated()));
            }
            return Poll::Ready(Ok(()));
        }
        if n > allowed {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the member expands past its declared {} bytes (corrupt archive or \
                     decompression bomb)",
                    this.declared
                ),
            )));
        }
        buf.advance(n as usize);
        this.seen += n;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    async fn range(data: &'static [u8], base: u64, len: u64) -> RangeReader {
        RangeReader::new(Box::new(Cursor::new(data)), base, len)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn reads_only_its_range() {
        let mut r = range(b"xxHELLOyy", 2, 5).await;
        let mut s = String::new();
        r.read_to_string(&mut s).await.unwrap();
        assert_eq!(s, "HELLO");
    }

    #[tokio::test]
    async fn seeks_within_and_past_the_range() {
        let mut r = range(b"xxHELLOyy", 2, 5).await;
        assert_eq!(r.seek(io::SeekFrom::End(-2)).await.unwrap(), 3);
        let mut s = String::new();
        r.read_to_string(&mut s).await.unwrap();
        assert_eq!(s, "LO");
        assert_eq!(r.seek(io::SeekFrom::Start(50)).await.unwrap(), 50);
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty(), "never the bytes after the range");
        assert_eq!(r.seek(io::SeekFrom::Start(1)).await.unwrap(), 1);
        let mut two = [0u8; 2];
        r.read_exact(&mut two).await.unwrap();
        assert_eq!(&two, b"EL");
        assert!(r.seek(io::SeekFrom::Current(-10)).await.is_err());
    }

    #[tokio::test]
    async fn a_container_ending_inside_the_range_is_an_error() {
        let mut r = range(b"xxHEL", 2, 5).await;
        let err = r.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn overflowing_ranges_are_refused() {
        assert!(
            RangeReader::new(Box::new(Cursor::new(&b""[..])), u64::MAX, 2)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn size_guard_passes_exact_streams() {
        let mut g = SizeGuard::new(&b"12345"[..], 5);
        let mut v = Vec::new();
        g.read_to_end(&mut v).await.unwrap();
        assert_eq!(v, b"12345");
    }

    #[tokio::test]
    async fn size_guard_refuses_overlong_and_short_streams() {
        let mut g = SizeGuard::new(&b"123456"[..], 5);
        let err = g.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let mut g = SizeGuard::new(&b"1234"[..], 5);
        let err = g.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}
