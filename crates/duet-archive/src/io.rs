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

/// Moving the inner reader. A seek is only noted; the next read does it,
/// because a caller may have dropped a read that `inner` has not finished,
/// and `inner` (`tokio::fs::File`) refuses to seek until that is waited for.
enum Moving {
    /// Waiting for whatever `inner` was doing.
    Settle,
    /// The seek to this position within the range was started.
    Seek(u64),
}

/// `len` bytes of `inner` starting at `base`, as a seekable stream.
///
/// A seek never fails for the container's sake: the next read reports it.
pub struct RangeReader {
    inner: Box<dyn AsyncReadSeek>,
    base: u64,
    len: u64,
    /// Position within the range.
    pos: u64,
    /// Where `inner` is relative to `base`, if known.
    inner_pos: Option<u64>,
    /// How far `poll_read` got in moving `inner` to `pos`.
    moving: Moving,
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
            moving: Moving::Settle,
            failed: None,
        })
    }

    /// Continues with another range of the same container, at `pos` in it.
    pub(crate) fn move_to(&mut self, base: u64, len: u64, pos: u64) {
        self.base = base;
        self.len = len;
        self.pos = pos;
        // Nothing is known of `inner` in the new range, nor is a seek that
        // was started in the old one of any use.
        self.inner_pos = None;
        self.moving = Moving::Settle;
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
        if this.pos >= this.len || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        while this.inner_pos != Some(this.pos) {
            let done = ready!(Pin::new(&mut this.inner).poll_complete(cx));
            match std::mem::replace(&mut this.moving, Moving::Settle) {
                Moving::Seek(to) if to == this.pos => {
                    done?;
                    this.inner_pos = Some(to);
                }
                // An abandoned operation ended, however it did.
                _ => {
                    Pin::new(&mut this.inner)
                        .start_seek(io::SeekFrom::Start(this.base + this.pos))?;
                    this.moving = Moving::Seek(this.pos);
                }
            }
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

/// Where a seek leads, in a stream of `len` bytes read up to `current`.
/// Past the end is allowed, as for files.
pub(crate) fn seek_target(position: io::SeekFrom, current: u64, len: u64) -> io::Result<u64> {
    match position {
        io::SeekFrom::Start(n) => Some(n),
        io::SeekFrom::End(d) => len.checked_add_signed(d),
        io::SeekFrom::Current(d) => current.checked_add_signed(d),
    }
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "seek to a negative or overflowing position",
        )
    })
}

impl AsyncSeek for RangeReader {
    fn start_seek(self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        let target = seek_target(position, this.pos, this.len)?;
        this.pos = target;
        this.inner_pos = None;
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Ok(self.pos))
    }
}

/// A file kept in several places of the container, read as one.
pub(crate) struct Pieces {
    inner: RangeReader,
    /// Where each piece starts in the file, its offset in the container and
    /// its length; in order, without gaps.
    pieces: Arc<[Piece]>,
    /// The piece `inner` is at.
    at: Option<usize>,
    pos: u64,
    len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Piece {
    pub start: u64,
    pub offset: u64,
    pub len: u64,
}

impl Pieces {
    pub async fn new(container: Box<dyn AsyncReadSeek>, pieces: Arc<[Piece]>) -> io::Result<Self> {
        Ok(Pieces {
            inner: RangeReader::new(container, 0, 0).await?,
            at: None,
            pos: 0,
            len: pieces.last().map_or(0, |p| p.start.saturating_add(p.len)),
            pieces,
        })
    }
}

impl AsyncRead for Pieces {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.pos >= this.len || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        // The last piece that starts at or before `pos`: an empty one has
        // the next one's start and is never the last.
        let i = this.pieces.partition_point(|p| p.start <= this.pos) - 1;
        if this.at != Some(i) {
            let p = this.pieces[i];
            this.inner.move_to(p.offset, p.len, this.pos - p.start);
            this.at = Some(i);
        }
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        this.pos += (buf.filled().len() - before) as u64;
        Poll::Ready(Ok(()))
    }
}

impl AsyncSeek for Pieces {
    fn start_seek(self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        this.pos = seek_target(position, this.pos, this.len)?;
        this.at = None;
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Ok(self.pos))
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

    /// Seeks as `tokio::fs::File` does: the position changes when
    /// `poll_complete` says so, not the first time it is asked, and no new
    /// seek may start before that.
    struct SlowSeek {
        data: Vec<u8>,
        pos: u64,
        seeking: Option<(u64, bool)>,
    }

    impl AsyncRead for SlowSeek {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            assert!(self.seeking.is_none(), "read during a seek");
            let from = (self.pos as usize).min(self.data.len());
            let n = buf.remaining().min(self.data.len() - from);
            buf.put_slice(&self.data[from..from + n]);
            self.pos += n as u64;
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncSeek for SlowSeek {
        fn start_seek(mut self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
            let io::SeekFrom::Start(to) = position else {
                unreachable!()
            };
            if self.seeking.is_some() {
                return Err(io::Error::other("other file operation is pending"));
            }
            self.seeking = Some((to, false));
            Ok(())
        }

        fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
            match self.seeking {
                Some((to, false)) => {
                    self.seeking = Some((to, true));
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                Some((to, true)) => {
                    self.seeking = None;
                    self.pos = to;
                    Poll::Ready(Ok(to))
                }
                None => Poll::Ready(Ok(self.pos)),
            }
        }
    }

    #[tokio::test]
    async fn a_seek_abandoned_on_the_way_is_not_taken_for_the_next_one() {
        let inner = SlowSeek {
            data: (0..100).collect(),
            pos: 0,
            seeking: None,
        };
        let mut r = RangeReader::new(Box::new(inner), 10, 80).await.unwrap();
        // The last goes back to where the first one was heading.
        for (a, b) in [(50u64, 20u64), (5, 60), (60, 5), (7, 7)] {
            r.seek(io::SeekFrom::Start(a)).await.unwrap();
            let mut cx = Context::from_waker(std::task::Waker::noop());
            let mut one = [0u8; 1];
            let polled = Pin::new(&mut r).poll_read(&mut cx, &mut ReadBuf::new(&mut one));
            assert!(polled.is_pending(), "the inner seek takes its time");
            r.seek(io::SeekFrom::Start(b)).await.unwrap();
            let mut got = [0u8; 4];
            r.read_exact(&mut got).await.unwrap();
            let from = 10 + b as u8;
            assert_eq!(got, [from, from + 1, from + 2, from + 3], "{a} then {b}");
        }
    }
}
