// SPDX-License-Identifier: MIT
//! Headers of RAR 1.5 to 4, by the "RAR version 4.x technical information"
//! that came with RAR.

use std::io::{Read, Seek};

use duet_types::{Result, Timestamp};

use super::{
    Chain, Encryption, Fields, Headers, Kind, Lock, MAGIC_V4, Member, Method, Packing, Version,
    cut, damaged, kind_of,
};
use crate::zip::cd::dos_time;

// Block types.
pub(super) const MAIN: u8 = 0x73;
pub(super) const FILE: u8 = 0x74;
pub(super) const END: u8 = 0x7b;

/// Every block: a data size follows the seven bytes all headers have.
pub(super) const HAS_DATA: u16 = 0x8000;

/// A file: the high halves of its sizes are there.
pub(super) const LARGE: u16 = 0x100;

pub(super) const UNIX: u8 = 3;

pub(super) fn read<R: Read + Seek>(chain: &mut Chain<'_, R>) -> Result<Headers> {
    let mut headers = Headers {
        version: Version::V4,
        solid: false,
        volume: false,
        locked: None,
        members: Vec::new(),
    };
    let mut at = MAGIC_V4.len() as u64;
    let mut buf = Vec::new();
    let mut main = false;
    while at < chain.size {
        chain.count()?;
        let mut head = [0u8; 7];
        chain.read_at(at, &mut head)?;
        let mut f = Fields { left: &head };
        let (sum, kind, flags, size) = (f.u16()?, f.u8()?, f.u16()?, f.u16()?);
        if size < 7 {
            return Err(damaged("a header has an impossible size"));
        }
        buf.clear();
        buf.resize(size.into(), 0);
        chain.read_at(at, &mut buf)?;
        let data_at = at + u64::from(size);
        // An old comment inside a header is not part of its checksum.
        // (Unverified: only RAR 2 and older wrote them. So did they blocks
        // of authenticity data, whose checksums are said to be often wrong:
        // such an archive is refused as damaged.)
        let commented = match kind {
            MAIN => flags & 0x02 != 0,
            FILE => flags & 0x08 != 0,
            _ => false,
        };
        let mut f = Fields { left: &buf[7..] };
        let mut data = 0;
        let mut found = None;
        match kind {
            MAIN if main => return Err(damaged("it begins twice")),
            MAIN => {
                // Of no use, but part of what the checksum covers.
                f.bytes(6)?;
                headers.volume = flags & 0x01 != 0;
                headers.solid = flags & 0x08 != 0;
            }
            FILE => {
                let m = member(&mut f, flags, data_at)?;
                data = m.packed;
                found = Some(m);
            }
            // The data size is 32 bits, but a service block (0x7a) is laid
            // out like a file, with the high bits further on.
            0x7a => data = member(&mut f, flags, data_at)?.packed,
            _ if flags & HAS_DATA != 0 => data = f.u32()?.into(),
            _ => {}
        }
        let covered = if commented {
            buf.len() - f.left.len()
        } else {
            buf.len()
        };
        if crc32fast::hash(&buf[2..covered]) as u16 != sum {
            return Err(damaged("a checksum does not match"));
        }
        at = chain.skip(data_at, data)?;
        match kind {
            MAIN => {
                main = true;
                if flags & 0x80 != 0 {
                    headers.locked = Some(Lock::V4 { at });
                    return Ok(headers);
                }
            }
            _ if !main => return Err(damaged("it does not begin as it should")),
            END => return Ok(headers),
            _ => {}
        }
        if let Some(m) = found {
            chain.keep(&mut headers.members, m)?;
        }
    }
    // Before RAR 3 there was no end block.
    if main { Ok(headers) } else { Err(cut()) }
}

fn member(f: &mut Fields<'_>, flags: u16, data_at: u64) -> Result<Member> {
    let mut packed = u64::from(f.u32()?);
    let mut size = u64::from(f.u32()?);
    let system = f.u8()?;
    let crc = f.u32()?;
    let time = f.u32()?;
    let version = f.u8()?;
    let method = f.u8()?;
    let name_len = f.u16()?;
    let attributes = f.u32()?;
    let unknown = if flags & LARGE != 0 {
        packed |= u64::from(f.u32()?) << 32;
        size |= u64::from(f.u32()?) << 32;
        size == u64::MAX
    } else {
        size == u64::from(u32::MAX)
    };
    let name = f.bytes(name_len.into())?;
    let name = if flags & 0x200 != 0 {
        unicode_name(name)?
    } else {
        name.to_vec()
    };
    // `name;3`. (Unverified on an archive RAR made.)
    let old = (flags & 0x800 != 0).then(|| {
        let number = name.rsplit(|&b| b == b';').next().unwrap_or_default();
        std::str::from_utf8(number)
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    });
    let salt = if flags & 0x400 != 0 {
        Some(f.array()?)
    } else {
        None
    };
    let mut modified = dos_time((time >> 16) as u16, time as u16);
    if flags & 0x1000 != 0 {
        // Finer times. Nothing depends on them, so damage is not checked.
        modified = finer(modified, f.left).or(modified);
        f.left = &[];
    }
    let mode = (system == UNIX).then_some(attributes);
    // The dictionary's three bits are all set for a directory. Before RAR 2
    // the DOS attribute said so.
    let window = (flags >> 5) & 7;
    let dir = window == 7 || (version < 20 && system != UNIX && attributes & 0x10 != 0);
    Ok(Member {
        // RAR 4 writes `\` between components on every system, readers
        // take `/` too; neither can be part of a name.
        name: name
            .into_iter()
            .map(|b| if b == b'\\' { b'/' } else { b })
            .collect(),
        kind: if dir { Kind::Dir } else { kind_of(mode) },
        version: old,
        data_at,
        packed,
        size: (!unknown).then_some(size),
        method: match method {
            0x30 => Method::Stored,
            0x31..=0x35 if (13..=36).contains(&version) => {
                Method::packed(flags & 0x10 != 0, (64 << 10) << window.min(6))
            }
            _ => Method::Unknown,
        },
        packing: Packing::V4 {
            version,
            method,
            window: window as u8,
        },
        crc: Some(crc),
        blake2: None,
        encryption: (flags & 0x04 != 0).then_some(Encryption::V4 { version, salt }),
        split: flags & 0x03 != 0,
        modified,
        mode,
    })
}

/// The modification time's odd second and 100 ns units: three bytes, of
/// which as many are there as are needed, the lowest left out first.
fn finer(time: Option<Timestamp>, bytes: &[u8]) -> Option<Timestamp> {
    let mut f = Fields { left: bytes };
    // Four bits each, the modification time's highest: present, one second
    // more, how many bytes.
    let flags = f.u16().ok()? >> 12;
    if flags & 8 == 0 {
        return None;
    }
    let mut ticks = 0u32;
    for _ in 0..flags & 3 {
        ticks = (u32::from(f.u8().ok()?) << 16) | (ticks >> 8);
    }
    let time = time?;
    let odd = i64::from(flags & 4 != 0);
    (ticks < 10_000_000).then(|| Timestamp::new(time.secs + odd, ticks * 100))
}

/// A name with its Unicode form: the plain name, a zero byte, and what
/// turns that into UTF-16, two bits per character. Without a zero byte it
/// is UTF-8. As UTF-8.
fn unicode_name(bytes: &[u8]) -> Result<Vec<u8>> {
    let Some(zero) = bytes.iter().position(|&b| b == 0) else {
        return Ok(bytes.to_vec());
    };
    let plain = &bytes[..zero];
    let mut f = Fields {
        left: &bytes[zero + 1..],
    };
    let mut units: Vec<u16> = Vec::new();
    if f.left.is_empty() {
        return Ok(plain.to_vec());
    }
    let high = u16::from(f.u8()?) << 8;
    'all: while !f.left.is_empty() {
        let kinds = f.u8()?;
        for shift in [6, 4, 2, 0] {
            if f.left.is_empty() {
                break 'all;
            }
            match (kinds >> shift) & 3 {
                0 => units.push(f.u8()?.into()),
                1 => units.push(u16::from(f.u8()?) | high),
                2 => units.push(f.u16()?),
                _ => {
                    // A run taken from the plain name, as it is or with
                    // something added to each byte.
                    let n = f.u8()?;
                    let (add, high) = if n & 0x80 != 0 {
                        (f.u8()?, high)
                    } else {
                        (0, 0)
                    };
                    for _ in 0..(n & 0x7f) + 2 {
                        let Some(&b) = plain.get(units.len()) else {
                            break;
                        };
                        units.push(u16::from(b.wrapping_add(add)) | high);
                    }
                }
            }
        }
    }
    Ok(String::from_utf16_lossy(&units).into_bytes())
}
