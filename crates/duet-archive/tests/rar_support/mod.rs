// SPDX-License-Identifier: MIT
//! RAR archives put together by hand, stored only: a writer for each of the
//! two layouts, that puts down whatever it is told.

#![allow(dead_code)]

/// Appends a RAR 5 number.
pub fn number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

pub fn numbers(all: &[u64]) -> Vec<u8> {
    let mut v = Vec::new();
    all.iter().for_each(|&n| number(&mut v, n));
    v
}

/// A RAR 5 block: type, flags, its own fields, extra area, data.
#[derive(Clone, Default)]
pub struct Block5 {
    pub kind: u64,
    pub flags: u64,
    pub fields: Vec<u8>,
    pub extra: Vec<u8>,
    pub data: Vec<u8>,
    /// Overrides the size of the data. `None` with no data: none is given.
    pub claims: Option<u64>,
}

impl Block5 {
    pub fn write(&self, out: &mut Vec<u8>) {
        let data = self.data.len() as u64;
        let size = self.claims.or((data > 0).then_some(data));
        let mut h = Vec::new();
        number(&mut h, self.kind);
        let flags =
            self.flags | u64::from(!self.extra.is_empty()) | (u64::from(size.is_some()) << 1);
        number(&mut h, flags);
        if !self.extra.is_empty() {
            number(&mut h, self.extra.len() as u64);
        }
        if let Some(size) = size {
            number(&mut h, size);
        }
        h.extend(&self.fields);
        h.extend(&self.extra);
        seal5(&h, out);
        out.extend(&self.data);
    }

    pub fn main(flags: u64) -> Block5 {
        Block5 {
            kind: 1,
            fields: numbers(&[flags]),
            ..Block5::default()
        }
    }

    pub fn end() -> Block5 {
        Block5 {
            kind: 5,
            fields: numbers(&[0]),
            ..Block5::default()
        }
    }

    /// Adds a record to the extra area.
    pub fn record(mut self, kind: u64, body: &[u8]) -> Block5 {
        let mut r = numbers(&[kind]);
        r.extend(body);
        number(&mut self.extra, r.len() as u64);
        self.extra.extend(r);
        self
    }

    fn entry(file_flags: u64, mode: u64, name: &str, packing: u64, size: u64, sum: u32) -> Block5 {
        let mut fields = numbers(&[file_flags | 0x02 | 0x04, size, mode]);
        fields.extend(1_700_000_000u32.to_le_bytes());
        fields.extend(sum.to_le_bytes());
        fields.extend(numbers(&[packing, 1, name.len() as u64]));
        fields.extend(name.as_bytes());
        Block5 {
            kind: 2,
            fields,
            // Also without data: libarchive insists on it.
            claims: Some(0),
            ..Block5::default()
        }
    }

    pub fn file(name: &str, data: &[u8]) -> Block5 {
        let sum = crc32fast::hash(data);
        Block5 {
            data: data.to_vec(),
            claims: Some(data.len() as u64),
            ..Block5::entry(0, 0o100_640, name, 0, data.len() as u64, sum)
        }
    }

    pub fn dir(name: &str) -> Block5 {
        Block5::entry(1, 0o040_755, name, 0, 0, 0)
    }

    pub fn link(name: &str, kind: u64, target: &str) -> Block5 {
        Block5::link_with(name, kind, target, 0, 0)
    }

    /// One that says something about the data it does not have.
    pub fn link_with(name: &str, kind: u64, target: &str, size: u64, sum: u32) -> Block5 {
        let mut body = numbers(&[kind, 0, target.len() as u64]);
        body.extend(target.as_bytes());
        Block5::entry(0, 0o120_777, name, 0, size, sum).record(5, &body)
    }

    /// One that says it is compressed.
    pub fn packed(name: &str, packing: u64, size: u64, data: &[u8]) -> Block5 {
        Block5 {
            data: data.to_vec(),
            claims: Some(data.len() as u64),
            ..Block5::entry(0, 0o100_644, name, packing, size, 0)
        }
    }
}

impl Block5 {
    /// Without the CRC-32. For [`Block5::packed`] with a size below 128.
    pub fn no_crc(mut self) -> Block5 {
        // The file's flags, its size and mode, the time.
        let at = 1 + 1 + 3 + 4;
        self.fields[0] &= !0x04;
        self.fields.drain(at..at + 4);
        self
    }

    /// With another; the same goes.
    pub fn with_crc(mut self, sum: u32) -> Block5 {
        self.fields[9..13].copy_from_slice(&sum.to_le_bytes());
        self
    }
}

/// A RAR 5 header with its size and checksum.
pub fn seal5(header: &[u8], out: &mut Vec<u8>) {
    let mut h = numbers(&[header.len() as u64]);
    h.extend(header);
    out.extend(crc32fast::hash(&h).to_le_bytes());
    out.extend(h);
}

pub fn rar5(blocks: &[Block5]) -> Vec<u8> {
    let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
    Block5::main(0).write(&mut out);
    blocks.iter().for_each(|b| b.write(&mut out));
    Block5::end().write(&mut out);
    out
}

/// A RAR 4 block: everything after the seven common bytes, then data.
#[derive(Clone)]
pub struct Block4 {
    pub kind: u8,
    pub flags: u16,
    pub fields: Vec<u8>,
    pub data: Vec<u8>,
}

/// 2023-11-14 22:13:20.
pub const DOS_TIME: u32 = (((2023 - 1980) << 9 | 11 << 5 | 14) << 16) | (22 << 11 | 13 << 5 | 10);

impl Block4 {
    pub fn write(&self, out: &mut Vec<u8>) {
        let mut h = vec![self.kind];
        h.extend(self.flags.to_le_bytes());
        h.extend((self.fields.len() as u16 + 7).to_le_bytes());
        h.extend(&self.fields);
        out.extend((crc32fast::hash(&h) as u16).to_le_bytes());
        out.extend(h);
        out.extend(&self.data);
    }

    pub fn main(flags: u16) -> Block4 {
        Block4 {
            kind: 0x73,
            flags,
            fields: vec![0; 6],
            data: Vec::new(),
        }
    }

    pub fn end() -> Block4 {
        Block4 {
            kind: 0x7b,
            flags: 0x4000,
            fields: Vec::new(),
            data: Vec::new(),
        }
    }

    /// `rest` comes after the name; sizes are `data`'s unless given.
    pub fn entry(
        flags: u16,
        mode: u32,
        name: &[u8],
        rest: &[u8],
        data: &[u8],
        sizes: Option<(u32, u32)>,
    ) -> Block4 {
        let len = data.len() as u32;
        let (packed, size) = sizes.unwrap_or((len, len));
        let mut f = Vec::new();
        f.extend(packed.to_le_bytes());
        f.extend(size.to_le_bytes());
        f.push(3);
        f.extend(crc32fast::hash(data).to_le_bytes());
        f.extend(DOS_TIME.to_le_bytes());
        f.extend([29, 0x30]);
        f.extend((name.len() as u16).to_le_bytes());
        f.extend(mode.to_le_bytes());
        f.extend(rest_before_name(flags));
        f.extend(name);
        f.extend(rest);
        Block4 {
            kind: 0x74,
            flags: flags | 0x8000,
            fields: f,
            data: data.to_vec(),
        }
    }

    pub fn file(name: &str, data: &[u8]) -> Block4 {
        Block4::entry(0, 0o100_640, name.as_bytes(), &[], data, None)
    }

    pub fn dir(name: &str) -> Block4 {
        Block4::entry(0xe0, 0o040_755, name.as_bytes(), &[], &[], None)
    }

    pub fn link(name: &str, target: &str) -> Block4 {
        let target = target.as_bytes();
        Block4::entry(0, 0o120_777, name.as_bytes(), &[], target, None)
    }
}

/// The high halves of the sizes, zero.
fn rest_before_name(flags: u16) -> Vec<u8> {
    vec![0; if flags & 0x100 != 0 { 8 } else { 0 }]
}

pub fn rar4(blocks: &[Block4]) -> Vec<u8> {
    let mut out = b"Rar!\x1a\x07\x00".to_vec();
    Block4::main(0).write(&mut out);
    blocks.iter().for_each(|b| b.write(&mut out));
    Block4::end().write(&mut out);
    out
}
