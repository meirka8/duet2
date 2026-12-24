// SPDX-License-Identifier: MIT
//! The zip structures read from untrusted bytes, as pure functions over
//! byte slices (no I/O), so every one of them can be fuzzed directly:
//! the end-of-central-directory records (classic and zip64), a central
//! directory header with its extra fields, a local header, the name
//! decode order and DOS time.
//!
//! Every length and offset read here is bounds-checked against the slice
//! it came from; nothing allocates what a header asks for.

use duet_types::Timestamp;

use crate::member::{NameEncoding, decode_name};

pub(crate) const EOCD_SIG: u32 = 0x0605_4b50;
pub(crate) const EOCD_LEN: usize = 22;
pub(crate) const Z64_LOCATOR_SIG: u32 = 0x0706_4b50;
pub(crate) const Z64_LOCATOR_LEN: usize = 20;
pub(crate) const Z64_EOCD_SIG: u32 = 0x0606_4b50;
pub(crate) const Z64_EOCD_LEN: usize = 56;
pub(crate) const CDH_SIG: u32 = 0x0201_4b50;
pub(crate) const CDH_LEN: usize = 46;
pub(crate) const LFH_SIG: u32 = 0x0403_4b50;
pub(crate) const LFH_LEN: usize = 30;
/// The PKWARE digital signature record that may close a central
/// directory.
pub(crate) const DIGITAL_SIG: u32 = 0x0505_4b50;

/// The most bytes the end record (and the zip64 locator before it) can be
/// from the end: the record, a 65 535-byte comment, the locator.
pub(crate) const TAIL_MAX: u64 = (EOCD_LEN + u16::MAX as usize + Z64_LOCATOR_LEN) as u64;

/// General-purpose flag bits.
pub(crate) const FLAG_ENCRYPTED: u16 = 1 << 0;
pub(crate) const FLAG_DESCRIPTOR: u16 = 1 << 3;
pub(crate) const FLAG_STRONG: u16 = 1 << 6;
pub(crate) const FLAG_UTF8: u16 = 1 << 11;
/// The central directory itself is encrypted / masked (PKWARE SES).
pub(crate) const FLAG_CD_MASKED: u16 = 1 << 13;

pub(crate) const METHOD_STORED: u16 = 0;
pub(crate) const METHOD_DEFLATE: u16 = 8;
pub(crate) const METHOD_DEFLATE64: u16 = 9;
pub(crate) const METHOD_AES: u16 = 99;

/// How a member is encrypted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encryption {
    /// The original PKWARE stream cipher ("ZipCrypto").
    Traditional,
    /// WinZip AES (method 99, extra field 0x9901); `strength` 1, 2, 3 for
    /// 128, 192, 256-bit keys, `None` when the field is missing.
    Aes { strength: Option<u8> },
    /// PKWARE "strong encryption" (flag bit 6).
    Strong,
}

impl Encryption {
    pub fn describe(self) -> &'static str {
        match self {
            Encryption::Traditional => "traditional PKWARE (ZipCrypto) encryption",
            Encryption::Aes { strength: Some(1) } => "AES-128 encryption",
            Encryption::Aes { strength: Some(2) } => "AES-192 encryption",
            Encryption::Aes { strength: Some(3) } => "AES-256 encryption",
            Encryption::Aes { .. } => "AES encryption",
            Encryption::Strong => "PKWARE strong encryption",
        }
    }
}

/// A human name for a compression method.
pub(crate) fn method_name(method: u16) -> String {
    let n = match method {
        0 => "stored",
        1 => "shrunk",
        2..=5 => "reduced",
        6 => "imploded",
        8 => "deflate",
        9 => "deflate64",
        10 => "PKWARE DCL implode",
        12 => "bzip2",
        14 => "LZMA",
        18 => "IBM TERSE",
        19 => "IBM LZ77",
        93 => "zstd",
        94 => "MP3",
        95 => "xz",
        96 => "JPEG",
        97 => "WavPack",
        98 => "PPMd",
        99 => "AES",
        _ => return format!("method {method}"),
    };
    n.to_string()
}

/// A little-endian cursor that never reads past its slice.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Le<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Le<'a> {
    pub(crate) fn new(b: &'a [u8]) -> Self {
        Le { b, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.b.len() - self.pos
    }

    pub(crate) fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.b.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }

    pub(crate) fn u16(&mut self) -> Option<u16> {
        self.bytes(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        self.bytes(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn u64(&mut self) -> Option<u64> {
        self.bytes(8).map(|b| {
            let mut a = [0u8; 8];
            a.copy_from_slice(b);
            u64::from_le_bytes(a)
        })
    }

    /// An unsigned little-endian integer of `n` bytes (`n` ≤ 8).
    fn uint(&mut self, n: usize) -> Option<u64> {
        if n > 8 {
            return None;
        }
        let b = self.bytes(n)?;
        Some(
            b.iter()
                .rev()
                .fold(0u64, |acc, &x| (acc << 8) | u64::from(x)),
        )
    }
}

pub(crate) fn le32(b: &[u8]) -> Option<u32> {
    Le::new(b).u32()
}

/// The classic end-of-central-directory record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Eocd {
    /// Offset of the record in the container.
    pub pos: u64,
    pub disk: u16,
    pub cd_disk: u16,
    pub entries_on_disk: u16,
    pub entries: u16,
    pub cd_size: u32,
    pub cd_offset: u32,
    /// The zip64 locator just before the record: the offset of the zip64
    /// end record it names, and the disk counts.
    pub locator: Option<Z64Locator>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Z64Locator {
    pub pos: u64,
    pub disk: u32,
    pub offset: u64,
    pub disks: u32,
}

/// Finds the end record in `tail`, the container's last bytes starting at
/// container offset `tail_offset`. Prefers, from the end, a record whose
/// comment ends exactly at the end of the container; else the last record
/// whose comment fits (trailing data after the comment is tolerated).
pub(crate) fn find_eocd(tail: &[u8], tail_offset: u64) -> Option<Eocd> {
    if tail.len() < EOCD_LEN {
        return None;
    }
    let mut fallback = None;
    for i in (0..=tail.len() - EOCD_LEN).rev() {
        if le32(&tail[i..]) != Some(EOCD_SIG) {
            continue;
        }
        let comment = usize::from(u16::from_le_bytes([tail[i + 20], tail[i + 21]]));
        let end = i + EOCD_LEN + comment;
        if end == tail.len() {
            return Some(parse_eocd(tail, i, tail_offset));
        }
        if end < tail.len() && fallback.is_none() {
            fallback = Some(i);
        }
    }
    fallback.map(|i| parse_eocd(tail, i, tail_offset))
}

fn parse_eocd(tail: &[u8], i: usize, tail_offset: u64) -> Eocd {
    let mut r = Le::new(&tail[i + 4..i + EOCD_LEN]);
    // `find_eocd` checked the record fits: these cannot fail.
    let disk = r.u16().unwrap_or(0);
    let cd_disk = r.u16().unwrap_or(0);
    let entries_on_disk = r.u16().unwrap_or(0);
    let entries = r.u16().unwrap_or(0);
    let cd_size = r.u32().unwrap_or(0);
    let cd_offset = r.u32().unwrap_or(0);
    let pos = tail_offset + i as u64;
    let locator = i
        .checked_sub(Z64_LOCATOR_LEN)
        .and_then(|l| parse_locator(&tail[l..i], pos - Z64_LOCATOR_LEN as u64));
    Eocd {
        pos,
        disk,
        cd_disk,
        entries_on_disk,
        entries,
        cd_size,
        cd_offset,
        locator,
    }
}

fn parse_locator(b: &[u8], pos: u64) -> Option<Z64Locator> {
    let mut r = Le::new(b);
    if r.u32()? != Z64_LOCATOR_SIG {
        return None;
    }
    Some(Z64Locator {
        pos,
        disk: r.u32()?,
        offset: r.u64()?,
        disks: r.u32()?,
    })
}

/// The zip64 end-of-central-directory record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Z64Eocd {
    pub disk: u32,
    pub cd_disk: u32,
    pub entries_on_disk: u64,
    pub entries: u64,
    pub cd_size: u64,
    pub cd_offset: u64,
}

pub(crate) fn parse_z64_eocd(b: &[u8]) -> Option<Z64Eocd> {
    let mut r = Le::new(b);
    if r.u32()? != Z64_EOCD_SIG {
        return None;
    }
    let _record_size = r.u64()?;
    let _made_by = r.u16()?;
    let _needed = r.u16()?;
    Some(Z64Eocd {
        disk: r.u32()?,
        cd_disk: r.u32()?,
        entries_on_disk: r.u64()?,
        entries: r.u64()?,
        cd_size: r.u64()?,
        cd_offset: r.u64()?,
    })
}

/// The fixed part of a central directory header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CdFixed {
    pub made_by: u16,
    pub flags: u16,
    pub method: u16,
    pub dos_time: u16,
    pub dos_date: u16,
    pub crc32: u32,
    pub csize: u32,
    pub usize: u32,
    pub name_len: u16,
    pub extra_len: u16,
    pub comment_len: u16,
    pub disk: u16,
    pub external_attr: u32,
    pub header_offset: u32,
}

pub(crate) fn parse_cd_fixed(b: &[u8; CDH_LEN]) -> Option<CdFixed> {
    let mut r = Le::new(b);
    if r.u32()? != CDH_SIG {
        return None;
    }
    let made_by = r.u16()?;
    let _needed = r.u16()?;
    let flags = r.u16()?;
    let method = r.u16()?;
    let dos_time = r.u16()?;
    let dos_date = r.u16()?;
    let crc32 = r.u32()?;
    let csize = r.u32()?;
    let usize = r.u32()?;
    let name_len = r.u16()?;
    let extra_len = r.u16()?;
    let comment_len = r.u16()?;
    let disk = r.u16()?;
    let _internal = r.u16()?;
    let external_attr = r.u32()?;
    let header_offset = r.u32()?;
    Some(CdFixed {
        made_by,
        flags,
        method,
        dos_time,
        dos_date,
        crc32,
        csize,
        usize,
        name_len,
        extra_len,
        comment_len,
        disk,
        external_attr,
        header_offset,
    })
}

/// What the extra fields of one header say (the ones Duet reads).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Extras<'a> {
    /// The zip64 extended information field's payload (0x0001).
    pub zip64: Option<&'a [u8]>,
    /// The Info-ZIP Unicode Path field (0x7075), when its CRC matches the
    /// header's name and it is valid UTF-8.
    pub unicode_path: Option<&'a str>,
    /// Extended timestamp (0x5455) modification time, Unix seconds.
    pub ext_mtime: Option<i64>,
    /// NTFS (0x000A) modification time.
    pub ntfs_mtime: Option<Timestamp>,
    /// Info-ZIP Unix UID/GID (0x7875).
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    /// WinZip AES (0x9901).
    pub aes: Option<AesExtra>,
}

/// The WinZip AES extra field (0x9901).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AesExtra {
    /// 1 (AE-1: the header's CRC-32 is real) or 2 (AE-2: it is not used).
    pub version: u16,
    /// 1, 2, 3 for 128, 192, 256-bit keys.
    pub strength: u8,
    /// The compression method inside the encryption.
    pub method: u16,
}

/// Why a header was refused.
pub(crate) type Bad = &'static str;

/// Parses an extra-field block. `raw_name` is the header's name (the
/// Unicode Path field carries its CRC). A field whose length runs past the
/// block, or a second zip64 field, is corrupt; 1--3 trailing bytes (seen as
/// alignment padding) are ignored.
pub(crate) fn parse_extras<'a>(extra: &'a [u8], raw_name: &[u8]) -> Result<Extras<'a>, Bad> {
    let mut out = Extras::default();
    let mut r = Le::new(extra);
    while r.remaining() >= 4 {
        let id = r.u16().ok_or("short extra field")?;
        let len = usize::from(r.u16().ok_or("short extra field")?);
        let data = r
            .bytes(len)
            .ok_or("an extra field's length runs past the end of the header")?;
        match id {
            0x0001 => {
                if out.zip64.is_some() {
                    return Err("two zip64 extra fields in one header");
                }
                out.zip64 = Some(data);
            }
            0x7075 => {
                if out.unicode_path.is_none() {
                    out.unicode_path = unicode_path(data, raw_name);
                }
            }
            0x5455 => {
                let mut f = Le::new(data);
                if let Some(flags) = f.u8()
                    && flags & 1 != 0
                    && let Some(t) = f.u32()
                {
                    // A signed 32-bit Unix time.
                    out.ext_mtime = Some(i64::from(t as i32));
                }
            }
            0x000a => out.ntfs_mtime = out.ntfs_mtime.or_else(|| ntfs_mtime(data)),
            0x7875 => {
                let mut f = Le::new(data);
                if f.u8() == Some(1) {
                    let uid = f.u8().and_then(|n| f.uint(usize::from(n)));
                    let gid = f.u8().and_then(|n| f.uint(usize::from(n)));
                    out.uid = uid.and_then(|v| u32::try_from(v).ok());
                    out.gid = gid.and_then(|v| u32::try_from(v).ok());
                }
            }
            0x9901 => {
                let mut f = Le::new(data);
                let version = f.u16();
                let vendor = f.bytes(2);
                if vendor == Some(b"AE")
                    && let (Some(version), Some(strength), Some(method)) =
                        (version, f.u8(), f.u16())
                {
                    out.aes = Some(AesExtra {
                        version,
                        strength,
                        method,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn unicode_path<'a>(data: &'a [u8], raw_name: &[u8]) -> Option<&'a str> {
    let mut f = Le::new(data);
    if f.u8()? != 1 {
        return None;
    }
    let crc = f.u32()?;
    if crc != crc32fast::hash(raw_name) {
        // The name was changed by a tool that did not update this field:
        // the header's name is the current one.
        return None;
    }
    let rest = f.bytes(f.remaining())?;
    std::str::from_utf8(rest).ok().filter(|s| !s.is_empty())
}

/// 100-ns intervals between 1601-01-01 and 1970-01-01.
const NTFS_EPOCH_DELTA: u64 = 116_444_736_000_000_000;

fn ntfs_mtime(data: &[u8]) -> Option<Timestamp> {
    let mut f = Le::new(data);
    f.u32()?;
    while f.remaining() >= 4 {
        let tag = f.u16()?;
        let size = usize::from(f.u16()?);
        let attr = f.bytes(size)?;
        if tag == 1 && size >= 24 {
            let ft = Le::new(attr).u64()?;
            let since = ft.checked_sub(NTFS_EPOCH_DELTA)?;
            let secs = i64::try_from(since / 10_000_000).ok()?;
            let nanos = u32::try_from((since % 10_000_000) * 100).ok()?;
            return Some(Timestamp::new(secs, nanos));
        }
    }
    None
}

/// The 64-bit sizes and offset of a header, from the zip64 field where the
/// 32-bit ones are at their maximum (in the spec's order: uncompressed,
/// compressed, header offset, disk).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sizes {
    pub usize: u64,
    pub csize: u64,
    pub header_offset: u64,
    pub disk: u32,
}

pub(crate) fn resolve_zip64(f: &CdFixed, zip64: Option<&[u8]>) -> Result<Sizes, Bad> {
    let needs = f.usize == u32::MAX
        || f.csize == u32::MAX
        || f.header_offset == u32::MAX
        || f.disk == u16::MAX;
    let mut out = Sizes {
        usize: u64::from(f.usize),
        csize: u64::from(f.csize),
        header_offset: u64::from(f.header_offset),
        disk: u32::from(f.disk),
    };
    if !needs {
        return Ok(out);
    }
    let data = zip64.ok_or("a size or offset needs a zip64 extra field and there is none")?;
    let short = "the zip64 extra field is too short for the values it must hold";
    let mut r = Le::new(data);
    if f.usize == u32::MAX {
        out.usize = r.u64().ok_or(short)?;
    }
    if f.csize == u32::MAX {
        out.csize = r.u64().ok_or(short)?;
    }
    if f.header_offset == u32::MAX {
        out.header_offset = r.u64().ok_or(short)?;
    }
    if f.disk == u16::MAX {
        out.disk = r.u32().ok_or(short)?;
    }
    Ok(out)
}

/// The fixed part of a local file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalFixed {
    pub flags: u16,
    pub method: u16,
    pub dos_time: u16,
    pub crc32: u32,
    pub csize: u32,
    pub usize: u32,
    pub name_len: u16,
    pub extra_len: u16,
}

pub(crate) fn parse_local(b: &[u8; LFH_LEN]) -> Option<LocalFixed> {
    let mut r = Le::new(b);
    if r.u32()? != LFH_SIG {
        return None;
    }
    let _needed = r.u16()?;
    let flags = r.u16()?;
    let method = r.u16()?;
    let dos_time = r.u16()?;
    let _date = r.u16()?;
    Some(LocalFixed {
        flags,
        method,
        dos_time,
        crc32: r.u32()?,
        csize: r.u32()?,
        usize: r.u32()?,
        name_len: r.u16()?,
        extra_len: r.u16()?,
    })
}

/// A member name in the plan's decode order (Phase 6 plan, "Formats"):
/// the UTF-8 flag (bit 11); else a valid Info-ZIP Unicode Path field
/// (0x7075); else the bytes themselves if they are valid UTF-8 (tools that
/// write UTF-8 without setting the flag: macOS Archive Utility, many Unix
/// zips); else CP437, the format's original code page.
///
/// A name with a NUL byte is returned as raw bytes for the index to refuse
/// (`RejectReason::Nul`).
pub(crate) fn decode_member_name<'a>(
    raw: &'a [u8],
    utf8_flag: bool,
    unicode_path: Option<&'a str>,
) -> std::borrow::Cow<'a, [u8]> {
    use std::borrow::Cow;
    if utf8_flag && std::str::from_utf8(raw).is_ok() {
        return Cow::Borrowed(raw);
    }
    if let Some(u) = unicode_path {
        return Cow::Borrowed(u.as_bytes());
    }
    if std::str::from_utf8(raw).is_ok() {
        return Cow::Borrowed(raw);
    }
    match decode_name(raw, NameEncoding::Cp437) {
        Ok(s) => Cow::Owned(s.into_bytes()),
        Err(_) => Cow::Borrowed(raw),
    }
}

/// A DOS date and time (local time of the writer, no zone) as a timestamp,
/// read as UTC; `None` for an impossible date.
pub(crate) fn dos_time(date: u16, time: u16) -> Option<Timestamp> {
    if date == 0 {
        return None;
    }
    let year = 1980 + i64::from(date >> 9);
    let month = u32::from((date >> 5) & 0x0f);
    let day = u32::from(date & 0x1f);
    let hour = i64::from(time >> 11);
    let min = i64::from((time >> 5) & 0x3f);
    let sec = i64::from(time & 0x1f) * 2;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    if hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(Timestamp::new(
        days * 86_400 + hour * 3600 + min * 60 + sec,
        0,
    ))
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dos_time_converts_and_refuses_impossible_dates() {
        // 2024-02-29 13:45:58
        let date = ((2024 - 1980) << 9) | (2 << 5) | 29;
        let time = (13 << 11) | (45 << 5) | 29;
        assert_eq!(dos_time(date, time), Some(Timestamp::new(1_709_214_358, 0)));
        assert_eq!(dos_time(0, 0), None);
        // 2023-02-29 does not exist; month 13; hour 24.
        assert_eq!(dos_time(((2023 - 1980) << 9) | (2 << 5) | 29, 0), None);
        assert_eq!(dos_time((44 << 9) | (13 << 5) | 1, 0), None);
        assert_eq!(dos_time((44 << 9) | (1 << 5) | 1, 24 << 11), None);
        // 1980-01-01 00:00:00
        assert_eq!(
            dos_time((1 << 5) | 1, 0),
            Some(Timestamp::new(315_532_800, 0))
        );
    }

    #[test]
    fn eocd_prefers_a_record_ending_at_the_end() {
        let mut tail = vec![0u8; 10];
        let mut rec = vec![0x50, 0x4b, 0x05, 0x06];
        rec.extend([0u8; 16]);
        rec.extend(3u16.to_le_bytes());
        rec.extend(b"abc");
        tail.extend(&rec);
        let e = find_eocd(&tail, 100).unwrap();
        assert_eq!(e.pos, 110);
        assert!(find_eocd(&tail[..15], 0).is_none());
        // A comment longer than what is left is not this record.
        let mut bad = rec.clone();
        bad[20] = 9;
        assert!(find_eocd(&bad, 0).is_none());
    }

    #[test]
    fn extras_refuse_overruns_and_duplicate_zip64() {
        assert!(parse_extras(&[1, 0, 9, 0, 1, 2], b"n").is_err());
        let two = [1, 0, 0, 0, 1, 0, 0, 0];
        assert!(parse_extras(&two, b"n").is_err());
        // Trailing padding shorter than a field header is ignored.
        assert_eq!(parse_extras(&[0, 0], b"n").unwrap(), Extras::default());
        // An unknown field is skipped.
        assert_eq!(
            parse_extras(&[0x34, 0x12, 2, 0, 9, 9], b"n").unwrap(),
            Extras::default()
        );
    }

    #[test]
    fn unicode_path_needs_a_matching_crc() {
        let name = b"caf\x82";
        let mut f = vec![0x75, 0x70];
        let mut body = vec![1u8];
        body.extend(crc32fast::hash(name).to_le_bytes());
        body.extend("café".as_bytes());
        f.extend((body.len() as u16).to_le_bytes());
        f.extend(&body);
        assert_eq!(parse_extras(&f, name).unwrap().unicode_path, Some("café"));
        assert_eq!(parse_extras(&f, b"other").unwrap().unicode_path, None);
    }

    #[test]
    fn zip64_fields_are_read_in_order_and_bounded() {
        let f = CdFixed {
            made_by: 0,
            flags: 0,
            method: 0,
            dos_time: 0,
            dos_date: 0,
            crc32: 0,
            csize: u32::MAX,
            usize: 5,
            name_len: 0,
            extra_len: 0,
            comment_len: 0,
            disk: 0,
            external_attr: 0,
            header_offset: u32::MAX,
        };
        let mut z = Vec::new();
        z.extend(7u64.to_le_bytes());
        z.extend(9u64.to_le_bytes());
        let s = resolve_zip64(&f, Some(&z)).unwrap();
        assert_eq!((s.usize, s.csize, s.header_offset), (5, 7, 9));
        assert!(resolve_zip64(&f, Some(&z[..12])).is_err());
        assert!(resolve_zip64(&f, None).is_err());
    }

    #[test]
    fn names_follow_the_decode_order() {
        // UTF-8 flag.
        assert_eq!(
            &*decode_member_name("é".as_bytes(), true, None),
            "é".as_bytes()
        );
        // Unicode path beats the raw bytes.
        assert_eq!(&*decode_member_name(b"x", false, Some("y")), b"y");
        // Valid UTF-8 without the flag.
        assert_eq!(
            &*decode_member_name("日本".as_bytes(), false, None),
            "日本".as_bytes()
        );
        // CP437 otherwise.
        assert_eq!(
            &*decode_member_name(b"\x80\x81", false, None),
            "Çü".as_bytes()
        );
        // NUL stays raw for the index to refuse.
        assert_eq!(&*decode_member_name(b"a\0\x80", false, None), b"a\0\x80");
    }

    #[test]
    fn ntfs_time_converts() {
        let mut d = vec![0u8; 4];
        d.extend(1u16.to_le_bytes());
        d.extend(24u16.to_le_bytes());
        let ft = NTFS_EPOCH_DELTA + 15 * 10_000_000 + 5;
        d.extend(ft.to_le_bytes());
        d.extend([0u8; 16]);
        assert_eq!(ntfs_mtime(&d), Some(Timestamp::new(15, 500)));
    }

    proptest::proptest! {
        /// No byte string panics the pure parsers.
        #[test]
        fn pure_parsers_never_panic(b in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..512),
                                    name in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..16)) {
            let _ = find_eocd(&b, 0);
            let _ = parse_extras(&b, &name);
            let _ = parse_z64_eocd(&b);
            let _ = decode_member_name(&b, b.first().is_some_and(|x| x & 1 == 1), None);
            if b.len() >= CDH_LEN {
                let mut fixed = [0u8; CDH_LEN];
                fixed.copy_from_slice(&b[..CDH_LEN]);
                fixed[..4].copy_from_slice(&CDH_SIG.to_le_bytes());
                if let Some(f) = parse_cd_fixed(&fixed) {
                    let _ = resolve_zip64(&f, Some(&b[CDH_LEN..]));
                }
            }
            if b.len() >= 4 {
                let _ = dos_time(u16::from_le_bytes([b[0], b[1]]), u16::from_le_bytes([b[2], b[3]]));
            }
        }
    }
}
