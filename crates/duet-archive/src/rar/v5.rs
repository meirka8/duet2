// SPDX-License-Identifier: MIT
//! Headers of RAR 5 and later, by RARLAB's "RAR 5.0 archive format".

use std::io::{Read, Seek};

use duet_types::{Result, Timestamp};

use super::{
    Chain, Encryption, Fields, Headers, Kind, Lock, MAGIC_V5, Member, Method, Packing, Version,
    cut, damaged, kind_of, refused,
};

/// The largest header the format allows (a size of three bytes).
const MAX_HEADER: u64 = (1 << 21) - 1;

/// The most key rounds, as a power of two, RAR itself accepts: some seconds
/// of work. (Unverified against RAR; the description names no limit.)
const MAX_ROUNDS: u8 = 24;

// Block types.
pub(super) const MAIN: u64 = 1;
pub(super) const FILE: u64 = 2;
const LOCK: u64 = 4;
pub(super) const END: u64 = 5;

// Flags of every block.
const HAS_EXTRA: u64 = 0x01;
pub(super) const HAS_DATA: u64 = 0x02;
const FROM_BEFORE: u64 = 0x08;
const GOES_ON: u64 = 0x10;

/// Of a file: its CRC-32 is there.
pub(super) const HAS_CRC: u64 = 0x04;
/// Of a file: it comes from a Unix system.
pub(super) const UNIX: u64 = 1;

pub(super) fn read<R: Read + Seek>(chain: &mut Chain<'_, R>) -> Result<Headers> {
    let mut headers = Headers {
        version: Version::V5,
        solid: false,
        volume: false,
        locked: None,
        members: Vec::new(),
    };
    let mut at = MAGIC_V5.len() as u64;
    let mut buf = Vec::new();
    let mut main = false;
    while at < chain.size {
        chain.count()?;
        let data_at = header(chain, at, &mut buf)?;
        let mut f = Fields { left: &buf };
        let kind = f.number()?;
        let flags = f.number()?;
        let extra = if flags & HAS_EXTRA != 0 {
            usize::try_from(f.number()?).unwrap_or(usize::MAX)
        } else {
            0
        };
        let data = if flags & HAS_DATA != 0 {
            f.number()?
        } else {
            0
        };
        // The extra area is the header's end.
        let own = f
            .left
            .len()
            .checked_sub(extra)
            .ok_or_else(|| damaged("a header is too short"))?;
        let (own, extra) = f.left.split_at(own);
        let mut own = Fields { left: own };
        at = chain.skip(data_at, data)?;
        match kind {
            MAIN if main => return Err(damaged("it begins twice")),
            MAIN => {
                let archive = own.number()?;
                headers.volume = archive & 0x01 != 0;
                headers.solid = archive & 0x04 != 0;
                main = true;
            }
            // Before anything else, or it would hide what follows from us
            // and not from others.
            LOCK if main => return Err(damaged("its encryption starts in the middle")),
            LOCK => {
                headers.locked = Some(lock(&mut own, data_at)?);
                return Ok(headers);
            }
            _ if !main => return Err(damaged("it does not begin as it should")),
            FILE => {
                let split = flags & (FROM_BEFORE | GOES_ON) != 0;
                let m = member(&mut own, extra, data_at, data, split)?;
                chain.keep(&mut headers.members, m)?;
            }
            END => return Ok(headers),
            // Service headers (comments, recovery data) and unknown ones.
            _ => {}
        }
    }
    // One written to a pipe that broke has no end block, and all the same
    // whole members.
    if main { Ok(headers) } else { Err(cut()) }
}

/// Reads the header at `at` from its type on into `buf`; returns where it
/// ends.
fn header<R: Read + Seek>(chain: &mut Chain<'_, R>, at: u64, buf: &mut Vec<u8>) -> Result<u64> {
    // The checksum, and a size of up to three bytes.
    let mut head = [0u8; 7];
    let have = (chain.size - at).min(7) as usize;
    if have < 5 {
        return Err(cut());
    }
    chain.read_at(at, &mut head[..have])?;
    let sum = u32::from_le_bytes(head[..4].try_into().expect("4 bytes"));
    let mut f = Fields {
        left: &head[4..have],
    };
    let before = f.left.len();
    let size = f.number().map_err(|_| damaged("a header is too long"))?;
    let used = before - f.left.len();
    if size == 0 || size > MAX_HEADER {
        return Err(damaged("a header has an impossible size"));
    }
    let start = at + 4 + used as u64;
    let end = chain.skip(start, size)?;
    buf.clear();
    buf.resize(size as usize, 0);
    chain.read_at(start, buf)?;
    let mut crc = crc32fast::Hasher::new();
    crc.update(&head[4..4 + used]);
    crc.update(buf);
    if crc.finalize() != sum {
        return Err(damaged("a checksum does not match"));
    }
    Ok(end)
}

/// A password check value, if its own checksum is right. A wrong one is
/// treated as absent, as the description says.
fn check(f: &mut Fields<'_>) -> Result<Option<[u8; 8]>> {
    let value = f.array::<8>()?;
    let sum = f.array::<4>()?;
    Ok((sha256(&value)[..4] == sum).then_some(value))
}

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

fn rounds(f: &mut Fields<'_>) -> Result<u8> {
    let n = f.u8()?;
    if n > MAX_ROUNDS {
        return Err(refused("its encryption asks for too much work"));
    }
    Ok(n)
}

fn lock(f: &mut Fields<'_>, at: u64) -> Result<Lock> {
    if f.number()? != 0 {
        return Err(refused(
            "it is encrypted in a way Duet doesn\u{2019}t support",
        ));
    }
    let flags = f.number()?;
    Ok(Lock::V5 {
        at,
        rounds: rounds(f)?,
        salt: f.array()?,
        check: if flags & 1 != 0 { check(f)? } else { None },
    })
}

fn member(
    f: &mut Fields<'_>,
    extra: &[u8],
    data_at: u64,
    packed: u64,
    split: bool,
) -> Result<Member> {
    let flags = f.number()?;
    let size = f.number()?;
    let attributes = f.number()?;
    let modified = if flags & 0x02 != 0 {
        Some(Timestamp::new(f.u32()?.into(), 0))
    } else {
        None
    };
    let crc = if flags & HAS_CRC != 0 {
        Some(f.u32()?)
    } else {
        None
    };
    let packing = f.number()?;
    let unix = f.number()? == UNIX;
    let n = f.length()?;
    let name = f.bytes(n)?.to_vec();

    let mode = unix.then_some(attributes as u32);
    let mut m = Member {
        name,
        kind: if flags & 0x01 != 0 {
            Kind::Dir
        } else {
            kind_of(mode)
        },
        version: None,
        data_at,
        packed,
        size: (flags & 0x08 == 0).then_some(size),
        method: method(packing),
        packing: Packing::V5(alone(packing)),
        crc,
        blake2: None,
        encryption: None,
        split,
        modified,
        mode,
    };
    let mut extra = Fields { left: extra };
    while !extra.left.is_empty() {
        let n = extra.length()?;
        let mut r = Fields {
            left: extra.bytes(n)?,
        };
        record(&mut r, &mut m)?;
    }
    // RAR 4 has it in the name already.
    if let Some(n) = m.version {
        m.name.extend(format!(";{n}").bytes());
    }
    Ok(m)
}

fn method(packing: u64) -> Method {
    if packing & 0x3f > 1 || (packing >> 7) & 7 > 5 {
        return Method::Unknown;
    }
    if (packing >> 7) & 7 == 0 {
        return Method::Stored;
    }
    // Version 0 has four bits of size, version 1 (RAR 7) five and a
    // fraction of 32nds. (Unverified for version 1.)
    let (power, parts) = if packing & 0x3f == 0 {
        ((packing >> 10) & 0x0f, 0)
    } else {
        ((packing >> 10) & 0x1f, (packing >> 15) & 0x1f)
    };
    let base = (128u64 << 10) << power;
    Method::packed(packing & 0x40 != 0, base + base / 32 * parts)
}

/// What of a packing an unpacker has to know for a member that builds on
/// nothing: the fields this reader knows, and in version 1 one more bit,
/// which is said to mark data packed the old way for a new dictionary size.
/// (Unverified.)
fn alone(packing: u64) -> u32 {
    let known = if packing & 0x3f == 0 {
        0x3fff
    } else {
        0x1f_ffff
    };
    (packing & known & !0x40) as u32
}

/// One record of a member's extra area.
fn record(r: &mut Fields<'_>, m: &mut Member) -> Result<()> {
    match r.number()? {
        // Encryption.
        1 => {
            m.encryption = Some(if r.number()? != 0 {
                Encryption::Unknown
            } else {
                let flags = r.number()?;
                Encryption::V5 {
                    rounds: rounds(r)?,
                    salt: r.array()?,
                    iv: r.array()?,
                    check: if flags & 1 != 0 { check(r)? } else { None },
                    keyed_sums: flags & 2 != 0,
                }
            });
        }
        // A checksum; type 0 is BLAKE2sp.
        2 if r.number()? == 0 => m.blake2 = Some(r.array()?),
        // Times.
        3 => {
            let flags = r.number()?;
            let (unix, nanos) = (flags & 0x01 != 0, flags & 0x10 != 0);
            if flags & 0x02 == 0 {
                return Ok(());
            }
            m.modified = if unix {
                let secs = r.u32()?;
                // The others' seconds come first, then all nanoseconds.
                for other in [0x04, 0x08] {
                    if flags & other != 0 {
                        r.u32()?;
                    }
                }
                let nanos = if nanos { r.u32()? & 0x3fff_ffff } else { 0 };
                (nanos < 1_000_000_000).then(|| Timestamp::new(secs.into(), nanos))
            } else {
                windows_time(r.u64()?)
            };
        }
        // An older version of the file; 0 would be none.
        4 => {
            let _flags = r.number()?;
            m.version = Some(r.number()?).filter(|&n| n != 0);
        }
        // Links.
        5 => {
            let kind = r.number()?;
            let _flags = r.number()?;
            let n = r.length()?;
            let target = r.bytes(n)?.to_vec();
            m.kind = match kind {
                // Of Unix, of Windows, a junction.
                1..=3 => Kind::Symlink(Some(target)),
                // A hard link, a copy.
                4 | 5 => Kind::SameAs(target),
                _ => Kind::Special,
            };
        }
        // Owners, and what is not known.
        _ => {}
    }
    Ok(())
}

/// 100 ns since 1601.
fn windows_time(t: u64) -> Option<Timestamp> {
    const PER_SEC: u64 = 10_000_000;
    if t == 0 {
        return None;
    }
    let secs = i64::try_from(t / PER_SEC).ok()? - 11_644_473_600;
    Some(Timestamp::new(secs, (t % PER_SEC) as u32 * 100))
}
