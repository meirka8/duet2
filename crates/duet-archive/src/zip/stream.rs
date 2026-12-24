// SPDX-License-Identifier: MIT
//! Zip member streams.
//!
//! - [`StoredMember`]: a stored member, a [`RangeReader`] with a CRC-32
//!   check whenever a read reaches the end (bytes skipped by a seek are
//!   hashed then). Read in order, the read returning the last byte carries
//!   the verdict. After a seek, a *plain* member returns its last bytes and
//!   the read after them, the one that would report the end, checks; an
//!   encrypted one checks before it returns any of a read that could touch
//!   the last byte. Starting over at the first byte starts a new check.
//! - [`InflatingMember`]: a deflate or deflate64 member, decompressed as it
//!   is read. It applies the [`crate::io::SizeGuard`] rules itself (more
//!   output than declared is an error at the first extra byte, less is a
//!   truncation error) because it also seeks: a forward seek decompresses
//!   and discards, a backward seek restarts from the member's first byte.
//!   The CRC-32 is checked when the end is reached (skipped bytes are
//!   decompressed and hashed), before the last byte is handed out, so a
//!   reader that stops at the member's size is told of a corrupt member
//!   too. Errors are sticky.
//!
//! Both read through a [`Body`], which decrypts an encrypted member; its
//! authentication code (AES) is part of the check at the end. An AE-2
//! member has no CRC-32 (`expected` is `None`): the code replaces it.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};

use super::crypto::Body;

fn crc_mismatch(expected: u32, got: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "the member's CRC-32 is {got:08x}, the archive says {expected:08x} \
             (corrupt archive)"
        ),
    )
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn truncated() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the member's compressed data ends before its declared size (truncated or corrupt \
         archive)",
    )
}

pub(super) fn seek_target(position: io::SeekFrom, current: u64, len: u64) -> io::Result<u64> {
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

enum Phase {
    Normal,
    /// At (or, encrypted, about to read) the end with bytes never hashed
    /// (the caller seeked): going back to the first unhashed byte.
    CatchupSeek,
    /// Hashing the rest of the member.
    CatchupRead,
    /// Back to where the caller was.
    Restore,
}

/// A stored member. Its CRC-32 is checked whenever a read reaches the end
/// (see the module docs for which read that is): bytes the caller skipped
/// with a seek are read and hashed then. A mismatch, and any other error,
/// is returned by that read and every later one.
pub(crate) struct StoredMember {
    inner: Body,
    expected: Option<u32>,
    hasher: crc32fast::Hasher,
    /// Bytes hashed so far, contiguously from 0.
    hashed: u64,
    pos: u64,
    verified: bool,
    phase: Phase,
    /// Where the caller was before a catch-up.
    resume: u64,
    scratch: Vec<u8>,
    failed: Option<(io::ErrorKind, String)>,
}

impl StoredMember {
    pub(crate) fn new(inner: Body, expected: Option<u32>) -> Self {
        StoredMember {
            inner,
            expected,
            hasher: crc32fast::Hasher::new(),
            hashed: 0,
            pos: 0,
            verified: false,
            phase: Phase::Normal,
            resume: 0,
            scratch: Vec::new(),
            failed: None,
        }
    }

    fn fail(&mut self, e: io::Error) -> io::Error {
        self.failed = Some((e.kind(), e.to_string()));
        e
    }

    /// Goes over everything not hashed yet, then back to where the caller
    /// is.
    fn catch_up(&mut self) -> io::Result<()> {
        self.resume = self.pos;
        match Pin::new(&mut self.inner).start_seek(io::SeekFrom::Start(self.hashed)) {
            Ok(()) => {
                self.phase = Phase::CatchupSeek;
                Ok(())
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    fn verify(&mut self) -> io::Result<()> {
        // All `len` bytes were hashed, so `inner` has seen them all.
        if let Err(e) = self.inner.finish() {
            return Err(self.fail(e));
        }
        let crc = std::mem::take(&mut self.hasher).finalize();
        if let Some(expected) = self.expected
            && crc != expected
        {
            return Err(self.fail(crc_mismatch(expected, crc)));
        }
        self.verified = true;
        Ok(())
    }
}

impl AsyncRead for StoredMember {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Some((kind, msg)) = &this.failed {
            return Poll::Ready(Err(io::Error::new(*kind, msg.clone())));
        }
        let len = this.inner.len();
        let mut caught_up = 0u64;
        loop {
            match this.phase {
                Phase::Normal => {
                    if buf.remaining() == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    if this.pos == 0 && this.hashed > 0 {
                        // From the top: a new check of what is read now.
                        this.hasher = crc32fast::Hasher::new();
                        this.hashed = 0;
                        this.verified = false;
                    }
                    if this.inner.is_encrypted()
                        && !this.verified
                        && this.pos != this.hashed
                        && this.pos < len
                        && buf.remaining() as u64 >= len - this.pos
                    {
                        this.catch_up()?;
                        continue;
                    }
                    let before = buf.filled().len();
                    if let Err(e) = ready!(Pin::new(&mut this.inner).poll_read(cx, buf)) {
                        return Poll::Ready(Err(this.fail(e)));
                    }
                    let n = buf.filled().len() - before;
                    if n > 0 {
                        if this.pos == this.hashed {
                            this.hasher.update(&buf.filled()[before..]);
                            this.hashed += n as u64;
                        }
                        this.pos += n as u64;
                        if this.hashed == len && !this.verified {
                            // The read that returns the last byte carries
                            // the verdict: no unchecked end.
                            if let Err(e) = this.verify() {
                                buf.set_filled(before);
                                return Poll::Ready(Err(e));
                            }
                        }
                        return Poll::Ready(Ok(()));
                    }
                    if this.verified || this.pos < len {
                        return Poll::Ready(Ok(()));
                    }
                    if this.hashed == len {
                        // An empty member.
                        return Poll::Ready(this.verify());
                    }
                    this.catch_up()?;
                }
                Phase::CatchupSeek => {
                    if let Err(e) = ready!(Pin::new(&mut this.inner).poll_complete(cx)) {
                        return Poll::Ready(Err(this.fail(e)));
                    }
                    this.phase = Phase::CatchupRead;
                }
                Phase::CatchupRead => {
                    if caught_up >= SKIP_PER_POLL {
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                    if this.scratch.is_empty() {
                        this.scratch = vec![0u8; INPUT];
                    }
                    let mut rb = ReadBuf::new(&mut this.scratch);
                    if let Err(e) = ready!(Pin::new(&mut this.inner).poll_read(cx, &mut rb)) {
                        return Poll::Ready(Err(this.fail(e)));
                    }
                    let n = rb.filled().len();
                    if n == 0 {
                        // `Body` reports a short container itself;
                        // this is only reached if the range is empty.
                        return Poll::Ready(Err(this.fail(truncated())));
                    }
                    this.hasher.update(&this.scratch[..n]);
                    this.hashed += n as u64;
                    caught_up += n as u64;
                    if this.hashed >= len {
                        this.verify()?;
                        if let Err(e) =
                            Pin::new(&mut this.inner).start_seek(io::SeekFrom::Start(this.resume))
                        {
                            return Poll::Ready(Err(this.fail(e)));
                        }
                        this.phase = Phase::Restore;
                    }
                }
                Phase::Restore => {
                    if let Err(e) = ready!(Pin::new(&mut this.inner).poll_complete(cx)) {
                        return Poll::Ready(Err(this.fail(e)));
                    }
                    this.phase = Phase::Normal;
                    this.pos = this.resume;
                    if this.pos >= len {
                        // The end, now checked.
                        return Poll::Ready(Ok(()));
                    }
                }
            }
        }
    }
}

impl AsyncSeek for StoredMember {
    /// Also ends a catch-up whose caller gave up on it. `pos` is still
    /// where that caller was, and what was hashed so far stays hashed: a
    /// run from the first byte, continued when a later read needs it.
    /// `verified` is only set by a run that got to the end.
    fn start_seek(self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        let target = seek_target(position, this.pos, this.inner.len())?;
        Pin::new(&mut this.inner).start_seek(io::SeekFrom::Start(target))?;
        this.phase = Phase::Normal;
        this.pos = target;
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        let this = self.get_mut();
        if matches!(this.phase, Phase::Normal) {
            ready!(Pin::new(&mut this.inner).poll_complete(cx))?;
        }
        Poll::Ready(Ok(this.pos))
    }
}

/// The decompressors a zip member can need.
pub(crate) enum Codec {
    Deflate(Box<flate2::Decompress>),
    Deflate64(Box<deflate64::InflaterManaged>),
}

impl Codec {
    pub(crate) fn new(method: u16) -> Option<Codec> {
        match method {
            super::cd::METHOD_DEFLATE => {
                Some(Codec::Deflate(Box::new(flate2::Decompress::new(false))))
            }
            super::cd::METHOD_DEFLATE64 => Some(Codec::Deflate64(Box::new(
                deflate64::InflaterManaged::new(),
            ))),
            _ => None,
        }
    }

    fn reset(&mut self) {
        match self {
            Codec::Deflate(d) => d.reset(false),
            Codec::Deflate64(d) => **d = deflate64::InflaterManaged::new(),
        }
    }

    /// Decompresses from `input` into `out`: (consumed, written, ended).
    fn run(&mut self, input: &[u8], out: &mut [u8]) -> io::Result<(usize, usize, bool)> {
        match self {
            Codec::Deflate(d) => {
                let (i0, o0) = (d.total_in(), d.total_out());
                let status = d
                    .decompress(input, out, flate2::FlushDecompress::None)
                    .map_err(|e| invalid(format!("corrupt deflate data: {e}")))?;
                let consumed = usize::try_from(d.total_in() - i0).unwrap_or(usize::MAX);
                let written = usize::try_from(d.total_out() - o0).unwrap_or(usize::MAX);
                Ok((
                    consumed,
                    written,
                    matches!(status, flate2::Status::StreamEnd),
                ))
            }
            Codec::Deflate64(d) => {
                let r = d.inflate(input, out);
                if r.data_error {
                    return Err(invalid("corrupt deflate64 data"));
                }
                Ok((r.bytes_consumed, r.bytes_written, d.finished()))
            }
        }
    }
}

/// Compressed bytes read from the container at a time.
pub(super) const INPUT: usize = 64 * 1024;
/// Bytes decompressed and discarded per poll when seeking forward, before
/// yielding to the runtime.
pub(super) const SKIP_PER_POLL: u64 = 1 << 20;

enum State {
    Ready,
    /// The compressed range is being rewound for a backward seek.
    Restarting,
    /// An error was returned; every later read returns it again.
    Failed(io::ErrorKind, String),
}

/// A deflate/deflate64 member as a seekable stream of exactly `size`
/// bytes (see the module docs).
pub(crate) struct InflatingMember {
    raw: Body,
    codec: Codec,
    input: Box<[u8]>,
    in_pos: usize,
    in_len: usize,
    raw_eof: bool,
    /// The codec reported the end of the compressed stream.
    ended: bool,
    scratch: Vec<u8>,
    size: u64,
    expected: Option<u32>,
    hasher: crc32fast::Hasher,
    /// Bytes decompressed since the last (re)start.
    produced: u64,
    /// The member's last byte, once `produced == size`: held back until the
    /// end was checked.
    last: u8,
    /// The stream's logical position.
    target: u64,
    /// The end of the stream was checked (no extra output, CRC matches).
    verified: bool,
    state: State,
}

impl InflatingMember {
    pub(crate) fn new(raw: Body, codec: Codec, size: u64, expected: Option<u32>) -> Self {
        InflatingMember {
            raw,
            codec,
            input: vec![0u8; INPUT].into_boxed_slice(),
            in_pos: 0,
            in_len: 0,
            raw_eof: false,
            ended: false,
            scratch: Vec::new(),
            size,
            expected,
            hasher: crc32fast::Hasher::new(),
            produced: 0,
            last: 0,
            target: 0,
            verified: false,
            state: State::Ready,
        }
    }

    fn fail(&mut self, e: io::Error) -> io::Error {
        self.state = State::Failed(e.kind(), e.to_string());
        e
    }

    /// Makes compressed input available; `Ready(false)` at the end of the
    /// member's compressed range.
    fn poll_input(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        if self.in_pos < self.in_len {
            return Poll::Ready(Ok(true));
        }
        if self.raw_eof {
            return Poll::Ready(Ok(false));
        }
        let mut rb = ReadBuf::new(&mut self.input);
        ready!(Pin::new(&mut self.raw).poll_read(cx, &mut rb))?;
        let n = rb.filled().len();
        self.in_pos = 0;
        self.in_len = n;
        if n == 0 {
            self.raw_eof = true;
        }
        Poll::Ready(Ok(n > 0))
    }

    /// Decompresses into `out` (at most what is left of the declared size,
    /// so the codec never writes past it); `Ready(0)` only at the declared
    /// end. Yields if a lot of input gives no output.
    fn poll_decode(&mut self, cx: &mut Context<'_>, out: &mut [u8]) -> Poll<io::Result<usize>> {
        let left = self.size - self.produced;
        let want = usize::try_from(left).unwrap_or(usize::MAX).min(out.len());
        if want == 0 {
            return Poll::Ready(Ok(0));
        }
        let mut taken = 0u64;
        loop {
            if taken >= SKIP_PER_POLL {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if self.ended {
                return Poll::Ready(Err(truncated()));
            }
            let have = ready!(self.poll_input(cx))?;
            let input = &self.input[self.in_pos..self.in_len];
            let (consumed, written, ended) = self.codec.run(input, &mut out[..want])?;
            self.in_pos += consumed;
            taken += consumed as u64;
            self.ended = ended;
            if written > 0 {
                self.hasher.update(&out[..written]);
                self.produced += written as u64;
                self.last = out[written - 1];
                return Poll::Ready(Ok(written));
            }
            if consumed == 0 && !ended {
                // No progress: the input ran out mid-stream, or the codec
                // cannot use what it has.
                if !have {
                    return Poll::Ready(Err(truncated()));
                }
                if self.in_pos < self.in_len {
                    return Poll::Ready(Err(invalid("corrupt compressed data (no progress)")));
                }
            }
        }
    }

    /// At the declared end: the stream must end here, and the
    /// authentication code and the CRC match. Yields every so often.
    fn poll_verify(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut probe = [0u8; 1];
        let mut taken = 0u64;
        while !self.ended {
            if taken >= SKIP_PER_POLL {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let have = ready!(self.poll_input(cx))?;
            let input = &self.input[self.in_pos..self.in_len];
            let (consumed, written, ended) = self.codec.run(input, &mut probe)?;
            self.in_pos += consumed;
            taken += consumed as u64;
            self.ended = ended;
            if written > 0 {
                return Poll::Ready(Err(invalid(format!(
                    "the member expands past its declared {} bytes (corrupt archive or \
                     decompression bomb)",
                    self.size
                ))));
            }
            if consumed == 0 && !ended && (!have || self.in_pos < self.in_len) {
                return Poll::Ready(Err(truncated()));
            }
        }
        if self.raw.is_authenticated() {
            // Whatever follows the compressed stream is authenticated too.
            while ready!(self.poll_input(cx))? {
                taken += (self.in_len - self.in_pos) as u64;
                self.in_pos = self.in_len;
                if taken >= SKIP_PER_POLL {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
            }
            self.raw.finish()?;
        }
        let crc = std::mem::take(&mut self.hasher).finalize();
        if let Some(expected) = self.expected
            && crc != expected
        {
            return Poll::Ready(Err(crc_mismatch(expected, crc)));
        }
        self.verified = true;
        Poll::Ready(Ok(()))
    }

    fn restart(&mut self) -> io::Result<()> {
        Pin::new(&mut self.raw).start_seek(io::SeekFrom::Start(0))?;
        self.state = State::Restarting;
        Ok(())
    }

    fn reset(&mut self) {
        self.codec.reset();
        self.hasher = crc32fast::Hasher::new();
        self.produced = 0;
        self.in_pos = 0;
        self.in_len = 0;
        self.raw_eof = false;
        self.ended = false;
        self.verified = false;
    }
}

impl AsyncRead for InflatingMember {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let mut skipped = 0u64;
        loop {
            match &this.state {
                State::Failed(kind, msg) => {
                    return Poll::Ready(Err(io::Error::new(*kind, msg.clone())));
                }
                State::Restarting => {
                    let r = ready!(Pin::new(&mut this.raw).poll_complete(cx));
                    if let Err(e) = r {
                        return Poll::Ready(Err(this.fail(e)));
                    }
                    this.reset();
                    this.state = State::Ready;
                }
                State::Ready => {}
            }
            if buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            // At the end, or at the last byte with everything decompressed:
            // hand out nothing before the check.
            let at_last =
                this.produced == this.size && this.target.checked_add(1) == Some(this.size);
            if this.produced == this.size && (at_last || this.target >= this.size) {
                if !this.verified {
                    match ready!(this.poll_verify(cx)) {
                        Ok(()) => {}
                        Err(e) => return Poll::Ready(Err(this.fail(e))),
                    }
                }
                if at_last {
                    buf.put_slice(&[this.last]);
                    this.target = this.size;
                }
                return Poll::Ready(Ok(()));
            }
            if this.target < this.produced {
                if let Err(e) = this.restart() {
                    return Poll::Ready(Err(this.fail(e)));
                }
                continue;
            }
            // `produced < size` from here: at the end it was handled above.
            let upto = this.target.min(this.size);
            if this.produced < upto {
                // A forward seek (to or past the end: all of it, so that
                // the end is checked): decompress and discard.
                if skipped >= SKIP_PER_POLL {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                let mut scratch = std::mem::take(&mut this.scratch);
                if scratch.is_empty() {
                    scratch = vec![0u8; INPUT];
                }
                let gap = usize::try_from(upto - this.produced).unwrap_or(usize::MAX);
                let n = gap.min(scratch.len());
                let r = this.poll_decode(cx, &mut scratch[..n]);
                this.scratch = scratch;
                match ready!(r) {
                    Ok(w) => skipped += w as u64,
                    Err(e) => return Poll::Ready(Err(this.fail(e))),
                }
                continue;
            }
            let before_last = this.size - 1 - this.produced;
            if before_last == 0 {
                // The last byte: kept in `last` until the end is checked.
                match ready!(this.poll_decode(cx, &mut [0u8; 1])) {
                    Ok(_) => continue,
                    Err(e) => return Poll::Ready(Err(this.fail(e))),
                }
            }
            let want = usize::try_from(before_last)
                .unwrap_or(usize::MAX)
                .min(buf.remaining());
            let dst = buf.initialize_unfilled_to(want);
            match ready!(this.poll_decode(cx, dst)) {
                Ok(w) => {
                    buf.advance(w);
                    this.target += w as u64;
                    return Poll::Ready(Ok(()));
                }
                Err(e) => return Poll::Ready(Err(this.fail(e))),
            }
        }
    }
}

impl AsyncSeek for InflatingMember {
    fn start_seek(self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        this.target = seek_target(position, this.target, this.size)?;
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        // The work happens lazily on the next read.
        Poll::Ready(Ok(self.target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::RangeReader;
    use std::io::{Cursor, Write};
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    async fn inflating(comp: Vec<u8>, size: u64, crc: u32) -> InflatingMember {
        let len = comp.len() as u64;
        let raw = RangeReader::new(Box::new(Cursor::new(comp)), 0, len)
            .await
            .unwrap();
        InflatingMember::new(Body::Plain(raw), Codec::new(8).unwrap(), size, Some(crc))
    }

    fn data() -> Vec<u8> {
        (0..200_000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect()
    }

    #[tokio::test]
    async fn inflates_and_checks_the_crc() {
        let d = data();
        let mut r = inflating(deflate(&d), d.len() as u64, crc32fast::hash(&d)).await;
        let mut out = Vec::new();
        r.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, d);
    }

    #[tokio::test]
    async fn a_crc_mismatch_fails_at_the_end() {
        let d = data();
        let mut r = inflating(deflate(&d), d.len() as u64, 1).await;
        let err = r.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert!(err.to_string().contains("CRC-32"), "{err}");
        // And keeps failing.
        assert!(r.read(&mut [0u8; 4]).await.is_err());
    }

    #[tokio::test]
    async fn a_reader_that_stops_at_the_size_is_told_too() {
        let d = data();
        let mut r = inflating(deflate(&d), d.len() as u64, 1).await;
        let mut out = vec![0u8; d.len()];
        let err = r.read_exact(&mut out).await.unwrap_err();
        assert!(err.to_string().contains("CRC-32"), "{err}");
        // Seeking past the end does not skip the check.
        let mut r = inflating(deflate(&d), d.len() as u64, 1).await;
        r.seek(io::SeekFrom::Start(u64::MAX)).await.unwrap();
        assert!(r.read(&mut [0u8; 1]).await.is_err());
        // One-byte and empty members; the last byte again after the end.
        for d in [&b"x"[..], b""] {
            let mut r = inflating(deflate(d), d.len() as u64, crc32fast::hash(d)).await;
            let mut out = Vec::new();
            r.read_to_end(&mut out).await.unwrap();
            assert_eq!(out, d);
            if !d.is_empty() {
                r.seek(io::SeekFrom::End(-1)).await.unwrap();
                assert_eq!(r.read_u8().await.unwrap(), b'x');
            }
            let mut r = inflating(deflate(d), d.len() as u64, 7).await;
            assert!(r.read_to_end(&mut out).await.is_err());
        }
    }

    #[tokio::test]
    async fn overlong_and_short_streams_fail() {
        let d = data();
        let crc = crc32fast::hash(&d);
        let mut r = inflating(deflate(&d), d.len() as u64 - 1, crc).await;
        let err = r.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert!(err.to_string().contains("expands past"), "{err}");
        let mut r = inflating(deflate(&d), d.len() as u64 + 1, crc).await;
        let err = r.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "{err}");
        // Compressed data cut short.
        let mut c = deflate(&d);
        c.truncate(c.len() / 2);
        let mut r = inflating(c, d.len() as u64, crc).await;
        let err = r.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "{err}");
        // Garbage.
        let mut r = inflating(vec![0xff; 64], 10, 0).await;
        assert!(r.read_to_end(&mut Vec::new()).await.is_err());
    }

    #[tokio::test]
    async fn seeks_forward_backward_and_past_the_end() {
        let d = data();
        let mut r = inflating(deflate(&d), d.len() as u64, crc32fast::hash(&d)).await;
        assert_eq!(r.seek(io::SeekFrom::Start(500_000)).await.unwrap(), 500_000);
        let mut four = [0u8; 4];
        r.read_exact(&mut four).await.unwrap();
        assert_eq!(four, d[500_000..500_004]);
        assert_eq!(
            r.seek(io::SeekFrom::Current(-400_004)).await.unwrap(),
            100_000
        );
        r.read_exact(&mut four).await.unwrap();
        assert_eq!(four, d[100_000..100_004]);
        r.seek(io::SeekFrom::End(-3)).await.unwrap();
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, d[d.len() - 3..]);
        r.seek(io::SeekFrom::Start(10_000_000)).await.unwrap();
        let mut none = Vec::new();
        r.read_to_end(&mut none).await.unwrap();
        assert!(none.is_empty());
        assert!(r.seek(io::SeekFrom::Current(-20_000_000)).await.is_err());
        r.seek(io::SeekFrom::Start(0)).await.unwrap();
        let mut all = Vec::new();
        r.read_to_end(&mut all).await.unwrap();
        assert_eq!(all, d);
    }

    async fn stored(data: &'static [u8], crc_of: &[u8]) -> StoredMember {
        // Bytes on both sides, so the range is a real sub-range.
        let mut c = b"<<".to_vec();
        c.extend_from_slice(data);
        c.extend_from_slice(b">>");
        let raw = RangeReader::new(Box::new(Cursor::new(c)), 2, data.len() as u64)
            .await
            .unwrap();
        StoredMember::new(Body::Plain(raw), Some(crc32fast::hash(crc_of)))
    }

    #[tokio::test]
    async fn stored_member_checks_the_crc_on_a_full_read() {
        let mut s = stored(b"hello", b"hellx").await;
        let err = s.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert!(err.to_string().contains("CRC-32"), "{err}");
        // Sticky.
        assert!(s.read_to_end(&mut Vec::new()).await.is_err());
        assert!(s.read(&mut [0u8; 1]).await.is_err());

        let mut s = stored(b"hello", b"hello").await;
        let mut v = Vec::new();
        s.read_to_end(&mut v).await.unwrap();
        assert_eq!(v, b"hello");
        s.seek(io::SeekFrom::Start(2)).await.unwrap();
        let mut v = Vec::new();
        s.read_to_end(&mut v).await.unwrap();
        assert_eq!(v, b"llo");
    }

    #[tokio::test]
    async fn the_read_returning_the_last_byte_carries_the_verdict() {
        let mut s = stored(b"hello", b"hellx").await;
        let mut five = [0u8; 5];
        let err = s.read_exact(&mut five).await.unwrap_err();
        assert!(err.to_string().contains("CRC-32"), "{err}");
    }

    #[tokio::test]
    async fn a_seek_does_not_skip_the_crc() {
        // Seek past the start, read to the end.
        let mut s = stored(b"0123456789", b"0123456789x").await;
        s.seek(io::SeekFrom::Start(1)).await.unwrap();
        let err = s.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert!(err.to_string().contains("CRC-32"), "{err}");
        // Read some, seek back, read to the end.
        let mut s = stored(b"0123456789", b"0123456789x").await;
        let mut ten = [0u8; 10];
        let _ = s.read(&mut ten[..4]).await.unwrap();
        s.seek(io::SeekFrom::Start(5)).await.unwrap();
        assert!(s.read_to_end(&mut Vec::new()).await.is_err());
        // Seek past the end and read: checked, then nothing.
        let mut s = stored(b"0123456789", b"0123456789x").await;
        s.seek(io::SeekFrom::Start(50)).await.unwrap();
        assert!(s.read_to_end(&mut Vec::new()).await.is_err());
        // A good member: the skipped bytes are hashed, nothing leaks, the
        // position is kept.
        let mut s = stored(b"0123456789", b"0123456789").await;
        s.seek(io::SeekFrom::Start(7)).await.unwrap();
        let mut v = Vec::new();
        s.read_to_end(&mut v).await.unwrap();
        assert_eq!(v, b"789");
        s.seek(io::SeekFrom::Start(50)).await.unwrap();
        assert_eq!(s.read(&mut ten).await.unwrap(), 0);
        assert_eq!(s.seek(io::SeekFrom::Current(0)).await.unwrap(), 50);
        s.seek(io::SeekFrom::Start(3)).await.unwrap();
        let mut two = [0u8; 2];
        s.read_exact(&mut two).await.unwrap();
        assert_eq!(&two, b"34");
    }

    #[tokio::test]
    async fn an_empty_stored_member_is_checked_too() {
        let mut s = stored(b"", b"").await;
        assert_eq!(s.read(&mut [0u8; 4]).await.unwrap(), 0);
        let mut s = stored(b"", b"x").await;
        assert!(s.read(&mut [0u8; 4]).await.is_err());
    }
}
