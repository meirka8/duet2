// SPDX-License-Identifier: MIT
//! xz, walked block by block, with every block start a checkpoint.
//!
//! The container (stream header, blocks, index, footer, stream padding;
//! streams may be concatenated) is parsed here; each block's LZMA2 data
//! (optionally behind one delta or BCJ pre-filter) goes through
//! `lzma-rust2`'s push decoder, which reports exactly how much input it
//! used, so the walker always knows where the next block starts. A block
//! can be decoded on its own (LZMA2 resets its dictionary at a block
//! start), so a decoder may begin at any block. `xz -T` (the default since
//! xz 5.6) and `pixz` write many blocks; single-threaded `xz` writes one.
//!
//! Verified while walking: header CRC-32s, the block checks (CRC-32,
//! CRC-64, SHA-256; reserved check ids are skipped), sizes declared in
//! block headers, padding, and -- for a stream decoded from its start --
//! the index against the blocks actually seen, and the footer. A block's
//! dictionary is capped by its declared uncompressed size, and at
//! [`MEM_LIMIT_KB`] in all; member reads charge it to the mount's
//! [`MemBudget`] before it is allocated.

use std::io;

use std::sync::Arc;

use lzma_rust2::{Action, FilterConfig, FilterType, Lzma2Stream, Status};
use sha2::Digest;

use super::codec::{Decode, InBuf, Recorder, Restart, corrupt, truncated};
use crate::solid::budget::{Charge, MemBudget};
use crate::solid::source::Caller;

/// The largest dictionary a block may have: 128 MiB (`xz -9` and `-9e` have
/// 64 MiB; larger ones are custom settings).
pub const MEM_LIMIT_KB: u32 = 128 * 1024;

/// What the decoder counts on top of the dictionary (40 KiB), and some.
const OVERHEAD_KB: u32 = 1024;

const MAGIC: [u8; 6] = [0xfd, b'7', b'z', b'X', b'Z', 0];

const fn crc32_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const fn crc64_table() -> [u64; 256] {
    let mut t = [0u64; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u64;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xc96c_5795_d787_0f42 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC32: [u32; 256] = crc32_table();
static CRC64: [u64; 256] = crc64_table();

/// A running CRC-32 (IEEE).
#[derive(Clone, Copy)]
struct Crc32(u32);

impl Crc32 {
    fn new() -> Self {
        Crc32(!0)
    }
    fn update(&mut self, data: &[u8]) {
        let mut c = self.0;
        for &b in data {
            c = CRC32[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
        }
        self.0 = c;
    }
    fn value(self) -> u32 {
        !self.0
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut c = Crc32::new();
    c.update(data);
    c.value()
}

/// A block's integrity check as it accumulates.
enum Check {
    None,
    Crc32(Crc32),
    Crc64(u64),
    Sha256(Box<sha2::Sha256>),
    /// Read and skipped, not verified (reserved check ids).
    Skip,
}

impl Check {
    fn new(id: u8) -> Self {
        match id {
            0 => Check::None,
            1 => Check::Crc32(Crc32::new()),
            4 => Check::Crc64(!0),
            10 => Check::Sha256(Box::default()),
            _ => Check::Skip,
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Check::Crc32(c) => c.update(data),
            Check::Crc64(c) => {
                let mut v = *c;
                for &b in data {
                    v = CRC64[((v ^ u64::from(b)) & 0xff) as usize] ^ (v >> 8);
                }
                *c = v;
            }
            Check::Sha256(h) => h.update(data),
            Check::None | Check::Skip => {}
        }
    }

    fn verify(&self, stored: &[u8]) -> bool {
        match self {
            Check::Crc32(c) => stored == c.value().to_le_bytes(),
            Check::Crc64(c) => stored == (!*c).to_le_bytes(),
            Check::Sha256(h) => stored == h.clone().finalize().as_slice(),
            Check::None | Check::Skip => true,
        }
    }
}

/// The size of the check field for check id `id` (xz spec, 2.1.1.2).
fn check_size(id: u8) -> usize {
    match id {
        0 => 0,
        1..=3 => 4,
        4..=6 => 8,
        7..=9 => 16,
        10..=12 => 32,
        _ => 64,
    }
}

/// What the index of a stream must agree with: its blocks as decoded.
#[derive(Default)]
struct Records {
    count: u64,
    unpadded: u64,
    uncompressed: u64,
    crc: Option<Crc32>,
}

impl Records {
    fn add(&mut self, unpadded: u64, uncompressed: u64) {
        self.count += 1;
        self.unpadded = self.unpadded.wrapping_add(unpadded);
        self.uncompressed = self.uncompressed.wrapping_add(uncompressed);
        let crc = self.crc.get_or_insert_with(Crc32::new);
        crc.update(&unpadded.to_le_bytes());
        crc.update(&uncompressed.to_le_bytes());
    }

    fn same(&self, other: &Records) -> bool {
        self.count == other.count
            && self.unpadded == other.unpadded
            && self.uncompressed == other.uncompressed
            && self.crc.map(Crc32::value) == other.crc.map(Crc32::value)
    }
}

struct Block {
    lz: Lzma2Stream,
    header_len: u64,
    used: u64,
    made: u64,
    declared_compressed: Option<u64>,
    declared_uncompressed: Option<u64>,
    check: Check,
    /// The dictionary's share of the mount's decoder memory.
    _charge: Option<Charge>,
    dict: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    StreamHeader,
    Blocks,
    Done,
}

pub struct Xz<'a, R> {
    input: InBuf<R>,
    state: State,
    /// The current stream's check id and header flags.
    check: u8,
    /// Blocks of the current stream, when it was decoded from its start.
    seen: Option<Records>,
    block: Option<Block>,
    streams: u64,
    max_dict: Option<u32>,
    out_total: u64,
    rec: Option<&'a mut Recorder>,
    budget: Option<Arc<MemBudget>>,
    caller: Caller,
}

impl<'a, R: io::Read + Send> Xz<'a, R> {
    /// A walker at the start of an xz stream. `max_dict` caps every
    /// block's dictionary (the probe decodes only a prefix).
    pub fn new(input: InBuf<R>, rec: Option<&'a mut Recorder>, max_dict: Option<u32>) -> Self {
        Xz {
            input,
            state: State::StreamHeader,
            check: 0,
            seen: None,
            block: None,
            streams: 0,
            max_dict,
            out_total: 0,
            rec,
            budget: None,
            caller: Caller::default(),
        }
    }

    /// Charges every block's dictionary to `budget` before allocating it,
    /// waiting as long as `caller` does.
    pub fn with_budget(mut self, budget: Option<Arc<MemBudget>>, caller: Caller) -> Self {
        self.budget = budget;
        self.caller = caller;
        self
    }

    /// A walker at checkpoint `restart`.
    pub fn resume(input: InBuf<R>, restart: &Restart) -> Self {
        let mut x = Self::new(input, None, None);
        if let Restart::XzBlock { check } = restart {
            x.state = State::Blocks;
            x.check = *check;
            x.streams = 1;
        }
        x
    }

    fn stream_header(&mut self) -> io::Result<bool> {
        if self.streams > 0 {
            // Stream padding: zeros, in fours.
            loop {
                let p = self.input.peek(4)?;
                if p.len() == 4 && p == [0, 0, 0, 0] {
                    self.input.consume(4);
                } else {
                    break;
                }
            }
            let rest = self.input.peek(6)?;
            if rest.is_empty() {
                return Ok(false);
            }
            if rest != MAGIC {
                tracing::debug!(
                    offset = self.input.offset(),
                    "data after the last xz stream ignored"
                );
                return Ok(false);
            }
        }
        let at = self.input.offset();
        let mut h = [0u8; 12];
        self.input.read_exact(&mut h)?;
        if h[..6] != MAGIC {
            return Err(corrupt("xz", "not an xz stream"));
        }
        if u32::from_le_bytes([h[8], h[9], h[10], h[11]]) != crc32(&h[6..8]) {
            return Err(corrupt("xz", "stream header CRC mismatch"));
        }
        if h[6] != 0 || h[7] & 0xf0 != 0 {
            return Err(corrupt("xz", "unsupported stream flags"));
        }
        self.check = h[7];
        self.seen = Some(Records::default());
        self.streams += 1;
        let out = self.out_total;
        if let Some(rec) = self.rec.as_deref_mut() {
            rec.offer(out, at, || Restart::Fresh);
        }
        Ok(true)
    }

    /// Reads a block header whose first byte `size_byte` was already read.
    fn block_header(&mut self, size_byte: u8, at: u64) -> io::Result<()> {
        let len = (usize::from(size_byte) + 1) * 4;
        let mut h = [0u8; 1024];
        h[0] = size_byte;
        self.input.read_exact(&mut h[1..len])?;
        let h = &h[..len];
        let (body, crc) = h.split_at(len - 4);
        if u32::from_le_bytes([crc[0], crc[1], crc[2], crc[3]]) != crc32(body) {
            return Err(corrupt("xz", "block header CRC mismatch"));
        }
        let flags = body[1];
        if flags & 0x3c != 0 {
            return Err(corrupt("xz", "reserved block flags set"));
        }
        let mut p = &body[2..];
        let declared_compressed = if flags & 0x40 != 0 {
            Some(varint(&mut p)?)
        } else {
            None
        };
        let declared_uncompressed = if flags & 0x80 != 0 {
            Some(varint(&mut p)?)
        } else {
            None
        };
        let filters = usize::from(flags & 3) + 1;
        let mut pre: Option<FilterConfig> = None;
        let mut dict: Option<u32> = None;
        for i in 0..filters {
            let id = varint(&mut p)?;
            let props_len = usize::try_from(varint(&mut p)?).unwrap_or(usize::MAX);
            if props_len > p.len() {
                return Err(corrupt("xz", "filter properties past the header"));
            }
            let (props, rest) = p.split_at(props_len);
            p = rest;
            let last = i + 1 == filters;
            match (id, last) {
                (0x21, true) => {
                    if props.len() != 1 || props[0] > 40 {
                        return Err(corrupt("xz", "bad LZMA2 properties"));
                    }
                    let b = u32::from(props[0]);
                    dict = Some(if b == 40 {
                        u32::MAX
                    } else {
                        (2 | (b & 1)) << (b / 2 + 11)
                    });
                }
                (_, true) | (0x21, false) => {
                    return Err(corrupt("xz", "the last filter is not LZMA2"));
                }
                (id, false) => {
                    if pre.is_some() {
                        return Err(unsupported("more than one pre-filter"));
                    }
                    pre = Some(pre_filter(id, props)?);
                }
            }
        }
        // The rest of the header is padding: zeros.
        if p.iter().any(|&b| b != 0) {
            return Err(corrupt("xz", "non-zero block header padding"));
        }
        let mut dict = dict.ok_or_else(|| corrupt("xz", "no LZMA2 filter"))?;
        if let Some(u) = declared_uncompressed {
            dict = dict.min(u32::try_from(u.max(4096)).unwrap_or(u32::MAX));
        }
        if let Some(m) = self.max_dict {
            dict = dict.min(m);
        }
        if u64::from(dict) > u64::from(MEM_LIMIT_KB) * 1024 {
            return Err(corrupt(
                "xz",
                format!(
                    "a block needs a {} MiB dictionary, more than the {} MiB allowed",
                    dict >> 20,
                    MEM_LIMIT_KB >> 10
                ),
            ));
        }
        // The previous block's dictionary is gone (`end_block`) before this
        // one is charged: a decoder never waits while holding memory.
        let charge = match &self.budget {
            Some(b) => Some(b.charge(u64::from(dict), Some(&|| self.caller.gone()))?),
            None => None,
        };
        let mut lz = Lzma2Stream::new_mem_limit(dict, MEM_LIMIT_KB + OVERHEAD_KB);
        if let Some(f) = pre {
            lz.set_filters(&[f])
                .map_err(|e| unsupported(&e.to_string()))?;
        }
        self.block = Some(Block {
            lz,
            header_len: len as u64,
            used: 0,
            made: 0,
            declared_compressed,
            declared_uncompressed,
            check: Check::new(self.check),
            _charge: charge,
            dict: u64::from(dict),
        });
        let (out, check) = (self.out_total, self.check);
        if let Some(rec) = self.rec.as_deref_mut() {
            rec.offer(out, at, || Restart::XzBlock { check });
        }
        Ok(())
    }

    fn end_block(&mut self) -> io::Result<()> {
        let Some(b) = self.block.take() else {
            return Ok(());
        };
        if b.declared_compressed.is_some_and(|c| c != b.used)
            || b.declared_uncompressed.is_some_and(|u| u != b.made)
        {
            return Err(corrupt("xz", "a block's size differs from its header"));
        }
        let pad = (4 - (b.used % 4)) % 4;
        for _ in 0..pad {
            if self.input.byte()?.ok_or_else(truncated)? != 0 {
                return Err(corrupt("xz", "non-zero block padding"));
            }
        }
        let n = check_size(self.check);
        let mut stored = [0u8; 64];
        self.input.read_exact(&mut stored[..n])?;
        if !b.check.verify(&stored[..n]) {
            return Err(corrupt("xz", "block check mismatch (corrupt data)"));
        }
        let unpadded = b.header_len + b.used + n as u64;
        if let Some(seen) = &mut self.seen {
            seen.add(unpadded, b.made);
        }
        Ok(())
    }

    /// The index (its indicator byte already read) and the footer.
    fn index_and_footer(&mut self) -> io::Result<()> {
        let mut r = IndexReader {
            crc: Crc32::new(),
            size: 1,
        };
        r.crc.update(&[0]);
        let count = r.varint(&mut self.input)?;
        let mut records = Records::default();
        let mut i = 0u64;
        while i < count {
            let unpadded = r.varint(&mut self.input)?;
            let uncompressed = r.varint(&mut self.input)?;
            records.add(unpadded, uncompressed);
            i += 1;
        }
        while !r.size.is_multiple_of(4) {
            if r.byte(&mut self.input)? != 0 {
                return Err(corrupt("xz", "non-zero index padding"));
            }
        }
        let mut stored = [0u8; 4];
        self.input.read_exact(&mut stored)?;
        if u32::from_le_bytes(stored) != r.crc.value() {
            return Err(corrupt("xz", "index CRC mismatch"));
        }
        let size = r.size;
        let index_size = size;
        if let Some(seen) = self.seen.take()
            && !seen.same(&records)
        {
            return Err(corrupt("xz", "the index does not match the blocks"));
        }
        let mut f = [0u8; 12];
        self.input.read_exact(&mut f)?;
        if f[10..12] != *b"YZ" {
            return Err(corrupt("xz", "bad stream footer"));
        }
        if u32::from_le_bytes([f[0], f[1], f[2], f[3]]) != crc32(&f[4..10]) {
            return Err(corrupt("xz", "stream footer CRC mismatch"));
        }
        let backward = (u64::from(u32::from_le_bytes([f[4], f[5], f[6], f[7]])) + 1) * 4;
        if backward != index_size + 4 || f[8] != 0 || f[9] != self.check {
            return Err(corrupt("xz", "the stream footer does not match"));
        }
        Ok(())
    }
}

/// Reads the index byte by byte, keeping its CRC and size.
struct IndexReader {
    crc: Crc32,
    size: u64,
}

impl IndexReader {
    fn byte<R: io::Read>(&mut self, input: &mut InBuf<R>) -> io::Result<u8> {
        let b = input.byte()?.ok_or_else(truncated)?;
        self.crc.update(&[b]);
        self.size += 1;
        Ok(b)
    }

    fn varint<R: io::Read>(&mut self, input: &mut InBuf<R>) -> io::Result<u64> {
        let mut v: u64 = 0;
        for i in 0..9 {
            let b = self.byte(input)?;
            v |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                if i > 0 && b == 0 {
                    return Err(corrupt("xz", "non-minimal integer in the index"));
                }
                return Ok(v);
            }
        }
        Err(corrupt("xz", "an integer in the index is too long"))
    }
}

fn unsupported(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("unsupported xz feature: {what}"),
    )
}

/// An xz multibyte integer from the front of `p`.
fn varint(p: &mut &[u8]) -> io::Result<u64> {
    let mut v: u64 = 0;
    for i in 0..9 {
        let Some((&b, rest)) = p.split_first() else {
            return Err(corrupt("xz", "a block header integer is cut off"));
        };
        *p = rest;
        v |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Ok(v);
        }
    }
    Err(corrupt("xz", "a block header integer is too long"))
}

fn pre_filter(id: u64, props: &[u8]) -> io::Result<FilterConfig> {
    if id == 0x03 {
        if props.len() != 1 {
            return Err(corrupt("xz", "bad delta properties"));
        }
        return Ok(FilterConfig {
            filter_type: FilterType::Delta,
            property: u32::from(props[0]) + 1,
        });
    }
    let filter_type = match id {
        0x04 => FilterType::BcjX86,
        0x05 => FilterType::BcjPpc,
        0x06 => FilterType::BcjIa64,
        0x07 => FilterType::BcjArm,
        0x08 => FilterType::BcjArmThumb,
        0x09 => FilterType::BcjSparc,
        0x0a => FilterType::BcjArm64,
        0x0b => FilterType::BcjRiscv,
        _ => return Err(unsupported(&format!("filter 0x{id:x}"))),
    };
    let property = match props.len() {
        0 => 0,
        4 => u32::from_le_bytes([props[0], props[1], props[2], props[3]]),
        _ => return Err(corrupt("xz", "bad BCJ properties")),
    };
    Ok(FilterConfig {
        filter_type,
        property,
    })
}

impl<R: io::Read + Send> Decode for Xz<'_, R> {
    fn input_pos(&self) -> u64 {
        self.input.offset()
    }

    fn memory(&self) -> u64 {
        self.block.as_ref().map_or(0, |b| b.dict)
    }

    fn decode(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut stalls = 0u32;
        loop {
            match self.state {
                State::Done => return Ok(0),
                State::StreamHeader => {
                    self.state = if self.stream_header()? {
                        State::Blocks
                    } else {
                        State::Done
                    };
                    continue;
                }
                State::Blocks => {}
            }
            if self.block.is_none() {
                let at = self.input.offset();
                let b = self.input.byte()?.ok_or_else(truncated)?;
                if b == 0 {
                    self.index_and_footer()?;
                    self.state = State::StreamHeader;
                } else {
                    self.block_header(b, at)?;
                }
                continue;
            }
            let data = self.input.fill()?;
            let at_end = data.is_empty();
            let Some(b) = self.block.as_mut() else {
                continue;
            };
            let action = if at_end { Action::Finish } else { Action::Run };
            let r =
                b.lz.process(data, out, action)
                    .map_err(|e| corrupt("xz", e))?;
            let (used, made) = (r.bytes_consumed, r.bytes_produced);
            b.check.update(&out[..made]);
            b.used += used as u64;
            b.made += made as u64;
            self.input.consume(used);
            self.out_total += made as u64;
            if r.status == Status::StreamEnd {
                self.end_block()?;
            }
            if made > 0 {
                return Ok(made);
            }
            if used == 0 && self.block.is_some() {
                if at_end {
                    return Err(truncated());
                }
                stalls += 1;
                if stalls > 4 {
                    return Err(corrupt("xz", "the decoder made no progress"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crcs_match_reference_values() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        let mut c = Check::new(4);
        c.update(b"123456789");
        // CRC-64/XZ check value.
        assert!(c.verify(&0x995d_c9bb_df19_39fau64.to_le_bytes()));
    }
}
