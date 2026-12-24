// SPDX-License-Identifier: MIT
//! bzip2, with every stream start a checkpoint.
//!
//! bzip2 blocks are independent, but they start at arbitrary *bit*
//! offsets and the only way to find one is to search for its 48-bit magic,
//! which also occurs inside compressed data. Rather than guess, only stream
//! boundaries are checkpoints: `pbzip2` (and `lbzip2 -n`-style parallel
//! compressors that concatenate streams) give one per 900 kB block, plain
//! `bzip2` gives a single stream and one checkpoint
//! (`known_issues.md`, T-6.1.4). Each stream's CRC is verified by the
//! decoder; data after the last stream that is not another stream is
//! ignored, as `bzip2 -d` does.

use std::io;

use bzip2::{Decompress, Status};

use super::codec::{Decode, InBuf, Recorder, Restart, corrupt, truncated};

pub struct Bz2<'a, R> {
    input: InBuf<R>,
    d: Option<Decompress>,
    streams: u64,
    done: bool,
    out_total: u64,
    rec: Option<&'a mut Recorder>,
}

impl<'a, R: io::Read + Send> Bz2<'a, R> {
    pub fn new(input: InBuf<R>, rec: Option<&'a mut Recorder>) -> Self {
        Bz2 {
            input,
            d: None,
            streams: 0,
            done: false,
            out_total: 0,
            rec,
        }
    }

    /// Starts the next stream; `false` if none follows.
    fn next_stream(&mut self) -> io::Result<bool> {
        let at = self.input.offset();
        let head = self.input.peek(4)?;
        if head.is_empty() && self.streams > 0 {
            return Ok(false);
        }
        let magic = head.len() == 4 && head.starts_with(b"BZh") && (b'1'..=b'9').contains(&head[3]);
        if !magic {
            if self.streams == 0 {
                return Err(corrupt("bzip2", "not a bzip2 stream"));
            }
            tracing::debug!(offset = at, "data after the last bzip2 stream ignored");
            return Ok(false);
        }
        self.d = Some(Decompress::new(false));
        self.streams += 1;
        let out_at = self.out_total;
        if let Some(rec) = self.rec.as_deref_mut() {
            rec.offer(out_at, at, || Restart::Fresh);
        }
        Ok(true)
    }
}

impl<R: io::Read + Send> Decode for Bz2<'_, R> {
    fn input_pos(&self) -> u64 {
        self.input.offset()
    }

    fn decode(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut stalls = 0u32;
        loop {
            if self.done {
                return Ok(0);
            }
            if self.d.is_none() && !self.next_stream()? {
                self.done = true;
                return Ok(0);
            }
            let Some(d) = self.d.as_mut() else {
                continue;
            };
            let data = self.input.fill()?;
            let at_end = data.is_empty();
            let (in0, out0) = (d.total_in(), d.total_out());
            let status = d.decompress(data, out).map_err(|e| corrupt("bzip2", e))?;
            let used = (d.total_in() - in0) as usize;
            let made = (d.total_out() - out0) as usize;
            self.input.consume(used);
            self.out_total += made as u64;
            if matches!(status, Status::StreamEnd) {
                self.d = None;
            }
            if made > 0 {
                return Ok(made);
            }
            if used == 0 && self.d.is_some() {
                if at_end {
                    return Err(truncated());
                }
                stalls += 1;
                if stalls > 4 {
                    return Err(corrupt("bzip2", "the decoder made no progress"));
                }
            }
        }
    }
}
