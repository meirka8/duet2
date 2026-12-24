// SPDX-License-Identifier: MIT
//! The compression layer under a tar stream, and its seek index.
//!
//! A compressed tar is one long stream: a member's bytes are found by
//! decompressing up to them. While the archive is indexed (one full pass,
//! on the blocking pool) each codec offers **checkpoints** -- places where
//! decoding can start again without the bytes before them -- and a
//! [`Recorder`] keeps a bounded, roughly evenly spaced set of them:
//!
//! | codec | checkpoint | cost to keep |
//! |---|---|---|
//! | gzip | zran-style: any deflate block boundary (bit offset + the 32 KiB window), and every gzip member start | 32 KiB / point |
//! | zstd | every frame start | a few words |
//! | xz | every block start (multi-block files: `xz -T`, `pixz`) | a few words |
//! | bzip2 | every stream start (multi-stream files: `pbzip2`) | a few words |
//!
//! Reading a member then starts at the nearest checkpoint at or before it
//! (or continues a decoder another stream left at or before it, see
//! `stream.rs`) instead of at the start of the file. A codec whose file has
//! a single frame / block / stream has a single checkpoint (offset 0):
//! reading forward stays O(n) through decoder reuse, a backward seek
//! decompresses from the start again (`known_issues.md`, T-6.1.4).

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// The codec of a tar stream, by its magic bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Plain,
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

impl Codec {
    /// Bytes [`Self::detect`] looks at.
    pub const MAGIC_LEN: usize = 6;

    pub fn detect(head: &[u8]) -> Codec {
        if head.starts_with(&[0x1f, 0x8b]) {
            Codec::Gzip
        } else if head.len() >= 4 && head.starts_with(b"BZh") && (b'1'..=b'9').contains(&head[3]) {
            Codec::Bzip2
        } else if head.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0]) {
            Codec::Xz
        } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
            // A skippable frame first (0x184D2A50..5F, little-endian).
            || (head.len() >= 4 && head[0] & 0xf0 == 0x50 && head[1..4] == [0x2a, 0x4d, 0x18])
        {
            Codec::Zstd
        } else {
            Codec::Plain
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Codec::Plain => "tar",
            Codec::Gzip => "gzip",
            Codec::Bzip2 => "bzip2",
            Codec::Xz => "xz",
            Codec::Zstd => "zstd",
        }
    }
}

/// How decoding restarts at a checkpoint.
#[derive(Clone)]
pub enum Restart {
    /// A fresh decoder at the input offset: a gzip member, zstd frame or
    /// bzip2 stream starts there (or the plain file).
    Fresh,
    /// An xz block starts there, in a stream whose check is `check`.
    XzBlock { check: u8 },
    /// Inside a deflate stream: `bits` (0..8) bits of the byte at the input
    /// offset belong to what follows, and `window` is the 32 KiB of output
    /// before the point.
    Inflate { bits: u8, window: Box<[u8]> },
}

impl std::fmt::Debug for Restart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Restart::Fresh => f.write_str("Fresh"),
            Restart::XzBlock { check } => write!(f, "XzBlock(check {check})"),
            Restart::Inflate { bits, window } => {
                write!(f, "Inflate({bits} bits, {} byte window)", window.len())
            }
        }
    }
}

/// One place decoding can start.
#[derive(Debug, Clone)]
pub struct Checkpoint {
    /// Offset in the decompressed tar stream.
    pub out: u64,
    /// Offset in the compressed container.
    pub input: u64,
    pub restart: Restart,
}

/// An archive's seek index: its codec and checkpoints, sorted by `out`,
/// the first always at 0.
#[derive(Debug)]
pub struct SeekIndex {
    pub codec: Codec,
    pub points: Vec<Checkpoint>,
    /// Length of the decompressed stream.
    pub total_out: u64,
}

impl SeekIndex {
    /// The last checkpoint at or before `out`.
    pub fn checkpoint_for(&self, out: u64) -> &Checkpoint {
        let i = self.points.partition_point(|p| p.out <= out);
        &self.points[i.saturating_sub(1)]
    }

    /// Bytes the checkpoints' windows hold.
    pub fn window_bytes(&self) -> usize {
        self.points
            .iter()
            .map(|p| match &p.restart {
                Restart::Inflate { window, .. } => window.len(),
                _ => 0,
            })
            .sum()
    }
}

/// The seek index shared by every member locator of one archive (it is
/// complete only once indexing ends, hence the cell), and counters of what
/// member reads cost.
#[derive(Debug, Default)]
pub struct SeekShared {
    index: OnceLock<SeekIndex>,
    ring: OnceLock<super::spill::TailRing>,
    decoded: AtomicU64,
    opened: AtomicU64,
}

impl SeekShared {
    pub(crate) fn set(&self, index: SeekIndex) {
        let _ = self.index.set(index);
    }

    pub(crate) fn set_ring(&self, ring: super::spill::TailRing) {
        let _ = self.ring.set(ring);
    }

    /// The tail ring of a solid stream, if one was kept.
    pub fn ring(&self) -> Option<&super::spill::TailRing> {
        self.ring.get()
    }

    /// The seek index (`None` only while the archive is being indexed).
    pub fn index(&self) -> Option<&SeekIndex> {
        self.index.get()
    }

    /// Bytes decompressed by member reads of this archive so far (not
    /// counting the indexing pass). Plain archives decompress nothing.
    pub fn decoded_bytes(&self) -> u64 {
        self.decoded.load(Ordering::Relaxed)
    }

    /// Decoders started from a checkpoint by member reads so far.
    pub fn decoders_opened(&self) -> u64 {
        self.opened.load(Ordering::Relaxed)
    }

    pub(crate) fn count_decoded(&self, n: u64) {
        self.decoded.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn count_opened(&self) {
        self.opened.fetch_add(1, Ordering::Relaxed);
    }
}

/// Initial spacing of checkpoints in decompressed bytes.
pub const INITIAL_SPAN: u64 = 1 << 20;
/// Most checkpoints kept; past it every other one is dropped and the
/// spacing doubles.
pub const MAX_POINTS: usize = 8192;
/// Most bytes of deflate windows kept (16 MiB: ~512 windows); past it
/// every other window is dropped and the spacing doubles.
pub const MAX_WINDOW_BYTES: usize = 16 << 20;

/// Keeps a bounded, roughly evenly spaced subset of offered checkpoints.
#[derive(Debug)]
pub struct Recorder {
    points: Vec<Checkpoint>,
    span: u64,
    window_bytes: usize,
    /// Checkpoints kept so far (thinning does not lower it): the indexing
    /// pass watches it to tell a single-checkpoint stream early.
    pub(crate) accepted: Arc<AtomicUsize>,
}

impl Default for Recorder {
    fn default() -> Self {
        Recorder {
            points: Vec::new(),
            span: INITIAL_SPAN,
            window_bytes: 0,
            accepted: Arc::default(),
        }
    }
}

impl Recorder {
    /// Whether a point at `out` would be kept (so a codec need not build
    /// its window otherwise).
    pub fn wants(&self, out: u64) -> bool {
        match self.points.last() {
            None => true,
            Some(last) => out >= last.out.saturating_add(self.span),
        }
    }

    /// Offers a checkpoint; `restart` is built only if it is kept.
    pub fn offer(&mut self, out: u64, input: u64, restart: impl FnOnce() -> Restart) {
        if !self.wants(out) {
            return;
        }
        let restart = restart();
        self.accepted.fetch_add(1, Ordering::Relaxed);
        if let Restart::Inflate { window, .. } = &restart {
            self.window_bytes += window.len();
        }
        self.points.push(Checkpoint {
            out,
            input,
            restart,
        });
        if self.points.len() > MAX_POINTS || self.window_bytes > MAX_WINDOW_BYTES {
            self.thin();
        }
    }

    /// Drops every other checkpoint after the first, doubling the spacing.
    fn thin(&mut self) {
        let mut i = 0usize;
        self.points.retain(|_| {
            i += 1;
            i % 2 == 1
        });
        self.window_bytes = self
            .points
            .iter()
            .map(|p| match &p.restart {
                Restart::Inflate { window, .. } => window.len(),
                _ => 0,
            })
            .sum();
        self.span = self.span.saturating_mul(2);
    }

    pub fn finish(self, codec: Codec, total_out: u64) -> SeekIndex {
        let mut points = self.points;
        if points.first().is_none_or(|p| p.out != 0) {
            points.insert(
                0,
                Checkpoint {
                    out: 0,
                    input: 0,
                    restart: Restart::Fresh,
                },
            );
        }
        SeekIndex {
            codec,
            points,
            total_out,
        }
    }
}

/// Decoder memory one mount's member reads may hold at once (dictionaries,
/// windows) by default: 512 MiB (`TarFormat::decoder_memory`).
pub const MOUNT_DECODER_MEMORY: u64 = 512 << 20;

/// How long a decoder waits for memory before its read fails.
pub const CHARGE_WAIT: Duration = Duration::from_secs(10);

/// A byte budget decoders charge their dictionary or window to *before*
/// allocating it; a charge that does not fit first has idle decoders
/// evicted (the reclaimer), then waits until others are released. A
/// decoder never waits while holding a charge (it releases the previous
/// block's or frame's first), idle decoders are reclaimable, and a charge
/// larger than the whole budget runs once nothing else is charged. Streams
/// kept open mid-read hold their decoder's charge, though: a reader that
/// keeps many open and waits on yet another could wait on itself, so a
/// charge gives up after [`CHARGE_WAIT`] with a `TimedOut` (`Retryable`)
/// error rather than hang.
pub struct MemBudget {
    limit: u64,
    state: Mutex<BudgetState>,
    cv: Condvar,
    reclaim: OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl std::fmt::Debug for MemBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemBudget")
            .field("limit", &self.limit)
            .field("used", &self.used())
            .finish()
    }
}

#[derive(Debug, Default)]
struct BudgetState {
    used: u64,
    peak: u64,
}

impl MemBudget {
    pub fn new(limit: u64) -> Self {
        MemBudget {
            limit,
            state: Mutex::default(),
            cv: Condvar::new(),
            reclaim: OnceLock::new(),
        }
    }

    /// What frees charged memory not in use (evicts one idle decoder;
    /// `false` when there is none). Set once.
    pub fn set_reclaimer(&self, f: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.reclaim.set(Box::new(f));
    }

    /// Charges `n` bytes, waiting (blocking) while they do not fit. Fails
    /// if `cancel` is set while waiting. Blocking.
    pub fn charge(self: &Arc<Self>, n: u64, cancel: Option<&AtomicBool>) -> io::Result<Charge> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = std::time::Instant::now() + CHARGE_WAIT;
        // One charge larger than the whole budget still runs, alone.
        while st.used > 0 && st.used.saturating_add(n) > self.limit {
            if std::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "no decoder memory for this archive read ({} MiB in use by other reads \
                         of the archive, {} MiB allowed)",
                        st.used >> 20,
                        self.limit >> 20
                    ),
                ));
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(abandoned());
            }
            if let Some(reclaim) = self.reclaim.get() {
                // Outside the lock: the evicted decoder's charge is given
                // back as it drops.
                drop(st);
                let freed = reclaim();
                st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if freed {
                    continue;
                }
            }
            st = self
                .cv
                .wait_timeout(st, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        st.used += n;
        st.peak = st.peak.max(st.used);
        Ok(Charge {
            budget: self.clone(),
            n,
        })
    }

    /// Bytes charged right now.
    pub fn used(&self) -> u64 {
        self.state.lock().map(|s| s.used).unwrap_or(0)
    }

    /// The most ever charged at once.
    pub fn peak(&self) -> u64 {
        self.state.lock().map(|s| s.peak).unwrap_or(0)
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }
}

/// Memory charged to a [`MemBudget`], given back on drop.
#[derive(Debug)]
pub struct Charge {
    budget: Arc<MemBudget>,
    n: u64,
}

impl Charge {
    pub fn bytes(&self) -> u64 {
        self.n
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut st = self.budget.state.lock().unwrap_or_else(|e| e.into_inner());
        st.used = st.used.saturating_sub(self.n);
        drop(st);
        self.budget.cv.notify_all();
    }
}

/// The error a member read gets once its stream was dropped.
pub fn abandoned() -> io::Error {
    io::Error::other("the member read was abandoned")
}

/// A decompressor: fills `out` with the next decompressed bytes; 0 at the
/// end of the stream.
pub trait Decode: Send {
    fn decode(&mut self, out: &mut [u8]) -> io::Result<usize>;

    /// Offset in the container of the next compressed byte to be read.
    fn input_pos(&self) -> u64 {
        0
    }

    /// Bytes of decoder memory (dictionary, window) held right now, as
    /// charged to the mount's [`MemBudget`].
    fn memory(&self) -> u64 {
        0
    }

    /// Moves straight to decompressed offset `to`, forward or back, if
    /// the codec can (the plain codec seeks); `None` if it cannot.
    fn seek_to(&mut self, to: u64) -> Option<io::Result<()>> {
        let _ = to;
        None
    }
}

/// A buffered input that knows its absolute offset in the container.
pub struct InBuf<R> {
    inner: R,
    buf: Box<[u8]>,
    start: usize,
    end: usize,
    /// Offset in the container of `buf[end]` (the next byte `inner` gives).
    next: u64,
    eof: bool,
}

const IN_BUF: usize = 64 * 1024;

// Not every codec uses every helper (builds with only some codec features).
#[allow(dead_code)]
impl<R: Read> InBuf<R> {
    /// `inner` positioned at container offset `at`.
    pub fn new(inner: R, at: u64) -> Self {
        InBuf {
            inner,
            buf: vec![0u8; IN_BUF].into_boxed_slice(),
            start: 0,
            end: 0,
            next: at,
            eof: false,
        }
    }

    /// Container offset of the next unconsumed byte.
    pub fn offset(&self) -> u64 {
        self.next - (self.end - self.start) as u64
    }

    /// The buffered bytes, refilled if empty; empty at the end of input.
    pub fn fill(&mut self) -> io::Result<&[u8]> {
        if self.start == self.end && !self.eof {
            self.start = 0;
            self.end = 0;
            loop {
                match self.inner.read(&mut self.buf) {
                    Ok(0) => {
                        self.eof = true;
                        break;
                    }
                    Ok(n) => {
                        self.end = n;
                        self.next += n as u64;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(&self.buf[self.start..self.end])
    }

    pub fn consume(&mut self, n: usize) {
        debug_assert!(n <= self.end - self.start);
        self.start = (self.start + n).min(self.end);
    }

    /// Reads exactly `out.len()` bytes; `UnexpectedEof` if the input ends.
    pub fn read_exact(&mut self, out: &mut [u8]) -> io::Result<()> {
        let mut done = 0;
        while done < out.len() {
            let avail = self.fill()?;
            if avail.is_empty() {
                return Err(truncated());
            }
            let n = avail.len().min(out.len() - done);
            out[done..done + n].copy_from_slice(&avail[..n]);
            self.consume(n);
            done += n;
        }
        Ok(())
    }

    /// One byte, `None` at the end of input.
    pub fn byte(&mut self) -> io::Result<Option<u8>> {
        let avail = self.fill()?;
        let b = avail.first().copied();
        if b.is_some() {
            self.consume(1);
        }
        Ok(b)
    }

    /// The next `n` bytes without consuming them, if that many are
    /// buffered or can be made so (`n` ≤ the buffer size).
    pub fn peek(&mut self, n: usize) -> io::Result<&[u8]> {
        debug_assert!(n <= IN_BUF);
        if self.end - self.start < n && !self.eof {
            // Move what is left to the front and top it up.
            self.buf.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
            while self.end < n && !self.eof {
                match self.inner.read(&mut self.buf[self.end..]) {
                    Ok(0) => self.eof = true,
                    Ok(k) => {
                        self.end += k;
                        self.next += k as u64;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
        }
        let have = (self.end - self.start).min(n);
        Ok(&self.buf[self.start..self.start + have])
    }
}

pub fn truncated() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "the compressed stream ends early (truncated or corrupt archive)",
    )
}

pub fn corrupt(codec: &str, what: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("corrupt {codec} stream: {what}"),
    )
}

/// The uncompressed container itself.
pub struct PlainDecode<R> {
    inner: R,
}

impl<R: Read + Seek + Send> Decode for PlainDecode<R> {
    fn decode(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.inner.read(out) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => return r,
            }
        }
    }

    fn seek_to(&mut self, to: u64) -> Option<io::Result<()>> {
        // A plain stream is the container: offsets are the same.
        Some(self.inner.seek(SeekFrom::Start(to)).map(|_| ()))
    }
}

fn unsupported(codec: Codec) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "this build of Duet has no {} support (cargo feature of duet-archive)",
            codec.name()
        ),
    )
}

/// The input a decoder reads: the container, positioned anywhere.
pub trait Source: Read + Seek + Send {}
impl<T: Read + Seek + Send> Source for T {}

/// A decoder for the indexing pass from the start of `input`, recording
/// checkpoints into `rec`.
pub fn indexer<'a, R: Read + Send + 'a>(
    codec: Codec,
    input: R,
    rec: &'a mut Recorder,
) -> io::Result<Box<dyn Decode + 'a>> {
    let _ = &rec;
    match codec {
        Codec::Plain => Err(io::Error::other("the plain codec is not decoded")),
        #[cfg(feature = "tar-gz")]
        Codec::Gzip => Ok(Box::new(super::gz::Gz::start(
            InBuf::new(input, 0),
            Some(rec),
        )?)),
        #[cfg(feature = "tar-zstd")]
        Codec::Zstd => Ok(Box::new(super::zst::Zst::new(
            InBuf::new(input, 0),
            Some(rec),
        )?)),
        #[cfg(feature = "tar-bz2")]
        Codec::Bzip2 => Ok(Box::new(super::bz2::Bz2::new(
            InBuf::new(input, 0),
            Some(rec),
        ))),
        #[cfg(feature = "tar-xz")]
        Codec::Xz => Ok(Box::new(super::xz::Xz::new(
            InBuf::new(input, 0),
            Some(rec),
            None,
        ))),
        #[allow(unreachable_patterns)]
        other => {
            let _ = input;
            Err(unsupported(other))
        }
    }
}

/// A decoder for member reads, starting at checkpoint `cp` of `index`,
/// over `input` (the container; it is positioned here).
pub fn reader(
    index: &SeekIndex,
    cp: &Checkpoint,
    mut input: Box<dyn Source>,
    budget: Option<Arc<MemBudget>>,
) -> io::Result<Box<dyn Decode>> {
    let _ = &budget;
    input.seek(SeekFrom::Start(cp.input))?;
    match index.codec {
        Codec::Plain => Ok(Box::new(PlainDecode { inner: input })),
        #[cfg(feature = "tar-gz")]
        Codec::Gzip => Ok(Box::new(super::gz::Gz::resume(
            InBuf::new(input, cp.input),
            &cp.restart,
        )?)),
        #[cfg(feature = "tar-zstd")]
        Codec::Zstd => Ok(Box::new(
            super::zst::Zst::new(InBuf::new(input, cp.input), None)?.with_budget(budget),
        )),
        #[cfg(feature = "tar-bz2")]
        Codec::Bzip2 => Ok(Box::new(super::bz2::Bz2::new(
            InBuf::new(input, cp.input),
            None,
        ))),
        #[cfg(feature = "tar-xz")]
        Codec::Xz => Ok(Box::new(
            super::xz::Xz::resume(InBuf::new(input, cp.input), &cp.restart).with_budget(budget),
        )),
        #[allow(unreachable_patterns)]
        other => Err(unsupported(other)),
    }
}

/// Decompresses the first `want` bytes of `head` (a file's first bytes) if
/// the codec can do so from a prefix cheaply, for probing.
pub fn head_bytes(codec: Codec, head: &[u8], want: usize) -> Option<Vec<u8>> {
    if codec == Codec::Plain {
        return Some(head[..head.len().min(want)].to_vec());
    }
    let dec: Option<Box<dyn Decode + '_>> = match codec {
        #[cfg(feature = "tar-gz")]
        Codec::Gzip => Some(Box::new(
            super::gz::Gz::start(InBuf::new(head, 0), None).ok()?,
        )),
        #[cfg(feature = "tar-zstd")]
        Codec::Zstd => Some(Box::new(
            super::zst::Zst::with_window_log_max(
                InBuf::new(head, 0),
                None,
                Some(super::zst::PROBE_WINDOW_LOG),
            )
            .ok()?,
        )),
        // Within the first `want` bytes no match reaches further back than
        // `want`: a small dictionary decodes them (a hostile header cannot
        // make the probe allocate).
        #[cfg(feature = "tar-xz")]
        Codec::Xz => Some(Box::new(super::xz::Xz::new(
            InBuf::new(head, 0),
            None,
            Some(4096.max(want as u32)),
        ))),
        // A bzip2 block (up to 900 kB) must be complete before any output:
        // more than a probe reads. Codecs not built in are not probed.
        _ => None,
    };
    let mut dec = dec?;
    let mut out = vec![0u8; want];
    let mut filled = 0;
    while filled < want {
        match dec.decode(&mut out[filled..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => filled += n,
        }
    }
    out.truncate(filled);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_detection() {
        assert_eq!(Codec::detect(&[0x1f, 0x8b, 8]), Codec::Gzip);
        assert_eq!(Codec::detect(b"BZh91AY"), Codec::Bzip2);
        assert_eq!(Codec::detect(b"BZh0"), Codec::Plain);
        assert_eq!(Codec::detect(&[0xfd, b'7', b'z', b'X', b'Z', 0]), Codec::Xz);
        assert_eq!(Codec::detect(&[0x28, 0xb5, 0x2f, 0xfd]), Codec::Zstd);
        assert_eq!(Codec::detect(&[0x50, 0x2a, 0x4d, 0x18]), Codec::Zstd);
        assert_eq!(Codec::detect(b"ustar"), Codec::Plain);
        assert_eq!(Codec::detect(b""), Codec::Plain);
    }

    #[test]
    fn the_recorder_keeps_a_bounded_evenly_spaced_set() {
        let mut r = Recorder::default();
        for i in 0..100_000u64 {
            r.offer(i * 4096, i, || Restart::Fresh);
        }
        let idx = r.finish(Codec::Zstd, 100_000 * 4096);
        assert!(idx.points.len() <= MAX_POINTS);
        assert_eq!(idx.points[0].out, 0);
        assert!(idx.points.windows(2).all(|w| w[0].out < w[1].out));
        // Roughly even: no gap more than twice the smallest span after thinning.
        let max_gap = idx.points.windows(2).map(|w| w[1].out - w[0].out).max();
        assert!(max_gap.unwrap() <= 4 * INITIAL_SPAN);
        assert_eq!(idx.checkpoint_for(5).out, 0);
        let last = idx.points.last().unwrap().out;
        assert_eq!(idx.checkpoint_for(u64::MAX).out, last);
    }

    #[test]
    fn windows_are_bounded() {
        let mut r = Recorder::default();
        for i in 0..10_000u64 {
            r.offer(i * INITIAL_SPAN, i, || Restart::Inflate {
                bits: 0,
                window: vec![0u8; 32 * 1024].into_boxed_slice(),
            });
        }
        let idx = r.finish(Codec::Gzip, 10_000 * INITIAL_SPAN);
        assert!(idx.window_bytes() <= MAX_WINDOW_BYTES);
        assert!(idx.points.len() > 100);
    }
}
