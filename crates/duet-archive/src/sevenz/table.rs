// SPDX-License-Identifier: MIT
//! A look at a table of contents before it is parsed.
//!
//! The parser goes over all files for each of their properties, however
//! often one comes, and cannot be stopped: a table that unpacks to 200 MiB
//! of repeated properties kept it busy for 12 s. No program writes one
//! twice, so such a table is refused here. That takes walking over the
//! streams' description in front of the properties, in one pass. The sizes
//! given for the properties have to be right, since the parser does not go
//! by them. Where the two could disagree, the table is refused.
//!
//! Only large tables are looked at ([`LARGE`]): the time is in proportion.
//!
//! **This module can go once `sevenz-rust2` refuses repeated properties
//! itself.** Check that, and otherwise that the two still read tables the
//! same way, at every bump of its pinned version.

use super::parse::{FILES, HEADER, MAIN_STREAMS, PACK_INFO, SUB_STREAMS};

const END: u8 = 0;
const PROPERTIES: u8 = 0x02;
const UNPACK_INFO: u8 = 0x07;
const SIZE: u8 = 0x09;
const CRC: u8 = 0x0a;
const FOLDER: u8 = 0x0b;
const UNPACK_SIZE: u8 = 0x0c;
const NUM_STREAMS: u8 = 0x0d;
const EMPTY_STREAM: u8 = 0x0e;
const EMPTY_FILE: u8 = 0x0f;
const ANTI: u8 = 0x10;
const NAMES: u8 = 0x11;
const CREATED: u8 = 0x12;
const MODIFIED: u8 = 0x14;
const ATTRIBUTES: u8 = 0x15;

/// Bytes from which on a table is looked at.
const LARGE: usize = 1 << 20;

struct Walk<'a>(&'a [u8]);

impl<'a> Walk<'a> {
    fn take(&mut self, n: u64) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(usize::try_from(n).ok()?)?;
        self.0 = rest;
        Some(taken)
    }

    fn byte(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    /// A number: the first byte's leading ones say how many bytes follow,
    /// and its other bits are the highest of it.
    fn num(&mut self) -> Option<u64> {
        let first = self.byte()?;
        let more = first.leading_ones();
        let mut n = 0u64;
        for (i, b) in self.take(u64::from(more))?.iter().enumerate() {
            n |= u64::from(*b) << (8 * i);
        }
        if more < 7 {
            n |= u64::from(first & (0x7f >> more)) << (8 * more);
        }
        Some(n)
    }

    /// `n` numbers; their sum.
    fn nums(&mut self, n: u64) -> Option<u64> {
        // Each takes a byte, so this ends with the table.
        (0..n).try_fold(0u64, |sum, _| Some(sum.saturating_add(self.num()?)))
    }

    /// Which of `n` things have something, and how many.
    fn defined(&mut self, n: u64) -> Option<(Defined<'a>, u64)> {
        Some(if self.byte()? != 0 {
            (Defined::All, n)
        } else {
            let bits = self.take(n.div_ceil(8))?;
            (Defined::Bits(bits), count(bits, n))
        })
    }

    /// The checksums of `n` things.
    fn checksums(&mut self, n: u64) -> Option<Defined<'a>> {
        let (which, there) = self.defined(n)?;
        self.take(there.checked_mul(4)?)?;
        Some(which)
    }

    /// One block's coders; how many outputs they have.
    fn folder(&mut self) -> Option<u64> {
        let (mut inputs, mut outputs) = (0u64, 0u64);
        for _ in 0..self.num()? {
            let flags = self.byte()?;
            self.take(u64::from(flags & 0xf))?;
            let (i, o) = if flags & 0x10 != 0 {
                (self.num()?, self.num()?)
            } else {
                (1, 1)
            };
            inputs = inputs.checked_add(i)?;
            outputs = outputs.checked_add(o)?;
            if flags & 0x20 != 0 {
                let n = self.num()?;
                self.take(n)?;
            }
        }
        let pairs = outputs.checked_sub(1)?;
        self.nums(pairs.checked_mul(2)?)?;
        let packed = inputs.checked_sub(pairs)?;
        if packed > 1 {
            self.nums(packed)?;
        }
        Some(outputs)
    }

    fn streams(&mut self) -> Option<()> {
        let mut id = self.byte()?;
        if id == PACK_INFO {
            self.num()?;
            let n = self.num()?;
            id = self.byte()?;
            if id == SIZE {
                self.nums(n)?;
                id = self.byte()?;
            }
            if id == CRC {
                self.checksums(n)?;
                id = self.byte()?;
            }
            if id != END {
                return None;
            }
            id = self.byte()?;
        }
        let mut blocks = 0;
        let mut summed = Defined::Bits(&[]);
        if id == UNPACK_INFO {
            if self.byte()? != FOLDER {
                return None;
            }
            blocks = self.num()?;
            // Described in another stream: not supported by the parser.
            if self.byte()? != 0 {
                return None;
            }
            let mut outputs = 0u64;
            for _ in 0..blocks {
                outputs = outputs.checked_add(self.folder()?)?;
            }
            if self.byte()? != UNPACK_SIZE {
                return None;
            }
            self.nums(outputs)?;
            id = self.byte()?;
            if id == CRC {
                summed = self.checksums(blocks)?;
                id = self.byte()?;
            }
            if id != END {
                return None;
            }
            id = self.byte()?;
        }
        if id == SUB_STREAMS {
            id = self.byte()?;
            // Files per block; by default one.
            let mut sizes = 0u64;
            let mut unsummed = 0u64;
            let given = id == NUM_STREAMS;
            for i in 0..blocks {
                let n = if given { self.num()? } else { 1 };
                sizes = sizes.checked_add(n.saturating_sub(1))?;
                if n != 1 || !summed.has(i) {
                    unsummed = unsummed.checked_add(n)?;
                }
            }
            if given {
                id = self.byte()?;
            }
            if id == SIZE {
                self.nums(sizes)?;
                id = self.byte()?;
            }
            if id == CRC {
                self.checksums(unsummed)?;
                id = self.byte()?;
            }
            if id != END {
                return None;
            }
            id = self.byte()?;
        }
        (id == END).then_some(())
    }
}

enum Defined<'a> {
    All,
    Bits(&'a [u8]),
}

impl Defined<'_> {
    fn has(&self, i: u64) -> bool {
        match self {
            Defined::All => true,
            Defined::Bits(b) => bit(b, i),
        }
    }
}

fn bit(bits: &[u8], i: u64) -> bool {
    bits.get((i / 8) as usize)
        .is_some_and(|b| b & (0x80 >> (i % 8)) != 0)
}

/// How many of the first `n` bits are set.
fn count(bits: &[u8], n: u64) -> u64 {
    // `n` is only claimed.
    let n = n.min(bits.len() as u64 * 8);
    (0..n).filter(|&i| bit(bits, i)).count() as u64
}

/// Whether `table` has each property of its files once at most. `None`: it
/// is damaged.
fn walk(table: &[u8]) -> Option<bool> {
    let mut w = Walk(table);
    if w.byte()? != HEADER {
        return None;
    }
    let mut id = w.byte()?;
    if id == PROPERTIES {
        while w.byte()? != END {
            let n = w.num()?;
            w.take(n)?;
        }
        id = w.byte()?;
    }
    if id == MAIN_STREAMS {
        w.streams()?;
        id = w.byte()?;
    }
    if id != FILES {
        return Some(true);
    }
    let files = w.num()?;
    let mut empty = 0;
    let mut seen = 0u32;
    loop {
        let id = w.byte()?;
        if id == END {
            return Some(true);
        }
        let n = w.num()?;
        let body = w.take(n)?;
        // Others are skipped or refused by the parser.
        if !(EMPTY_STREAM..=ATTRIBUTES).contains(&id) {
            continue;
        }
        if seen & (1 << id) != 0 {
            return Some(false);
        }
        seen |= 1 << id;
        let right = match id {
            NAMES => true,
            EMPTY_STREAM => {
                empty = count(body, files);
                n == files.div_ceil(8)
            }
            EMPTY_FILE | ANTI => n == empty.div_ceil(8),
            _ => {
                let mut b = Walk(body);
                let (_, there) = b.defined(files)?;
                let each = if (CREATED..=MODIFIED).contains(&id) {
                    8
                } else {
                    4
                };
                b.byte()?;
                there.checked_mul(each)? == b.0.len() as u64
            }
        };
        if !right {
            return None;
        }
    }
}

/// Whether the parser can be given `table`.
pub(super) fn is_sound(table: &[u8]) -> bool {
    table.len() < LARGE || walk(table) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tables by 7-Zip (three blocks: BCJ2 over LZMA, LZMA2, copied; with
    /// empty files, folders and times), unpacked.
    #[test]
    fn real_tables_are_followed_to_their_end() {
        for table in [
            &include_bytes!("../../tests/fixtures/sevenz/table_mixed.bin")[..],
            &include_bytes!("../../tests/fixtures/sevenz/table_encrypted.bin")[..],
        ] {
            assert_eq!(walk(table), Some(true));
            for n in 0..table.len() - 1 {
                assert_ne!(walk(&table[..n]), Some(true), "{n}");
            }
            // Its last property once more.
            let end = table.len() - 2;
            let last = (0..end)
                .rev()
                .find(|&i| {
                    let mut w = Walk(&table[i..end]);
                    w.byte() == Some(ATTRIBUTES)
                        && w.num().is_some_and(|n| n > 0 && n == w.0.len() as u64)
                })
                .unwrap();
            let twice = [&table[..end], &table[last..]].concat();
            assert_eq!(walk(&twice), Some(false));
        }
    }

    #[test]
    fn properties_have_the_size_they_say() {
        // Two files' times: all set.
        let times = |size: u8| {
            let mut t = vec![HEADER, FILES, 2, MODIFIED, size, 1, 0];
            t.extend([7; 16]);
            t.extend([0, 0]);
            t
        };
        assert_eq!(walk(&times(18)), Some(true));
        // One that hides what follows from this walk, not from the parser.
        assert_eq!(walk(&times(19)), None);
        assert_eq!(walk(&times(17)), None);
    }

    #[test]
    fn huge_counts_end_at_once() {
        let huge = [0xff; 9];
        for head in [
            &[HEADER, MAIN_STREAMS, PACK_INFO, 0][..],
            &[HEADER, MAIN_STREAMS, UNPACK_INFO, FOLDER],
        ] {
            for tail in [&[SIZE, 1, 1][..], &[CRC, 1, 1], &[0, 1, 1]] {
                assert_eq!(walk(&[head, &huge, tail].concat()), None);
            }
        }
        for property in [EMPTY_STREAM, MODIFIED, ATTRIBUTES] {
            let t = [&[HEADER, FILES][..], &huge, &[property, 3, 1, 0, 0, 0, 0]].concat();
            assert_eq!(walk(&t), None);
        }
    }
}
