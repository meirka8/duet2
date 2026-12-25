// SPDX-License-Identifier: MIT
//! An archive of one member, for the unpacking programs: they get what
//! Duet has read and checked, not the original's headers, and no name that
//! they could take for something else.

use super::Packing;
use super::{MAGIC_V4, MAGIC_V5, v4, v5};

/// The name of every such member.
const NAME: &[u8] = b"m";
const MODE: u32 = 0o100_644;

/// A member as its new header describes it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Single {
    pub(super) packing: Packing,
    pub(super) packed: u64,
    pub(super) size: u64,
    pub(super) crc: Option<u32>,
}

impl Single {
    /// What comes before the member's data, and what after it.
    pub(super) fn around(&self) -> (Vec<u8>, Vec<u8>) {
        match self.packing {
            Packing::V4 {
                version,
                method,
                window,
            } => self.around_v4(version, method, window),
            Packing::V5(packing) => self.around_v5(packing),
        }
    }

    fn around_v5(&self, packing: u32) -> (Vec<u8>, Vec<u8>) {
        let mut head = MAGIC_V5.to_vec();
        block_v5(&mut head, &[v5::MAIN, 0, 0], &[]);
        let sum = self.crc.map(u32::to_le_bytes);
        let mut h = Vec::new();
        let has_sum = if sum.is_some() { v5::HAS_CRC } else { 0 };
        for n in [
            v5::FILE,
            v5::HAS_DATA,
            self.packed,
            has_sum,
            self.size,
            MODE.into(),
        ] {
            number(&mut h, n);
        }
        h.extend(sum.iter().flatten());
        for n in [u64::from(packing), v5::UNIX, NAME.len() as u64] {
            number(&mut h, n);
        }
        block_v5(&mut head, &[], &[&h, NAME].concat());
        let mut tail = Vec::new();
        block_v5(&mut tail, &[v5::END, 0, 0], &[]);
        (head, tail)
    }

    fn around_v4(&self, version: u8, method: u8, window: u8) -> (Vec<u8>, Vec<u8>) {
        /// 1980-01-01, where the count of days begins.
        const DAY_ONE: u32 = (1 << 5 | 1) << 16;
        let mut head = MAGIC_V4.to_vec();
        block_v4(&mut head, v4::MAIN, 0, &[0; 6]);
        let (packed, size) = (self.packed.to_le_bytes(), self.size.to_le_bytes());
        let mut flags = v4::HAS_DATA | u16::from(window) << 5;
        let mut high = Vec::new();
        if packed[4..] != [0; 4] || size[4..] != [0; 4] {
            flags |= v4::LARGE;
            high = [&packed[4..], &size[4..]].concat();
        }
        let fields = [
            &packed[..4],
            &size[..4],
            &[v4::UNIX],
            &self.crc.unwrap_or(0).to_le_bytes(),
            &DAY_ONE.to_le_bytes(),
            &[version, method],
            &(NAME.len() as u16).to_le_bytes(),
            &MODE.to_le_bytes(),
            &high,
            NAME,
        ]
        .concat();
        block_v4(&mut head, v4::FILE, flags, &fields);
        let mut tail = Vec::new();
        block_v4(&mut tail, v4::END, 0x4000, &[]);
        (head, tail)
    }
}

fn number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn block_v5(out: &mut Vec<u8>, numbers: &[u64], rest: &[u8]) {
    let mut h = Vec::new();
    numbers.iter().for_each(|&n| number(&mut h, n));
    h.extend(rest);
    let mut sized = Vec::new();
    number(&mut sized, h.len() as u64);
    sized.extend(h);
    out.extend(crc32fast::hash(&sized).to_le_bytes());
    out.extend(sized);
}

fn block_v4(out: &mut Vec<u8>, kind: u8, flags: u16, fields: &[u8]) {
    let mut h = vec![kind];
    h.extend(flags.to_le_bytes());
    h.extend((fields.len() as u16 + 7).to_le_bytes());
    h.extend(fields);
    out.extend((crc32fast::hash(&h) as u16).to_le_bytes());
    out.extend(h);
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::super::{Kind, Method, Version, read};
    use super::*;
    use crate::limits::ArchiveLimits;

    /// Our own reader finds what was put in.
    #[test]
    fn one_member_with_a_name_of_ours() {
        let v4 = |window, method| Packing::V4 {
            version: 29,
            method,
            window,
        };
        for (packing, method) in [
            (Packing::V5(0), Method::Stored),
            (
                Packing::V5(5 << 7 | 7 << 10),
                Method::Packed {
                    solid: false,
                    dictionary: 16 << 20,
                },
            ),
            (v4(0, 0x30), Method::Stored),
            (
                v4(6, 0x35),
                Method::Packed {
                    solid: false,
                    dictionary: 4 << 20,
                },
            ),
        ] {
            let data = [7u8; 1000];
            let size = if method == Method::Stored { 1000 } else { 5000 };
            let one = Single {
                packing,
                packed: 1000,
                size,
                crc: Some(77),
            };
            let (head, tail) = one.around();
            let all = [&head[..], &data, &tail].concat();
            let h = read(
                &mut Cursor::new(&all),
                all.len() as u64,
                &ArchiveLimits::DEFAULT,
                &|| Ok(()),
                &mut |_| Ok(()),
            )
            .unwrap();
            let five = matches!(packing, Packing::V5(_));
            assert_eq!(h.version == Version::V5, five);
            assert!(!h.solid && !h.volume && h.locked.is_none());
            let [m] = &h.members[..] else {
                panic!("{:?}", h.members)
            };
            assert_eq!((&m.name[..], &m.kind), (&b"m"[..], &Kind::File));
            assert_eq!((m.size, m.packed), (Some(size), 1000));
            assert_eq!(m.data_at, head.len() as u64);
            assert_eq!((m.method, m.packing, m.crc), (method, packing, Some(77)));
        }
    }

    #[test]
    fn sizes_beyond_4_gib_in_rar_4() {
        let one = Single {
            packing: Packing::V4 {
                version: 29,
                method: 0x33,
                window: 0,
            },
            packed: (3 << 32) + 5,
            size: (9 << 32) + 6,
            crc: Some(0),
        };
        let (head, _) = one.around();
        // With a hole for the data.
        let mut file = tempfile::tempfile().unwrap();
        let size = head.len() as u64 + one.packed;
        std::io::Write::write_all(&mut file, &head).unwrap();
        file.set_len(size).unwrap();
        let e = read(
            &mut file,
            size,
            &ArchiveLimits::DEFAULT,
            &|| Ok(()),
            &mut |_| Ok(()),
        )
        .unwrap();
        let m = &e.members[0];
        assert_eq!((m.packed, m.size), (one.packed, Some(one.size)));
    }
}
