// SPDX-License-Identifier: MIT
//! Rock Ridge (IEEE P1282): what a Unix filesystem knows of a file, in the
//! system area of its directory record, and in *continuation areas*
//! elsewhere in the image when it does not fit there.
//!
//! A field that makes no sense ends the area it is in, as Linux reads it;
//! what was found before it counts.

use std::ops::ControlFlow;

use duet_types::{EntryKind, Result, Timestamp};

use super::{For, Image, SECTOR, Volume, corrupt, le32};
use crate::index::MemberMeta;

/// Continuation areas followed for one file. A name of 255 bytes and a
/// link target of 4096 fit in three.
const MAX_CONTINUATIONS: usize = 32;

/// What Rock Ridge says of one file.
#[derive(Debug, Default)]
pub(super) struct Rock {
    pub name: Option<Vec<u8>>,
    /// The last part of the name (link) says that more follows.
    name_goes_on: bool,
    link_goes_on: bool,
    pub link: Option<Vec<u8>>,
    /// FIFOs, devices, sockets.
    pub special: Option<EntryKind>,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    modified: Option<Timestamp>,
    /// The entry stands for the directory at this block (too deep for ISO
    /// 9660 where it belongs).
    pub child: Option<u32>,
    /// This directory is in a place of its own and belongs elsewhere.
    pub moved: bool,
    /// The file's real size, if it is stored compressed (zisofs).
    pub unpacked: Option<u64>,
    /// A field only Rock Ridge has was there.
    known: bool,
}

impl Rock {
    pub fn meta(&self, recorded: Option<Timestamp>) -> MemberMeta {
        MemberMeta {
            modified: self.modified.or(recorded),
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
        }
    }

    /// One field: `e` starts with its signature and is as long as it says.
    /// Breaks at one that cannot be read.
    fn field(&mut self, e: &[u8]) -> ControlFlow<()> {
        match &e[..2] {
            // The numbers are there in both byte orders, little first.
            b"PX" if e.len() >= 36 => {
                self.known = true;
                let mode = le32(e, 4);
                self.mode = Some(mode);
                self.uid = Some(le32(e, 20));
                self.gid = Some(le32(e, 28));
                self.special = match mode & 0o170_000 {
                    0o010_000 => Some(EntryKind::Fifo),
                    0o020_000 => Some(EntryKind::CharDevice),
                    0o060_000 => Some(EntryKind::BlockDevice),
                    0o140_000 => Some(EntryKind::Socket),
                    _ => None,
                };
                if mode & 0o170_000 == 0o120_000 {
                    // With no target anywhere, it is one that is refused.
                    self.link.get_or_insert_default();
                }
            }
            b"NM" if e.len() >= 5 => {
                self.known = true;
                let part = match e[4] {
                    f if f & 2 != 0 => &b"."[..],
                    f if f & 4 != 0 => b"..",
                    _ => &e[5..],
                };
                match &mut self.name {
                    Some(name) if self.name_goes_on => name.extend_from_slice(part),
                    Some(_) => {}
                    none => *none = Some(part.to_vec()),
                }
                self.name_goes_on = e[4] & 1 != 0;
            }
            b"SL" if e.len() >= 5 => return self.link_parts(&e[5..]),
            b"TF" if e.len() >= 5 => {
                self.known = true;
                let long = e[4] & 0x80 != 0;
                // Creation, if there, comes before modification.
                let at = 5 + usize::from(e[4] & 1) * if long { 17 } else { 7 };
                if e[4] & 2 != 0
                    && let Some(t) = e.get(at..)
                {
                    self.modified = if long { long_time(t) } else { short_time(t) };
                }
            }
            b"CL" if e.len() >= 12 => self.child = Some(le32(e, 4)),
            b"RE" => self.moved = true,
            b"ZF" if e.len() >= 16 && &e[4..6] == b"pz" => {
                self.unpacked = Some(u64::from(le32(e, 8)));
            }
            b"RR" => self.known = true,
            b"ER" => self.known |= e.windows(4).any(|w| w == b"RRIP" || w == b"1282"),
            b"ST" => return ControlFlow::Break(()),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    /// A link target's components, `[flags, length, bytes]` each.
    fn link_parts(&mut self, mut parts: &[u8]) -> ControlFlow<()> {
        let link = self.link.get_or_insert_default();
        while let [flags, len, rest @ ..] = parts {
            let Some(text) = rest.get(..usize::from(*len)) else {
                return ControlFlow::Break(());
            };
            if !self.link_goes_on && !link.is_empty() && !link.ends_with(b"/") {
                link.push(b'/');
            }
            match flags {
                f if f & 2 != 0 => link.push(b'.'),
                f if f & 4 != 0 => link.extend_from_slice(b".."),
                f if f & 8 != 0 => *link = b"/".to_vec(),
                _ => link.extend_from_slice(text),
            }
            self.link_goes_on = flags & 1 != 0;
            parts = &rest[usize::from(*len)..];
        }
        ControlFlow::Continue(())
    }
}

/// Reads the fields in `area` and in the continuation areas it leads to.
pub(super) fn read(image: &mut Image<'_>, block: u64, area: &[u8]) -> Result<Rock> {
    let mut rock = Rock::default();
    let mut area = area.to_vec();
    for _ in 0..=MAX_CONTINUATIONS {
        let mut next = None;
        let mut rest = &area[..];
        // Signature, length, version.
        while rest.len() >= 4 {
            let len = usize::from(rest[2]);
            if len < 4 || len > rest.len() {
                break;
            }
            let (e, after) = rest.split_at(len);
            rest = after;
            if &e[..2] == b"CE" && len >= 28 {
                next = Some((le32(e, 4), le32(e, 12), le32(e, 20)));
            } else if rock.field(e).is_break() {
                break;
            }
        }
        let Some((at_block, offset, len)) = next else {
            return Ok(rock);
        };
        let at = u64::from(at_block) * block + u64::from(offset);
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        if len > SECTOR {
            return Err(corrupt(at, "a Rock Ridge continuation area is too large"));
        }
        // Also when it is in memory: it is gone through again.
        image.count(len as u64)?;
        area = image.read(For::Continuation, at, len)?.to_vec();
    }
    Err(corrupt(0, "Rock Ridge continuation areas lead on and on"))
}

/// Whether the image has Rock Ridge, by its root directory's first record,
/// and how many bytes to skip in every other system area.
pub(super) fn skip(image: &mut Image<'_>, volume: &Volume) -> Result<Option<usize>> {
    let at = u64::from(volume.root.0) * volume.block;
    if u64::from(volume.root.1) < 34 {
        return Ok(None);
    }
    let len = usize::from(image.read(For::Directory, at, 1)?[0]);
    let record = image.read(For::Directory, at, len)?.to_vec();
    // An `SP` field where the system area starts.
    let area = record.get(34..).unwrap_or(&[]);
    let skip = match area {
        [b'S', b'P', 7, _, 0xbe, 0xef, skip, ..] => usize::from(*skip),
        _ => return Ok(None),
    };
    Ok(read(image, volume.block, area)?.known.then_some(skip))
}

/// Seconds since 1970 of a date (`[month, day, hour, minute, second]`),
/// `zone` quarter hours east of Greenwich. `None` for no real one.
pub(super) fn civil(year: i64, [month, day, h, m, s]: [i64; 5], zone: i8) -> Option<Timestamp> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || h > 23 || m > 59 || s > 60 {
        return None;
    }
    // Days before the month, in a year that starts in March.
    let (y, mp) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * mp + 2) / 5 + day - 1 - 719_468;
    let secs = days * 86_400 + h * 3600 + m * 60 + s - i64::from(zone) * 900;
    Some(Timestamp::new(secs, 0))
}

/// Seven bytes, as in a directory record.
fn short_time(t: &[u8]) -> Option<Timestamp> {
    let t: &[u8; 7] = t.get(..7)?.try_into().ok()?;
    let rest = [t[1], t[2], t[3], t[4], t[5]].map(i64::from);
    civil(1900 + i64::from(t[0]), rest, t[6] as i8)
}

/// Sixteen digits, `YYYYMMDDhhmmsscc`, and the zone.
fn long_time(t: &[u8]) -> Option<Timestamp> {
    let t = t.get(..17)?;
    let n = |from: usize, len: usize| -> Option<i64> {
        std::str::from_utf8(&t[from..from + len])
            .ok()
            .filter(|d| d.bytes().all(|b| b.is_ascii_digit()))?
            .parse()
            .ok()
    };
    let rest = [n(4, 2)?, n(6, 2)?, n(8, 2)?, n(10, 2)?, n(12, 2)?];
    civil(n(0, 4)?, rest, t[16] as i8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        let at = |y, rest, zone| civil(y, rest, zone).map(|t| t.secs);
        assert_eq!(at(1970, [1, 1, 0, 0, 0], 0), Some(0));
        assert_eq!(at(2023, [11, 14, 22, 13, 20], 0), Some(1_700_000_000));
        assert_eq!(at(2023, [11, 15, 0, 13, 20], 8), Some(1_700_000_000));
        assert_eq!(at(2000, [3, 1, 0, 0, 0], 0), Some(951_868_800));
        assert_eq!(at(2000, [2, 29, 0, 0, 0], 0), Some(951_782_400));
        assert_eq!(at(1900, [0, 0, 0, 0, 0], 0), None);
        assert_eq!(at(2023, [13, 1, 0, 0, 0], 0), None);
        let long = b"2023111422132000\0";
        assert_eq!(long_time(long).unwrap().secs, 1_700_000_000);
        assert_eq!(long_time(b"202311142213xx00\0"), None);
        assert_eq!(long_time(b"+0231114221320\0\0\0"), None);
        assert_eq!(short_time(&[123, 11, 14, 22, 13, 20]), None);
    }

    fn fields(parts: &[&[u8]]) -> Rock {
        let mut rock = Rock::default();
        for p in parts {
            let mut e = p.to_vec();
            e.splice(2..2, [p.len() as u8 + 2, 1]);
            if rock.field(&e).is_break() {
                break;
            }
        }
        rock
    }

    #[test]
    fn names_and_links_in_parts() {
        let r = fields(&[b"NM\x01long-", b"NM\x00name", b"NM\x00ignored"]);
        assert_eq!(r.name.as_deref(), Some(&b"long-name"[..]));
        let link = |parts: &[&[u8]]| fields(parts).link.unwrap();
        assert_eq!(link(&[b"SL\0\x04\0\x04\0\0\x03usr"]), b"../../usr");
        assert_eq!(link(&[b"SL\0\x08\0\0\x03usr\0\x03bin"]), b"/usr/bin");
        // A component split over two fields, and one that ends with one.
        assert_eq!(link(&[b"SL\x01\x01\x02ab", b"SL\0\0\x01c"]), b"abc");
        assert_eq!(link(&[b"SL\x01\0\x02ab", b"SL\0\0\x01c"]), b"ab/c");
        // Longer than its field.
        assert_eq!(link(&[b"SL\0\0\x01a\0\x09bc"]), b"a");
    }
}
