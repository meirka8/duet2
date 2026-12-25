// SPDX-License-Identifier: MIT
//! Cabinet fixtures: a writer with small compressors for MSZIP and LZX.
//! Both look for matches across block borders too, which is what the
//! decoders' history is for, and the one for LZX uses all of the format:
//! the three kinds of block, repeated offsets, long matches, translated x86
//! calls. `cabextract` and `bsdtar` read the result (`tests/cab.rs`).

#![allow(dead_code)]

use std::collections::HashMap;

pub const BLOCK: usize = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Stored,
    MsZip,
    /// With a window of two to this many bytes.
    Lzx(u16),
    Other(u16),
}

/// Bits, first to last, into bytes or words.
#[derive(Default)]
struct Bits {
    /// What went before `out`: words, and bytes between them.
    before: Vec<u8>,
    out: Vec<bool>,
}

impl Bits {
    /// The highest bit first.
    fn high(&mut self, value: u32, count: u32) {
        self.out
            .extend((0..count).rev().map(|i| value >> i & 1 == 1));
    }
    fn low(&mut self, value: u32, count: u32) {
        self.out.extend((0..count).map(|i| value >> i & 1 == 1));
    }
    /// Bytes of an uncompressed LZX block, after whole words.
    fn raw(&mut self, bytes: &[u8]) {
        assert_eq!(self.out.len() % 16, 0);
        self.before = self.words();
        self.before.extend(bytes);
    }
    /// Deflate's bytes: the first bit is the lowest.
    fn bytes(&self) -> Vec<u8> {
        let byte = |b: &[bool]| (0..b.len()).fold(0u8, |n, i| n | u8::from(b[i]) << i);
        self.out.chunks(8).map(byte).collect()
    }
    /// LZX's little-endian words, the first bit the highest, with the bytes
    /// between them; nothing is left.
    fn words(&mut self) -> Vec<u8> {
        let word = |b: &[bool]| (0..b.len()).fold(0u16, |n, i| n | u16::from(b[i]) << (15 - i));
        let bits = std::mem::take(&mut self.out);
        let words = bits.chunks(16).flat_map(|b| word(b).to_le_bytes());
        let mut all = std::mem::take(&mut self.before);
        all.extend(words);
        all
    }
}

enum Token {
    Literal(u8),
    /// Distance, length.
    Match(usize, usize),
}

/// `data` as literals and matches of up to `longest` bytes at most `far`
/// back, cut at `ends`.
fn tokens(data: &[u8], far: usize, longest: usize, ends: &[usize]) -> Vec<Vec<Token>> {
    let mut last: HashMap<[u8; 3], usize> = HashMap::new();
    let mut parts = Vec::new();
    let mut at = 0;
    for &end in ends {
        let mut part = Vec::new();
        while at < end {
            let key = |at: usize| data.get(at..at + 3).map(|k| [k[0], k[1], k[2]]);
            let from = key(at).and_then(|k| last.get(&k).copied());
            let len = from.filter(|f| at - f <= far).map_or(0, |f| {
                let same = data[f..].iter().zip(&data[at..end.min(at + longest)]);
                same.take_while(|(a, b)| a == b).count()
            });
            let step = if len >= 3 {
                part.push(Token::Match(at - from.unwrap(), len));
                len
            } else {
                part.push(Token::Literal(data[at]));
                1
            };
            for i in at..at + step {
                if let Some(k) = key(i) {
                    last.insert(k, i);
                }
            }
            at += step;
        }
        parts.push(part);
    }
    parts
}

fn ends(len: usize, step: usize) -> Vec<usize> {
    let all = (step..len).step_by(step);
    all.chain((len > 0).then_some(len)).collect()
}

/// The code and the number of extra bits for a distance-like number.
fn slot(d: u32, small: u32) -> (u32, u32) {
    if d < small {
        return (d, 0);
    }
    let top = d.ilog2();
    (2 * top + (d >> (top - 1) & 1), top - 1)
}

/// MSZIP blocks: `CK` and a deflate stream with the fixed codes.
fn mszip(data: &[u8]) -> Vec<Vec<u8>> {
    let one = |block: &Vec<Token>| {
        let mut b = Bits::default();
        b.low(1 | 1 << 1, 3);
        for t in block {
            match *t {
                Token::Literal(c) if c < 144 => b.high(0x30 + u32::from(c), 8),
                Token::Literal(c) => b.high(0x190 + u32::from(c) - 144, 9),
                Token::Match(distance, len) => {
                    // Lengths 3 to 10 are codes 257 on, without more bits.
                    b.high(len as u32 - 2, 7);
                    let d = distance as u32 - 1;
                    let (code, extra) = slot(d, 4);
                    b.high(code, 5);
                    b.low(d & ((1 << extra) - 1), extra);
                }
            }
        }
        b.high(0, 7);
        [b"CK".to_vec(), b.bytes()].concat()
    };
    let all = tokens(data, BLOCK, 8, &ends(data.len(), BLOCK));
    all.iter().map(one).collect()
}

/// How LZX data is written.
#[derive(Debug, Clone)]
pub struct Lz {
    pub window: u16,
    /// What the calls of x86 programs are translated against, if they are.
    pub calls: Option<i32>,
    /// Whether the data is to come out as given: else the calls in it are
    /// taken for translated ones, and come out as others.
    pub translate: bool,
    /// Blocks: size, kind (1 verbatim, 2 aligned, 3 uncompressed). The last
    /// ones are repeated.
    pub blocks: Vec<(usize, u32)>,
    /// The byte after an uncompressed block of odd size goes to the next
    /// chunk if the block ends with one.
    pub late_padding: bool,
}

impl Lz {
    /// The three kinds in turn, of a size that is not a chunk's, so that
    /// blocks and chunks end in different places.
    pub fn new(window: u16) -> Lz {
        Lz {
            window,
            calls: Some(12_000_000),
            translate: true,
            blocks: vec![(20_000, 1), (20_000, 2), (20_000, 3)],
            late_padding: false,
        }
    }
}

/// Relative call targets made absolute, as the decoder undoes it.
fn translate(data: &mut [u8], calls: i32) {
    for (n, chunk) in data.chunks_mut(BLOCK).enumerate() {
        let mut i = 0;
        while i + 10 < chunk.len() {
            if chunk[i] != 0xe8 {
                i += 1;
                continue;
            }
            let at = (n * BLOCK + i) as i32;
            let to = i32::from_le_bytes(chunk[i + 1..i + 5].try_into().unwrap());
            let new = match to {
                _ if (-at..calls - at).contains(&to) => to + at,
                _ if (calls - at..calls).contains(&to) => to - calls,
                _ => to,
            };
            chunk[i + 1..i + 5].copy_from_slice(&new.to_le_bytes());
            i += 5;
        }
    }
}

/// LZX chunks; literals in nine bits, matches up to 253 back in eight and
/// more.
pub fn lzx(data: &[u8], how: &Lz) -> Vec<Vec<u8>> {
    let slots = match how.window {
        20 => 42,
        21 => 50,
        n => 2 * usize::from(n),
    };
    let mut data = data.to_vec();
    if let Some(calls) = how.calls.filter(|_| how.translate) {
        translate(&mut data, calls);
    }
    // Where blocks start, their size and kind.
    let mut blocks = Vec::new();
    let mut at = 0;
    for &(size, kind) in how.blocks.iter().cycle() {
        if at >= data.len() {
            break;
        }
        blocks.push((at, size.min(data.len() - at), kind));
        at += size;
    }
    let mut cuts = ends(data.len(), BLOCK);
    cuts.extend(blocks.iter().map(|&(at, size, _)| at + size));
    cuts.sort_unstable();
    cuts.dedup();
    let mut chunks = Vec::new();
    let mut b = Bits::default();
    b.high(u32::from(how.calls.is_some()), 1);
    if let Some(calls) = how.calls {
        b.high(calls as u32, 32);
    }
    let mut compressed_before = false;
    let mut owed = false;
    let mut recent = [1u32; 3];
    let mut start = 0;
    let all = tokens(&data, 253, 257, &cuts);
    for (part, &end) in all.iter().zip(&cuts) {
        let n = blocks.partition_point(|b| b.0 <= start) - 1;
        let (block, size, kind) = blocks[n];
        if start == block {
            b.high(kind, 3);
            b.high(size as u32, 24);
            // Lengths of codes are the difference to the last block's,
            // modulo 17, each in one bit of a code for two of them.
            let first = !compressed_before;
            compressed_before |= kind != 3;
            match kind {
                3 => {
                    b.high(0, 16 - b.out.len() as u32 % 16);
                    for r in recent {
                        b.raw(&r.to_le_bytes());
                    }
                }
                _ => {
                    if kind == 2 {
                        ALIGNED.iter().for_each(|&(_, len)| b.high(len, 3));
                    }
                    let mut lengths = |zero: u32, one: u32, runs: &[(bool, usize)]| {
                        for symbol in 0..20 {
                            b.high(u32::from(symbol == zero || symbol == one), 4);
                        }
                        for &(set, count) in runs {
                            (0..count).for_each(|_| b.high(u32::from(set), 1));
                        }
                    };
                    lengths(0, 17 - 9, &[(first, 256)]);
                    lengths(0, 17 - 8, &[(first, 128), (false, 8 * slots - 128)]);
                    match first {
                        // Seven of seven bits, the others of eight.
                        true => lengths(17 - 8, 17 - 7, &[(true, 7), (false, 242)]),
                        false => lengths(0, 1, &[(false, 249)]),
                    }
                }
            }
        }
        if kind == 3 {
            b.raw(&data[start..end]);
            if end == block + size && size % 2 == 1 {
                owed = how.late_padding && end % BLOCK == 0;
                if !owed {
                    b.raw(&[0]);
                }
            }
        } else {
            for t in part {
                match *t {
                    Token::Literal(c) => b.high(256 + u32::from(c), 9),
                    Token::Match(distance, len) => {
                        let distance = distance as u32;
                        let (slot, d, extra) = match recent.iter().position(|&r| r == distance) {
                            Some(i) => {
                                recent.swap(0, i);
                                (i as u32, 0, 0)
                            }
                            None => {
                                recent = [distance, recent[0], recent[1]];
                                let (slot, extra) = slot(distance + 2, 4);
                                (slot, distance + 2, extra)
                            }
                        };
                        b.high(slot * 8 + (len as u32 - 2).min(7), 8);
                        if let Some(n) = (len as u32).checked_sub(9) {
                            match n {
                                0..7 => b.high(n, 7),
                                _ => b.high(14 + n - 7, 8),
                            }
                        }
                        if kind == 2 && extra >= 3 {
                            b.high(d >> 3 & ((1 << (extra - 3)) - 1), extra - 3);
                            let (code, len) = ALIGNED[d as usize & 7];
                            b.high(code, len);
                        } else {
                            b.high(d & ((1 << extra) - 1), extra);
                        }
                    }
                }
            }
        }
        if end % BLOCK == 0 || end == data.len() {
            chunks.push(b.words());
            if std::mem::take(&mut owed) {
                b.raw(&[0]);
            }
        }
        start = end;
    }
    chunks
}

/// Codes and their lengths of the low bits of aligned offsets.
const ALIGNED: [(u32, u32); 8] = [
    (0, 2),
    (1, 2),
    (4, 3),
    (5, 3),
    (12, 4),
    (13, 4),
    (14, 4),
    (15, 4),
];

pub fn checksum(data: &[u8], seed: u32) -> u32 {
    data.chunks(4).fold(seed, |n, w| {
        n ^ match *w {
            [a, b, c, d] => u32::from_le_bytes([a, b, c, d]),
            [a, b, c] => u32::from_be_bytes([0, a, b, c]),
            [a, b] => u32::from_be_bytes([0, 0, a, b]),
            [a] => u32::from(a),
            _ => 0,
        }
    })
}

/// A folder: its files one after the other.
#[derive(Debug, Clone)]
pub struct Fo {
    pub method: Method,
    pub files: Vec<(Vec<u8>, Vec<u8>)>,
    /// Instead of `Lz::new`.
    pub lzx: Option<Lz>,
}

impl Fo {
    pub fn new(method: Method, files: &[(&str, &[u8])]) -> Fo {
        let owned = files.iter();
        Fo {
            method,
            lzx: None,
            files: owned
                .map(|(n, d)| (n.as_bytes().to_vec(), d.to_vec()))
                .collect(),
        }
    }
}

/// A cabinet of one file `f`, of LZX data written like that.
pub fn lzx_cab(data: &[u8], how: &Lz) -> Vec<u8> {
    let folder = Fo {
        lzx: Some(how.clone()),
        ..Fo::new(Method::Lzx(how.window), &[("f", data)])
    };
    cab(&[folder], false)
}

/// Where the blocks of the first folder start, after `cab`'s tables.
pub fn data_start(cab: &[u8]) -> usize {
    let at = 36 + if cab[30] & 4 != 0 { 4 + 20 } else { 0 };
    u32::from_le_bytes(cab[at..at + 4].try_into().unwrap()) as usize
}

/// A cabinet; with `reserved`, as a signed one, with room in every header.
pub fn cab(folders: &[Fo], reserved: bool) -> Vec<u8> {
    let (in_folder, in_block) = if reserved { (6, 9) } else { (0, 0) };
    let mut blocks_of = Vec::new();
    for f in folders {
        let data: Vec<u8> = f.files.iter().flat_map(|(_, d)| d.clone()).collect();
        let packed = match f.method {
            Method::Stored | Method::Other(_) => data.chunks(BLOCK).map(<[u8]>::to_vec).collect(),
            Method::MsZip => mszip(&data),
            Method::Lzx(window) => match &f.lzx {
                Some(how) => lzx(&data, how),
                None => lzx(&data, &Lz::new(window)),
            },
        };
        let mut out = Vec::new();
        for (packed, plain) in packed.iter().zip(data.chunks(BLOCK)) {
            let mut sizes = (packed.len() as u16).to_le_bytes().to_vec();
            sizes.extend((plain.len() as u16).to_le_bytes());
            // Over the sizes, what is reserved, and the data.
            let head = [&sizes[..], &vec![0xaa; in_block]].concat();
            out.extend(checksum(&head, checksum(packed, 0)).to_le_bytes());
            out.extend(head);
            out.extend(packed);
        }
        blocks_of.push((packed.len() as u16, out));
    }
    let mut files = Vec::new();
    let mut count = 0u16;
    for (i, f) in folders.iter().enumerate() {
        let mut offset = 0u32;
        for (name, data) in &f.files {
            files.extend((data.len() as u32).to_le_bytes());
            files.extend(offset.to_le_bytes());
            files.extend((i as u16).to_le_bytes());
            // 2023-11-14 22:13:20; the name is UTF-8.
            files.extend((43u16 << 9 | 11 << 5 | 14).to_le_bytes());
            files.extend((22u16 << 11 | 13 << 5 | 10).to_le_bytes());
            files.extend(0xa0u16.to_le_bytes());
            files.extend(name);
            files.push(0);
            offset += data.len() as u32;
            count += 1;
        }
    }
    let head = 36 + if reserved { 4 + 20 } else { 0 };
    let files_at = head + folders.len() * (8 + in_folder);
    let mut data_at = files_at + files.len();
    let mut table = Vec::new();
    for (f, (blocks, data)) in folders.iter().zip(&blocks_of) {
        table.extend((data_at as u32).to_le_bytes());
        table.extend(blocks.to_le_bytes());
        let method = match f.method {
            Method::Stored => 0,
            Method::MsZip => 1,
            Method::Lzx(window) => 3 | window << 8,
            Method::Other(n) => n,
        };
        table.extend(method.to_le_bytes());
        table.extend(vec![0xbb; in_folder]);
        data_at += data.len();
    }
    let mut out = b"MSCF\0\0\0\0".to_vec();
    out.extend((data_at as u32).to_le_bytes());
    out.extend([0; 4]);
    out.extend((files_at as u32).to_le_bytes());
    out.extend([0, 0, 0, 0, 3, 1]);
    out.extend((folders.len() as u16).to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend([if reserved { 4 } else { 0 }, 0, 1, 0, 0, 0]);
    if reserved {
        out.extend([20, 0, in_folder as u8, in_block as u8]);
        out.extend([0xcc; 20]);
    }
    assert_eq!(out.len(), head);
    out.extend(table);
    out.extend(files);
    for (_, data) in blocks_of {
        out.extend(data);
    }
    out
}
