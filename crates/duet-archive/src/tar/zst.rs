// SPDX-License-Identifier: MIT
//! zstd, with every frame start a checkpoint.
//!
//! `ZSTD_decompressStream` returns 0 exactly when a frame has been decoded
//! and flushed, so the input offset at that moment is where the next frame
//! (or skippable frame) starts: a decoder can begin there with no state.
//! Files written by `zstd -T` / `tar --zstd` are a single frame and get one
//! checkpoint; `pzstd`, `zstd --rsyncable`-style splitters and the seekable
//! format write many.
//!
//! The window is capped at zstd's default decompression limit (2^27,
//! 128 MiB): a frame asking for more fails with a clear error instead of
//! allocating what a hostile header asks. Frame checksums are verified by
//! libzstd when present.

use std::io;
use std::sync::Arc;

use zstd::zstd_safe::{DCtx, DParameter, InBuffer, OutBuffer, get_error_name};

use super::codec::{Decode, InBuf, Recorder, Restart, corrupt, truncated};
use crate::solid::budget::{Charge, MemBudget};
use crate::solid::source::Caller;

/// zstd's default decompression window limit (2^27).
const MAX_WINDOW: u64 = 1 << 27;

pub struct Zst<'a, R> {
    input: InBuf<R>,
    d: DCtx<'static>,
    in_frame: bool,
    out_total: u64,
    rec: Option<&'a mut Recorder>,
    budget: Option<Arc<MemBudget>>,
    caller: Caller,
    /// The current frame's window, charged to `budget`.
    charge: Option<Charge>,
    window: u64,
}

/// The memory a frame starting with `h` will need: its window (capped at
/// what the decoder accepts) plus block buffers; 0 for a skippable frame.
/// A header too short or unknown is assumed to need the most.
fn frame_memory(h: &[u8]) -> u64 {
    const BLOCKS: u64 = 256 * 1024;
    if h.len() >= 4 && h[0] & 0xf0 == 0x50 && h[1..4] == [0x2a, 0x4d, 0x18] {
        return 0;
    }
    if h.len() < 6 || h[..4] != [0x28, 0xb5, 0x2f, 0xfd] {
        return MAX_WINDOW + BLOCKS;
    }
    let fhd = h[4];
    let single = fhd & 0x20 != 0;
    let window = if !single {
        let wd = h[5];
        let base = 1u64 << (10 + u32::from(wd >> 3));
        base + (base / 8) * u64::from(wd & 7)
    } else {
        // Single segment: the window is the content size.
        let did = [0usize, 1, 2, 4][usize::from(fhd & 3)];
        let fcs = [1usize, 2, 4, 8][usize::from(fhd >> 6)];
        let at = 5 + did;
        match h.get(at..at + fcs) {
            Some(b) => {
                let mut v = [0u8; 8];
                v[..fcs].copy_from_slice(b);
                let n = u64::from_le_bytes(v);
                if fcs == 2 { n + 256 } else { n }
            }
            None => MAX_WINDOW,
        }
    };
    window.min(MAX_WINDOW) + BLOCKS
}

/// The window a probe accepts (8 MiB, `zstd -19`'s): probing a hostile
/// head allocates no more than that.
pub const PROBE_WINDOW_LOG: u32 = 23;

impl<'a, R: io::Read + Send> Zst<'a, R> {
    pub fn new(input: InBuf<R>, rec: Option<&'a mut Recorder>) -> io::Result<Self> {
        Self::with_window_log_max(input, rec, None)
    }

    /// A decoder refusing frames whose window is over `2^log` bytes.
    pub fn with_window_log_max(
        input: InBuf<R>,
        rec: Option<&'a mut Recorder>,
        log: Option<u32>,
    ) -> io::Result<Self> {
        let mut d =
            DCtx::try_create().ok_or_else(|| io::Error::other("cannot create a zstd context"))?;
        if let Some(log) = log {
            d.set_parameter(DParameter::WindowLogMax(log))
                .map_err(|code| corrupt("zstd", get_error_name(code)))?;
        }
        Ok(Zst {
            input,
            d,
            in_frame: false,
            out_total: 0,
            rec,
            budget: None,
            caller: Caller::default(),
            charge: None,
            window: 0,
        })
    }

    /// Charges every frame's window to `budget` before decoding it,
    /// waiting as long as `caller` does.
    pub fn with_budget(mut self, budget: Option<Arc<MemBudget>>, caller: Caller) -> Self {
        self.budget = budget;
        self.caller = caller;
        self
    }
}

impl<R: io::Read + Send> Decode for Zst<'_, R> {
    fn input_pos(&self) -> u64 {
        self.input.offset()
    }

    fn memory(&self) -> u64 {
        self.window
    }

    fn decode(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut stalls = 0u32;
        loop {
            let at = self.input.offset();
            if self.input.fill()?.is_empty() {
                if self.in_frame {
                    return Err(truncated());
                }
                return Ok(0);
            }
            if !self.in_frame {
                self.in_frame = true;
                let out_at = self.out_total;
                if let Some(rec) = self.rec.as_deref_mut() {
                    rec.offer(out_at, at, || Restart::Fresh);
                }
                if let Some(b) = self.budget.clone() {
                    // libzstd keeps the largest window it has allocated, so
                    // the charge is the largest frame's. Raising it lets
                    // the old charge go first: never wait holding one.
                    let need = frame_memory(self.input.peek(18)?);
                    if need > self.window {
                        self.charge = None;
                        self.charge = Some(b.charge(need, Some(&|| self.caller.gone()))?);
                        self.window = need;
                    }
                }
            }
            let data = self.input.fill()?;
            let mut inb = InBuffer::around(data);
            let mut outb = OutBuffer::around(&mut *out);
            let r = self
                .d
                .decompress_stream(&mut outb, &mut inb)
                .map_err(|code| corrupt("zstd", get_error_name(code)))?;
            let used = inb.pos();
            let made = outb.pos();
            self.input.consume(used);
            self.out_total += made as u64;
            if r == 0 {
                self.in_frame = false;
            }
            if made > 0 {
                return Ok(made);
            }
            if used == 0 {
                stalls += 1;
                if stalls > 4 {
                    return Err(corrupt("zstd", "the decoder made no progress"));
                }
            }
        }
    }
}
