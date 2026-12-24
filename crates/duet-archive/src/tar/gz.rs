// SPDX-License-Identifier: MIT
//! gzip with zran-style random access (after zlib's `examples/zran.c`).
//!
//! The gzip wrapper (RFC 1952: header, deflate body, CRC-32 + ISIZE
//! trailer; members may be concatenated) is parsed here; the deflate body
//! goes through zlib-rs's raw inflate. While indexing, inflate runs with
//! `Z_BLOCK`, so it stops at every deflate block boundary; there the
//! [`Recorder`] may keep a checkpoint: the bit position and the last
//! 32 KiB of output (`inflateGetDictionary`). Resuming primes a fresh raw
//! inflate with those bits (`inflatePrime`) and window
//! (`inflateSetDictionary`). Member starts are checkpoints of their own.
//!
//! CRC-32 and ISIZE are verified for every member decoded from its start
//! (the whole file, during indexing); a read resumed inside a member
//! cannot verify that member's CRC.
//!
//! This is the crate's only `unsafe`: the calls into zlib-rs's C API. The
//! stream lives in a `Box` (zlib keeps a pointer to it), is used by one
//! owner at a time, and every pointer handed over points into a live
//! slice for the duration of the call.

use std::io;
use std::os::raw::c_int;

use libz_rs_sys as z;

use super::codec::{Decode, InBuf, Recorder, Restart, corrupt, truncated};

const WINDOW: usize = 32 * 1024;

/// A raw (headerless) inflate stream.
struct Inflate {
    strm: Box<z::z_stream>,
}

// SAFETY: the stream's state is owned by this value alone and only used
// through `&mut self`; zlib-rs keeps no thread-local state.
unsafe impl Send for Inflate {}

impl Inflate {
    fn new() -> io::Result<Self> {
        let mut strm = Box::new(z::z_stream::default());
        // SAFETY: `strm` is a default-initialised stream (zalloc/zfree
        // None, opaque null: zlib-rs uses its own allocator); the version
        // and size are this library's own.
        let r = unsafe {
            z::inflateInit2_(
                &mut *strm,
                -15,
                z::zlibVersion(),
                std::mem::size_of::<z::z_stream>() as c_int,
            )
        };
        if r != z::Z_OK {
            return Err(io::Error::other(format!("inflateInit2 failed ({r})")));
        }
        Ok(Inflate { strm })
    }

    fn reset(&mut self) -> io::Result<()> {
        // SAFETY: an initialised stream.
        let r = unsafe { z::inflateReset(&mut *self.strm) };
        ok(r, "inflateReset")
    }

    fn prime(&mut self, bits: u8, value: u8) -> io::Result<()> {
        // SAFETY: an initialised stream; bits < 8.
        let r = unsafe { z::inflatePrime(&mut *self.strm, c_int::from(bits), c_int::from(value)) };
        ok(r, "inflatePrime")
    }

    fn set_dictionary(&mut self, dict: &[u8]) -> io::Result<()> {
        // SAFETY: an initialised stream; `dict` is live for the call and
        // at most 32 KiB long.
        let r = unsafe {
            z::inflateSetDictionary(&mut *self.strm, dict.as_ptr(), dict.len() as z::uInt)
        };
        ok(r, "inflateSetDictionary")
    }

    fn dictionary(&self) -> io::Result<Box<[u8]>> {
        let mut buf = vec![0u8; WINDOW];
        let mut len: z::uInt = 0;
        // SAFETY: an initialised stream; `buf` has room for the largest
        // window (32 KiB) zlib may copy out.
        let r = unsafe { z::inflateGetDictionary(&*self.strm, buf.as_mut_ptr(), &mut len) };
        ok(r, "inflateGetDictionary")?;
        buf.truncate((len as usize).min(WINDOW));
        Ok(buf.into_boxed_slice())
    }

    /// One `inflate` call: (status, input consumed, output produced).
    fn inflate(&mut self, input: &[u8], out: &mut [u8], flush: c_int) -> (c_int, usize, usize) {
        let in_len = input.len().min(z::uInt::MAX as usize);
        let out_len = out.len().min(z::uInt::MAX as usize);
        self.strm.next_in = input.as_ptr();
        self.strm.avail_in = in_len as z::uInt;
        self.strm.next_out = out.as_mut_ptr();
        self.strm.avail_out = out_len as z::uInt;
        // SAFETY: an initialised stream; next_in/next_out point into
        // `input`/`out`, live for the call, with their lengths.
        let r = unsafe { z::inflate(&mut *self.strm, flush) };
        let used = in_len - self.strm.avail_in as usize;
        let made = out_len - self.strm.avail_out as usize;
        // Leave no pointers into the caller's buffers behind.
        self.strm.next_in = std::ptr::null();
        self.strm.avail_in = 0;
        self.strm.next_out = std::ptr::null_mut();
        self.strm.avail_out = 0;
        (r, used, made)
    }

    fn data_type(&self) -> c_int {
        self.strm.data_type
    }
}

impl Drop for Inflate {
    fn drop(&mut self) {
        // SAFETY: an initialised stream, ended once.
        unsafe {
            z::inflateEnd(&mut *self.strm);
        }
    }
}

fn ok(r: c_int, what: &str) -> io::Result<()> {
    if r == z::Z_OK {
        Ok(())
    } else {
        Err(io::Error::other(format!("{what} failed ({r})")))
    }
}

fn crc32(crc: u32, data: &[u8]) -> u32 {
    zlib_rs::crc32::crc32(crc, data)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Header,
    Body,
    Trailer,
    Done,
}

/// A gzip decoder over `InBuf<R>`.
pub struct Gz<'a, R> {
    input: InBuf<R>,
    z: Inflate,
    state: State,
    /// Members started so far (a non-gzip tail after one is ignored, as
    /// `gzip -d` does).
    members: u64,
    /// CRC-32 and length of the current member, when it was decoded from
    /// its start.
    crc: Option<(u32, u32)>,
    out_total: u64,
    rec: Option<&'a mut Recorder>,
}

impl<'a, R: io::Read + Send> Gz<'a, R> {
    /// A decoder at the start of a gzip member.
    pub fn start(input: InBuf<R>, rec: Option<&'a mut Recorder>) -> io::Result<Self> {
        Ok(Gz {
            input,
            z: Inflate::new()?,
            state: State::Header,
            members: 0,
            crc: None,
            out_total: 0,
            rec,
        })
    }

    /// A decoder at checkpoint `restart`, `input` positioned at its input
    /// offset.
    pub fn resume(mut input: InBuf<R>, restart: &Restart) -> io::Result<Self> {
        match restart {
            Restart::Inflate { bits, window } => {
                let mut z = Inflate::new()?;
                if *bits > 0 {
                    let b = input.byte()?.ok_or_else(truncated)?;
                    z.prime(*bits, b >> (8 - bits))?;
                }
                z.set_dictionary(window)?;
                Ok(Gz {
                    input,
                    z,
                    state: State::Body,
                    // Inside a member: what follows its end must be another
                    // member or nothing.
                    members: 1,
                    crc: None,
                    out_total: 0,
                    rec: None,
                })
            }
            _ => Self::start(input, None),
        }
    }

    /// Parses a member header; `false` at the end of the input (or a
    /// non-gzip tail after the first member).
    fn header(&mut self) -> io::Result<bool> {
        let start = self.input.offset();
        let head = self.input.peek(10)?;
        if head.is_empty() {
            if self.members == 0 {
                return Err(truncated());
            }
            return Ok(false);
        }
        if head.len() < 2 || head[0] != 0x1f || head[1] != 0x8b {
            if self.members == 0 {
                return Err(corrupt("gzip", "not a gzip stream"));
            }
            tracing::debug!(offset = start, "data after the last gzip member ignored");
            return Ok(false);
        }
        let mut h = [0u8; 10];
        self.input.read_exact(&mut h)?;
        if h[2] != 8 {
            return Err(corrupt("gzip", "unknown compression method"));
        }
        let flags = h[3];
        if flags & 0xe0 != 0 {
            return Err(corrupt("gzip", "reserved header flags set"));
        }
        if flags & 0x04 != 0 {
            let mut x = [0u8; 2];
            self.input.read_exact(&mut x)?;
            let mut skip = usize::from(u16::from_le_bytes(x));
            let mut buf = [0u8; 512];
            while skip > 0 {
                let n = skip.min(buf.len());
                self.input.read_exact(&mut buf[..n])?;
                skip -= n;
            }
        }
        for flag in [0x08, 0x10] {
            // File name, comment: NUL-terminated, skipped without storing.
            if flags & flag != 0 {
                loop {
                    match self.input.byte()? {
                        Some(0) => break,
                        Some(_) => {}
                        None => return Err(truncated()),
                    }
                }
            }
        }
        if flags & 0x02 != 0 {
            let mut c = [0u8; 2];
            self.input.read_exact(&mut c)?;
        }
        self.z.reset()?;
        self.crc = Some((0, 0));
        self.members += 1;
        let out = self.out_total;
        if let Some(rec) = self.rec.as_deref_mut() {
            rec.offer(out, start, || Restart::Fresh);
        }
        Ok(true)
    }

    fn trailer(&mut self) -> io::Result<()> {
        let mut t = [0u8; 8];
        self.input.read_exact(&mut t)?;
        if let Some((crc, len)) = self.crc.take() {
            let want_crc = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
            let want_len = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
            if crc != want_crc {
                return Err(corrupt("gzip", "CRC-32 mismatch"));
            }
            if len != want_len {
                return Err(corrupt("gzip", "length mismatch"));
            }
        }
        Ok(())
    }
}

impl<R: io::Read + Send> Decode for Gz<'_, R> {
    fn input_pos(&self) -> u64 {
        self.input.offset()
    }

    fn decode(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        // Calls that neither consume nor produce (a block boundary under
        // `Z_BLOCK` can do that once); more in a row is a stuck stream.
        let mut stalls = 0u32;
        loop {
            match self.state {
                State::Done => return Ok(0),
                State::Header => {
                    self.state = if self.header()? {
                        State::Body
                    } else {
                        State::Done
                    };
                }
                State::Trailer => {
                    self.trailer()?;
                    self.state = State::Header;
                }
                State::Body => {
                    let recording = self.rec.is_some();
                    let avail = self.input.fill()?;
                    let at_end = avail.is_empty();
                    let flush = if recording { z::Z_BLOCK } else { z::Z_NO_FLUSH };
                    let (r, used, made) = self.z.inflate(avail, out, flush);
                    self.input.consume(used);
                    if let Some((crc, len)) = &mut self.crc {
                        *crc = crc32(*crc, &out[..made]);
                        *len = len.wrapping_add(made as u32);
                    }
                    self.out_total += made as u64;
                    match r {
                        z::Z_STREAM_END => self.state = State::Trailer,
                        z::Z_OK => {}
                        z::Z_BUF_ERROR if used == 0 && made == 0 => {
                            if at_end {
                                return Err(truncated());
                            }
                            return Err(corrupt("gzip", "inflate made no progress"));
                        }
                        z::Z_BUF_ERROR => {}
                        z::Z_NEED_DICT => {
                            return Err(corrupt("gzip", "a preset dictionary is required"));
                        }
                        e => return Err(corrupt("gzip", format!("inflate error {e}"))),
                    }
                    let dt = self.z.data_type();
                    // At a block boundary that is not the end of the stream.
                    if self.state == State::Body && dt & 128 != 0 && dt & 64 == 0 {
                        let bits = (dt & 7) as u8;
                        let input = self.input.offset() - u64::from(bits > 0);
                        let out_at = self.out_total;
                        if let Some(rec) = self.rec.as_deref_mut()
                            && rec.wants(out_at)
                        {
                            let window = self.z.dictionary()?;
                            rec.offer(out_at, input, || Restart::Inflate { bits, window });
                        }
                    }
                    if made > 0 {
                        return Ok(made);
                    }
                    if used == 0 && self.state == State::Body {
                        if at_end {
                            return Err(truncated());
                        }
                        stalls += 1;
                        if stalls > 4 {
                            return Err(corrupt("gzip", "inflate made no progress"));
                        }
                    }
                }
            }
        }
    }
}
