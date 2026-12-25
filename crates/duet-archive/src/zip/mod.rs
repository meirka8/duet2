// SPDX-License-Identifier: MIT
//! Zip archives, read side (T-6.1.3, FR-VFS-02/03; writing is B12).
//!
//! # What is read
//!
//! The central directory, never the local headers, decides what the
//! archive holds (as `unzip`, 7-Zip and Python do): the end record is
//! found in the last 64 KiB (+ the zip64 locator), the zip64 end record is
//! used when the locator is there, and the directory is streamed through
//! a bounded buffer, one header at a time. Data in front of the first
//! member (a self-extracting stub, a prepended script) is tolerated: the
//! offset between where the directory is and where the end record says it
//! is gets added to every member offset. A member's local header is only
//! read when the member is opened, and must agree with the directory
//! (signature, name, method, encryption; and sizes and CRC when it states
//! them), or the open fails.
//!
//! - **Names**, in the plan's decode order: the UTF-8 flag (bit 11) →
//!   the Info-ZIP Unicode Path field (0x7075, only if its CRC matches the
//!   header's name) → the bytes if they are valid UTF-8 → CP437. `\` is a
//!   separator (Windows-made archives), so `a\..\..\x` is a traversal and
//!   the Windows `.. `/`...` aliases are refused (`NameOptions`).
//! - **Kinds**: a trailing `/`, the MS-DOS directory attribute or a Unix
//!   directory mode make a directory; a Unix mode (external attributes'
//!   high half, for archives made on Unix or macOS, or flagged with the
//!   0x8000 Unix extension bit) of a link makes a symbolic link, whose
//!   target is the member's data (at most `max_path_len` bytes, read at
//!   open; one is refused, not followed, if it cannot be read); FIFO,
//!   device and socket modes are listed, never readable.
//! - **Times**: the extended timestamp (0x5455) → NTFS (0x000A) → the DOS
//!   date and time, which carries no zone and is read as UTC.
//! - **Ownership**: Info-ZIP's 0x7875 UID/GID.
//!
//! # Member streams
//!
//! Stored members are a byte range of the container (`RANDOM_READ |
//! CHEAP_SEEK` when the container has them); deflate and deflate64 members
//! decompress as they are read and seek by re-decompressing (`RANDOM_READ`
//! only). Both check the CRC-32 before the end is reported, and a decompressed
//! stream that is longer or shorter than the directory says fails. The
//! last byte itself comes checked from a compressed member, and from a
//! stored one read in order; a caller that seeks near the end of a plain
//! stored member gets its last bytes unchecked, and the verdict with the
//! next read, the one that would report the end. Other
//! methods (bzip2, LZMA, zstd, xz, PPMd, implode...) are listed and fail to
//! open with "compression method ... is not supported".
//!
//! # Encrypted members
//!
//! Listed without a password, marked in [`ZipLocator::encryption`].
//! Opening one of the traditional PKWARE (ZipCrypto) or WinZip AES (AE-1,
//! AE-2; 128, 192, 256 bits) kind asks the mount's secret source
//! (`MountOptions::secrets`, or the table's):
//! - no password: `ErrorKind::NeedsPassword`, before any byte is read;
//! - the member's quick check fails: `ErrorKind::BadPassword`;
//! - the check passes and the data then turns out corrupt: the *read*
//!   fails with [`WrongPasswordOrDamaged`] and the password is dropped.
//!
//! What a read that touches an encrypted member's last byte returns was
//! checked first (AES: the authentication code; ZipCrypto: the CRC-32),
//! also after a seek, which then costs a pass over the member. An archive
//! inside such a member is checked in full before it is parsed. An error
//! of the container itself is passed on and leaves the password alone. Stored AES members seek for free;
//! ZipCrypto ones decrypt from the start. What no password can help with is
//! `Fatal` without asking: PKWARE strong encryption, an AES field that is
//! missing or has an unknown key size, an unsupported compression method,
//! sizes too small for the encryption header. An encrypted symbolic link is
//! refused by the index (its target is needed to list it, and an index
//! never depends on a password). The formats and their limits are in
//! `crypto.rs`.
//!
//! # Hostile input
//!
//! Refused for the whole archive (`Fatal`, naming the offset): no end
//! record; split/spanned archives; a central directory outside the
//! container, encrypted, truncated, with a bad header signature, holding
//! more or fewer headers than the end record says (except the classic
//! 16-bit count wrapping past 65 535), or claiming more members than fit
//! in its size or than `max_members`; an extra field running past its
//! header, two zip64 fields, a 32-bit field at its maximum with no zip64
//! value for it; a member whose data would lie outside the area before
//! the directory; two members whose data overlap (the overlapping-file
//! "better zip bomb"); a link whose local header pushes its data into the
//! next member. Every member's data is bounded by the next member's local
//! header (or the directory): opening one whose local name and extra field
//! would push its data past that bound fails, so a member can never read
//! another member's bytes or the directory. Through the index: every name rule of
//! [`crate::MemberPath`], the declared-ratio and total-size limits, member
//! and node counts.

pub(crate) mod cd;
pub(crate) mod crypto;
pub(crate) mod stream;

use async_trait::async_trait;
use duet_types::{Caps, EntryKind, ErrorKind, Result, Timestamp, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::{MountSource, Secret};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, BufReader};

use crate::container::open_container;
use crate::format::{ArchiveFormat, Probe};
use crate::index::{FileMember, IndexBuilder, MemberMeta, RawKind, RawMember};
use crate::io::RangeReader;
use crate::member::{NameEncoding, NameOptions, RejectReason};
use crate::registry::has_extension;

pub use cd::Encryption;
use cd::*;
pub use crypto::WrongPasswordOrDamaged;
use crypto::{
    AES_CODE, AES_VERIFIER, AesKeys, AesStrength, Body, EncryptedMember, UsedSecret,
    ZIPCRYPTO_HEADER, ZipCryptoKeys,
};
use stream::{Codec, InflatingMember, StoredMember};

/// The zip format.
#[derive(Debug, Clone, Copy, Default)]
pub struct ZipFormat;

/// Where a zip member is and how to read it (from the central directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipLocator {
    /// The local header's offset in the container (any prefix included).
    pub header_offset: u64,
    pub compressed_size: u64,
    pub crc32: u32,
    /// The compression method (for AES, the method inside the
    /// encryption).
    pub method: u16,
    /// How the member is encrypted, if it is.
    pub encryption: Option<Encryption>,
    /// CRC-32 of the directory's name for the member, to check the local
    /// header's.
    name_crc: u32,
    /// Low 29 bits: the bytes the local header's name and extra field may
    /// take before the member's data would reach the next member (or the
    /// central directory), saturated (they take at most 131 070); bit 29:
    /// AE-2, no CRC-32; bit 30: the directory's encryption flag; bit 31:
    /// sizes in a data descriptor.
    room_flags: u32,
}

const ROOM_MASK: u32 = (1 << 29) - 1;
const RF_AE2: u32 = 1 << 29;
const RF_ENCRYPTED: u32 = 1 << 30;
const RF_DESCRIPTOR: u32 = 1 << 31;

impl ZipLocator {
    /// Whether opening it needs a password.
    pub fn is_encrypted(&self) -> bool {
        self.encryption.is_some()
    }

    /// WinZip AE-2: the CRC-32 field means nothing, the authentication code
    /// replaces it. Any other version keeps the CRC-32 check.
    fn is_ae2(&self) -> bool {
        self.room_flags & RF_AE2 != 0
    }

    /// The method field the directory (and so the local header) holds.
    fn cd_method(&self) -> u16 {
        match self.encryption {
            Some(Encryption::Aes { .. }) => METHOD_AES,
            _ => self.method,
        }
    }

    /// Room for the local name and extra field (see `room_flags`).
    fn room(&self) -> u64 {
        u64::from(self.room_flags & ROOM_MASK)
    }

    fn set_room(&mut self, room: u64) {
        let r = u32::try_from(room.min(u64::from(ROOM_MASK))).unwrap_or(ROOM_MASK);
        self.room_flags = (self.room_flags & !ROOM_MASK) | r;
    }
}

fn corrupt(offset: u64, what: impl std::fmt::Display) -> Box<VfsError> {
    Box::new(VfsError::new(
        ErrorKind::Fatal,
        format!("corrupt archive at byte {offset}: {what}"),
    ))
}

fn fatal(msg: impl Into<String>) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Fatal, msg))
}

fn io_err(e: std::io::Error) -> Box<VfsError> {
    Box::new(VfsError::from_io(e))
}

/// A read of `len` bytes at `offset`, or a "truncated" error naming it.
async fn read_at(
    r: &mut Box<dyn AsyncReadSeek>,
    offset: u64,
    buf: &mut [u8],
    what: &str,
) -> Result<()> {
    r.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(io_err)?;
    r.read_exact(buf).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            corrupt(offset, format!("the archive ends inside the {what}"))
        } else {
            io_err(e)
        }
    })?;
    Ok(())
}

/// Host systems whose external attributes carry a Unix mode.
const HOST_UNIX: u8 = 3;
const HOST_MACOS: u8 = 19;
/// The MS-DOS directory attribute.
const DOS_DIR: u32 = 0x10;
/// 7-Zip's "Unix mode in the high half" marker for non-Unix hosts.
const UNIX_EXTENSION: u32 = 0x8000;

const S_IFMT: u32 = 0o170_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFLNK: u32 = 0o120_000;
const S_IFIFO: u32 = 0o010_000;
const S_IFCHR: u32 = 0o020_000;
const S_IFBLK: u32 = 0o060_000;
const S_IFSOCK: u32 = 0o140_000;

/// Where the central directory is, after the end records are read.
#[derive(Debug, Clone, Copy)]
struct Directory {
    start: u64,
    size: u64,
    entries: u64,
    /// Bytes in front of what the archive's offsets count from.
    prefix: u64,
    /// The count is the classic 16-bit one (it may have wrapped).
    count_is_16bit: bool,
}

impl ZipFormat {
    async fn find_directory(&self, r: &mut Box<dyn AsyncReadSeek>, size: u64) -> Result<Directory> {
        if size < EOCD_LEN as u64 {
            return Err(fatal("not a zip archive: too short for an end record"));
        }
        let tail_len = size.min(TAIL_MAX);
        let tail_off = size - tail_len;
        // `TAIL_MAX` is 65 577 bytes.
        let mut tail = vec![0u8; tail_len as usize];
        read_at(r, tail_off, &mut tail, "end record").await?;
        let eocd = find_eocd(&tail, tail_off).ok_or_else(|| {
            fatal("not a zip archive (no end-of-central-directory record in the last 64 KiB)")
        })?;
        drop(tail);

        let (disk, cd_disk, on_disk, entries, cd_size, cd_offset, cd_end, count_is_16bit);
        match eocd.locator {
            Some(loc) => {
                if loc.disk != 0 || loc.disks > 1 {
                    return Err(fatal(
                        "split or spanned zip archives (more than one disk) are not supported",
                    ));
                }
                let z = self.read_z64(r, &loc).await?;
                // The classic fields that are not at their maximum must
                // agree with the zip64 record.
                let agree = (eocd.entries == u16::MAX || u64::from(eocd.entries) == z.entries)
                    && (eocd.cd_size == u32::MAX || u64::from(eocd.cd_size) == z.cd_size)
                    && (eocd.cd_offset == u32::MAX || u64::from(eocd.cd_offset) == z.cd_offset);
                if !agree {
                    return Err(corrupt(
                        eocd.pos,
                        "the end record and the zip64 end record disagree",
                    ));
                }
                disk = z.disk;
                cd_disk = z.cd_disk;
                on_disk = z.entries_on_disk;
                entries = z.entries;
                cd_size = z.cd_size;
                cd_offset = z.cd_offset;
                cd_end = z.pos;
                count_is_16bit = false;
            }
            None => {
                disk = u32::from(eocd.disk);
                cd_disk = u32::from(eocd.cd_disk);
                on_disk = u64::from(eocd.entries_on_disk);
                entries = u64::from(eocd.entries);
                cd_size = u64::from(eocd.cd_size);
                cd_offset = u64::from(eocd.cd_offset);
                cd_end = eocd.pos;
                count_is_16bit = true;
            }
        }
        if disk != 0 || cd_disk != 0 || on_disk != entries {
            return Err(fatal(
                "split or spanned zip archives (more than one disk) are not supported",
            ));
        }
        let claimed_end = cd_offset
            .checked_add(cd_size)
            .filter(|&e| e <= cd_end)
            .ok_or_else(|| {
                corrupt(
                    cd_end,
                    format!(
                        "the central directory ({cd_size} bytes at {cd_offset}) lies outside \
                         the archive"
                    ),
                )
            })?;
        let mut dir = Directory {
            start: cd_offset,
            size: cd_size,
            entries,
            prefix: 0,
            count_is_16bit,
        };
        if cd_size == 0 {
            // Empty (and the room check refuses a count without headers).
            return Ok(dir);
        }
        // Where the directory really is: right before the end record (data
        // was prepended: a self-extracting stub), or where it says.
        let shift = cd_end - claimed_end;
        let mut sig = [0u8; 4];
        let mut found = false;
        for prefix in [shift, 0] {
            read_at(r, cd_offset + prefix, &mut sig, "central directory").await?;
            if u32::from_le_bytes(sig) == CDH_SIG {
                dir.start = cd_offset + prefix;
                dir.prefix = prefix;
                found = true;
                break;
            }
        }
        if !found {
            return Err(corrupt(
                cd_offset,
                "no central directory where the end record says it is",
            ));
        }
        Ok(dir)
    }

    async fn read_z64(&self, r: &mut Box<dyn AsyncReadSeek>, loc: &Z64Locator) -> Result<Z64Pos> {
        let mut rec = [0u8; Z64_EOCD_LEN];
        // Where the locator says, or (data prepended) right before it.
        let candidates = [Some(loc.offset), loc.pos.checked_sub(Z64_EOCD_LEN as u64)];
        for pos in candidates.into_iter().flatten() {
            if pos
                .checked_add(Z64_EOCD_LEN as u64)
                .is_none_or(|e| e > loc.pos)
            {
                continue;
            }
            read_at(r, pos, &mut rec, "zip64 end record").await?;
            if let Some(z) = parse_z64_eocd(&rec) {
                return Ok(Z64Pos {
                    pos,
                    disk: z.disk,
                    cd_disk: z.cd_disk,
                    entries_on_disk: z.entries_on_disk,
                    entries: z.entries,
                    cd_size: z.cd_size,
                    cd_offset: z.cd_offset,
                });
            }
        }
        Err(corrupt(
            loc.pos,
            "the zip64 locator points at no zip64 end record",
        ))
    }

    async fn parse_inner(
        &self,
        src: &MountSource,
        out: &mut IndexBuilder<ZipLocator>,
    ) -> Result<()> {
        let size = src.size;
        let mut r = open_container(src).await?;
        let dir = self.find_directory(&mut r, size).await?;
        let limits = *out.limits();
        if dir.entries > limits.max_members {
            return Err(limits.over_members());
        }
        if dir.entries > dir.size / CDH_LEN as u64 {
            return Err(corrupt(
                dir.start,
                format!(
                    "the end record claims {} members but the {}-byte central directory has \
                     room for at most {}",
                    dir.entries,
                    dir.size,
                    dir.size / CDH_LEN as u64
                ),
            ));
        }
        r.seek(std::io::SeekFrom::Start(dir.start))
            .await
            .map_err(io_err)?;
        let mut cdr = BufReader::with_capacity(256 * 1024, (&mut r).take(dir.size));
        // Local-header offset and the least span of every member, for the
        // overlap check.
        let mut spans: Vec<(u64, u64)> = Vec::new();
        let mut links = Window::new();
        // Where every link's data really ended (its local header read), to
        // check against the next member once all offsets are known.
        let mut link_ends: Vec<(u64, u64)> = Vec::new();
        let mut name = Vec::new();
        let mut extra = Vec::new();
        let mut pos = dir.start;
        let end = dir.start + dir.size;
        let mut parsed: u64 = 0;
        while pos < end {
            if parsed.is_multiple_of(256) {
                src.options.cancel.check()?;
            }
            if parsed > 0 && parsed.is_multiple_of(4096) {
                // Readers that are always ready (memory, the page cache)
                // would otherwise hold this worker for the whole directory.
                tokio::task::yield_now().await;
            }
            let mut fixed = [0u8; CDH_LEN];
            if end - pos < 4 {
                return Err(corrupt(pos, "truncated central directory"));
            }
            read_cd(&mut cdr, &mut fixed[..4], pos).await?;
            let sig = u32::from_le_bytes([fixed[0], fixed[1], fixed[2], fixed[3]]);
            if sig == DIGITAL_SIG {
                // The optional digital signature record ends the directory.
                break;
            }
            if sig != CDH_SIG {
                return Err(corrupt(pos, "bad central directory header signature"));
            }
            if end - pos < CDH_LEN as u64 {
                return Err(corrupt(pos, "truncated central directory header"));
            }
            read_cd(&mut cdr, &mut fixed[4..], pos).await?;
            let f = parse_cd_fixed(&fixed).ok_or_else(|| corrupt(pos, "bad header"))?;
            let var = u64::from(f.name_len) + u64::from(f.extra_len) + u64::from(f.comment_len);
            if end - pos - (CDH_LEN as u64) < var {
                return Err(corrupt(
                    pos,
                    "a central directory header runs past the directory",
                ));
            }
            name.resize(usize::from(f.name_len), 0);
            read_cd(&mut cdr, &mut name, pos).await?;
            extra.resize(usize::from(f.extra_len), 0);
            read_cd(&mut cdr, &mut extra, pos).await?;
            skip_cd(&mut cdr, u64::from(f.comment_len), pos).await?;
            let here = pos;
            pos += CDH_LEN as u64 + var;
            parsed += 1;
            if parsed > dir.entries && !dir.count_is_16bit {
                return Err(corrupt(
                    here,
                    format!(
                        "the central directory holds more than the {} members the end record \
                         says",
                        dir.entries
                    ),
                ));
            }
            // `spans` and, for a link, `link_ends`, both of which double.
            out.hold_more(4 * size_of::<(u64, u64)>() as u64)?;
            self.add_entry(
                src,
                &dir,
                &f,
                &name,
                &extra,
                here,
                out,
                &mut spans,
                &mut links,
                &mut link_ends,
            )
            .await?;
        }
        // Writers without zip64 either wrap the classic count (mod 65 536)
        // or cap it at 0xFFFF.
        let consistent = parsed == dir.entries
            || (dir.count_is_16bit && parsed % 65_536 == dir.entries && parsed > dir.entries)
            || (dir.count_is_16bit && dir.entries == 0xFFFF && parsed >= 0xFFFF);
        if !consistent {
            return Err(corrupt(
                dir.start,
                format!(
                    "the central directory holds {parsed} members, the end record says {}",
                    dir.entries
                ),
            ));
        }
        check_overlaps(&mut spans)?;
        // Now that every member's offset is known: how far each one's data
        // may reach (the next member's local header, or the directory).
        let limit_of = |offset: u64| -> u64 {
            let i = spans.partition_point(|&(o, _)| o <= offset);
            spans.get(i).map_or(dir.start, |&(o, _)| o)
        };
        for &(offset, end) in &link_ends {
            if end > limit_of(offset) {
                return Err(corrupt(
                    offset,
                    "a link member's data reaches into the next member or the central directory",
                ));
            }
        }
        out.for_each_locator_mut(|loc| {
            let limit = limit_of(loc.header_offset);
            let fixed_end = loc.header_offset + LFH_LEN as u64 + loc.compressed_size;
            loc.set_room(limit.saturating_sub(fixed_end));
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn add_entry(
        &self,
        src: &MountSource,
        dir: &Directory,
        f: &CdFixed,
        raw_name: &[u8],
        extra: &[u8],
        at: u64,
        out: &mut IndexBuilder<ZipLocator>,
        spans: &mut Vec<(u64, u64)>,
        links: &mut Window,
        link_ends: &mut Vec<(u64, u64)>,
    ) -> Result<()> {
        if f.flags & FLAG_CD_MASKED != 0 {
            return Err(fatal(
                "the archive's central directory is encrypted (PKWARE strong encryption), \
                 which is not supported",
            ));
        }
        let x = parse_extras(extra, raw_name).map_err(|e| corrupt(at, e))?;
        let sizes = resolve_zip64(f, x.zip64).map_err(|e| corrupt(at, e))?;
        if sizes.disk != 0 {
            return Err(fatal(
                "split or spanned zip archives (more than one disk) are not supported",
            ));
        }
        let header_offset = sizes
            .header_offset
            .checked_add(dir.prefix)
            .ok_or_else(|| corrupt(at, "member offset overflows"))?;
        // The member (local header, name, data) must lie before the
        // directory.
        let span = (LFH_LEN as u64)
            .saturating_add(u64::from(f.name_len))
            .saturating_add(sizes.csize);
        if header_offset
            .checked_add(span)
            .is_none_or(|e| e > dir.start)
        {
            return Err(corrupt(
                at,
                format!(
                    "a member's data ({} bytes at {header_offset}) lies outside the area \
                     before the central directory",
                    sizes.csize
                ),
            ));
        }
        spans.push((header_offset, span));

        let host = (f.made_by >> 8) as u8;
        let unix_mode = {
            let high = f.external_attr >> 16;
            let unixy =
                host == HOST_UNIX || host == HOST_MACOS || f.external_attr & UNIX_EXTENSION != 0;
            (unixy && high != 0).then_some(high)
        };
        let encryption = (f.flags & FLAG_ENCRYPTED != 0 || f.method == METHOD_AES).then(|| {
            if f.method == METHOD_AES {
                Encryption::Aes {
                    strength: x.aes.map(|a| a.strength),
                }
            } else if f.flags & FLAG_STRONG != 0 {
                Encryption::Strong
            } else {
                Encryption::Traditional
            }
        });
        let method = match (f.method, x.aes) {
            (METHOD_AES, Some(a)) => a.method,
            (m, _) => m,
        };
        let modified = x
            .ext_mtime
            .map(|s| Timestamp::new(s, 0))
            .or(x.ntfs_mtime)
            .or_else(|| dos_time(f.dos_date, f.dos_time));
        let meta = MemberMeta {
            modified,
            mode: unix_mode.map(|m| m & 0o7777),
            uid: x.uid,
            gid: x.gid,
        };
        let locator = ZipLocator {
            header_offset,
            compressed_size: sizes.csize,
            crc32: f.crc32,
            method,
            encryption,
            name_crc: crc32fast::hash(raw_name),
            // The room is set once all offsets are known (`parse_inner`).
            room_flags: ROOM_MASK
                | if f.flags & FLAG_ENCRYPTED != 0 {
                    RF_ENCRYPTED
                } else {
                    0
                }
                | if f.flags & FLAG_DESCRIPTOR != 0 {
                    RF_DESCRIPTOR
                } else {
                    0
                }
                | if f.method == METHOD_AES && x.aes.is_some_and(|a| a.version == 2) {
                    RF_AE2
                } else {
                    0
                },
        };
        let utf8 = f.flags & FLAG_UTF8 != 0;
        // Before any decode: a name this long is refused whatever it says.
        if raw_name.len() > out.limits().max_path_len.saturating_mul(4) {
            return out.reject(
                raw_name,
                RejectReason::PathTooLong {
                    len: raw_name.len(),
                    max: out.limits().max_path_len,
                },
            );
        }
        let name = decode_member_name(raw_name, utf8, x.unicode_path);
        // No type bits (a mode of permissions only): the DOS attribute
        // decides.
        let type_bits = unix_mode.map(|m| m & S_IFMT).filter(|&t| t != 0);
        let is_dir = raw_name.last() == Some(&b'/')
            || raw_name.last() == Some(&b'\\')
            || type_bits == Some(S_IFDIR)
            || (type_bits.is_none() && f.external_attr & DOS_DIR != 0);
        let kind = if is_dir {
            RawKind::Dir
        } else {
            match type_bits {
                Some(S_IFLNK) => {
                    let target = self
                        .read_link_target(src, &locator, sizes.usize, out, links, link_ends)
                        .await?;
                    let target = match target {
                        Some(t) => decode_member_name(&t, utf8, None).into_owned(),
                        // Refused below as `BadLinkTarget`.
                        None => Vec::new(),
                    };
                    RawKind::Symlink { target }
                }
                Some(S_IFIFO) => RawKind::Special(EntryKind::Fifo),
                Some(S_IFCHR) => RawKind::Special(EntryKind::CharDevice),
                Some(S_IFBLK) => RawKind::Special(EntryKind::BlockDevice),
                Some(S_IFSOCK) => RawKind::Special(EntryKind::Socket),
                // Regular files, no mode, and unknown type bits.
                _ => RawKind::File {
                    size: sizes.usize,
                    compressed: Some(sizes.csize),
                    data: locator,
                },
            }
        };
        out.add(RawMember {
            name: &name,
            kind,
            meta,
        })
    }

    /// A link member's target: its data, if it is small, readable and
    /// intact; `None` makes the index refuse the link.
    async fn read_link_target(
        &self,
        src: &MountSource,
        loc: &ZipLocator,
        size: u64,
        out: &IndexBuilder<ZipLocator>,
        links: &mut Window,
        link_ends: &mut Vec<(u64, u64)>,
    ) -> Result<Option<Vec<u8>>> {
        let max = out.limits().max_path_len as u64;
        if loc.encryption.is_some() || size == 0 || size > max {
            return Ok(None);
        }
        // A compressed link target of 4 KiB cannot need more than a
        // little over 4 KiB of input.
        if loc.compressed_size > max + 1024 {
            return Ok(None);
        }
        let Some(head) = links.get(src, loc.header_offset, LFH_LEN as u64).await? else {
            return Ok(None);
        };
        let mut fixed = [0u8; LFH_LEN];
        fixed.copy_from_slice(head);
        let Some(l) = parse_local(&fixed) else {
            return Ok(None);
        };
        let data_off = LFH_LEN as u64 + u64::from(l.name_len) + u64::from(l.extra_len);
        let Some(all) = links
            .get(src, loc.header_offset, data_off + loc.compressed_size)
            .await?
        else {
            return Ok(None);
        };
        let name = &all[LFH_LEN..LFH_LEN + usize::from(l.name_len)];
        if check_local(&l, name, loc).is_err() {
            return Ok(None);
        }
        link_ends.push((
            loc.header_offset,
            loc.header_offset + data_off + loc.compressed_size,
        ));
        let comp = all[data_off as usize..].to_vec();
        let target = match loc.method {
            METHOD_STORED => comp,
            m @ (METHOD_DEFLATE | METHOD_DEFLATE64) => {
                let Some(codec) = Codec::new(m) else {
                    return Ok(None);
                };
                let len = comp.len() as u64;
                let Ok(raw) = RangeReader::new(Box::new(std::io::Cursor::new(comp)), 0, len).await
                else {
                    return Ok(None);
                };
                // Checks the size and the CRC.
                let mut s = InflatingMember::new(Body::Plain(raw), codec, size, Some(loc.crc32));
                let mut t = Vec::new();
                if s.read_to_end(&mut t).await.is_err() {
                    return Ok(None);
                }
                return Ok(Some(t));
            }
            _ => return Ok(None),
        };
        if target.len() as u64 != size || crc32fast::hash(&target) != loc.crc32 {
            return Ok(None);
        }
        Ok(Some(target))
    }
}

/// A read-ahead window over the container for link targets: links packed
/// together (a hostile archive of a million of them) cost one read per
/// window, not a seek and three reads each.
struct Window {
    r: Option<Box<dyn AsyncReadSeek>>,
    start: u64,
    buf: Vec<u8>,
}

/// Bytes a window reads at least.
const WINDOW: u64 = 64 * 1024;

impl Window {
    fn new() -> Self {
        Window {
            r: None,
            start: 0,
            buf: Vec::new(),
        }
    }

    /// `len` bytes at `off` (at most ~200 KiB: a local header with its
    /// name, extra field and a link target), or `None` past the end of
    /// the container.
    async fn get(&mut self, src: &MountSource, off: u64, len: u64) -> Result<Option<&[u8]>> {
        let Some(end) = off.checked_add(len).filter(|&e| e <= src.size) else {
            return Ok(None);
        };
        let cached_end = self.start + self.buf.len() as u64;
        if !(off >= self.start && end <= cached_end) {
            let want = len.max(WINDOW).min(src.size - off);
            let r = match &mut self.r {
                Some(r) => r,
                None => self.r.insert(open_container(src).await?),
            };
            // `want` is at most `len` (bounded by the caller) or WINDOW.
            self.buf.resize(want as usize, 0);
            self.start = off;
            let read = async {
                r.seek(std::io::SeekFrom::Start(off)).await?;
                r.read_exact(&mut self.buf).await
            };
            if let Err(e) = read.await {
                self.buf.clear();
                // The container is shorter than it said (it shrank): no
                // target. Any other I/O error is the open's error.
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    return Ok(None);
                }
                return Err(io_err(e));
            }
        }
        let at = (off - self.start) as usize;
        Ok(Some(&self.buf[at..at + len as usize]))
    }
}

#[derive(Debug, Clone, Copy)]
struct Z64Pos {
    pos: u64,
    disk: u32,
    cd_disk: u32,
    entries_on_disk: u64,
    entries: u64,
    cd_size: u64,
    cd_offset: u64,
}

async fn read_cd<R: AsyncRead + Unpin>(r: &mut R, buf: &mut [u8], at: u64) -> Result<()> {
    r.read_exact(buf).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            corrupt(at, "truncated central directory")
        } else {
            io_err(e)
        }
    })?;
    Ok(())
}

async fn skip_cd<R: AsyncRead + Unpin>(r: &mut R, n: u64, at: u64) -> Result<()> {
    let got = tokio::io::copy(&mut r.take(n), &mut tokio::io::sink())
        .await
        .map_err(io_err)?;
    if got != n {
        return Err(corrupt(at, "truncated central directory"));
    }
    Ok(())
}

/// Refuses members whose data overlap: several directory entries sharing
/// one stream is how the "overlapping files" zip bomb gets a huge output
/// from a small archive past per-member ratio checks.
fn check_overlaps(spans: &mut [(u64, u64)]) -> Result<()> {
    spans.sort_unstable();
    for w in spans.windows(2) {
        let (a, alen) = w[0];
        let (b, _) = w[1];
        if a.saturating_add(alen) > b {
            return Err(fatal(format!(
                "members overlap (the one at byte {a} runs into the one at byte {b}): a \
                 corrupt archive or an overlapping-file zip bomb"
            )));
        }
    }
    Ok(())
}

/// Reads and checks `loc`'s local header; returns it and where the
/// member's data starts.
async fn local_data_start(
    r: &mut Box<dyn AsyncReadSeek>,
    loc: &ZipLocator,
) -> Result<(LocalFixed, u64)> {
    let at = loc.header_offset;
    let mut fixed = [0u8; LFH_LEN];
    read_at(r, at, &mut fixed, "local header").await?;
    let l = parse_local(&fixed).ok_or_else(|| corrupt(at, "bad local header signature"))?;
    let var = u64::from(l.name_len) + u64::from(l.extra_len);
    if var > loc.room() {
        return Err(corrupt(
            at,
            "the local header's name and extra field push the member's data into the next \
             member or the central directory",
        ));
    }
    let mut name = vec![0u8; usize::from(l.name_len)];
    r.read_exact(&mut name).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            corrupt(at, "the archive ends inside the local header")
        } else {
            io_err(e)
        }
    })?;
    check_local(&l, &name, loc).map_err(|e| corrupt(at, e))?;
    Ok((l, at + LFH_LEN as u64 + var))
}

/// Passwords tried per open, whatever the source keeps answering.
pub(crate) const MAX_ATTEMPTS: u32 = 8;

/// A password for `src` from its secret source, if it has one.
pub(crate) async fn ask(src: &MountSource, attempt: u32) -> Option<Secret> {
    src.options.secrets.as_ref()?.secret(&src.id, attempt).await
}

/// How a member's data is wrapped, for the kinds Duet can open.
#[derive(Debug, Clone, Copy)]
enum Cipher {
    None,
    ZipCrypto,
    Aes(AesStrength),
}

/// What unlocks a [`Cipher`].
enum Keys {
    None,
    ZipCrypto(ZipCryptoKeys),
    Aes(Box<AesKeys>),
}

impl Cipher {
    fn of(loc: &ZipLocator) -> Result<Cipher> {
        match loc.encryption {
            None => Ok(Cipher::None),
            Some(Encryption::Traditional) => Ok(Cipher::ZipCrypto),
            Some(Encryption::Strong) => Err(fatal(
                "this member uses PKWARE strong encryption, which is not supported (no password \
                 will open it here)",
            )),
            Some(Encryption::Aes { strength }) => strength
                .and_then(AesStrength::from_byte)
                .map(Cipher::Aes)
                .ok_or_else(|| {
                    corrupt(
                        loc.header_offset,
                        "an AES member's key size is missing or unknown",
                    )
                }),
        }
    }

    /// Bytes in front of the data.
    fn head_len(self) -> usize {
        match self {
            Cipher::None => 0,
            Cipher::ZipCrypto => ZIPCRYPTO_HEADER,
            Cipher::Aes(s) => s.salt_len() + AES_VERIFIER,
        }
    }

    /// Bytes around the data.
    fn overhead(self) -> u64 {
        match self {
            Cipher::Aes(s) => s.overhead(),
            c => c.head_len() as u64,
        }
    }

    /// The keys, or `None` if `password` fails the member's quick check.
    /// `head` is [`Self::head_len`] bytes. Under a millisecond for AES.
    fn unlock(self, password: &[u8], head: &[u8], local: &LocalFixed) -> Option<Keys> {
        match self {
            Cipher::None => Some(Keys::None),
            Cipher::ZipCrypto => {
                // The CRC's high byte; the time's when the CRC was not known
                // yet (it follows in a data descriptor).
                let check = if local.flags & FLAG_DESCRIPTOR != 0 {
                    (local.dos_time >> 8) as u8
                } else {
                    (local.crc32 >> 24) as u8
                };
                ZipCryptoKeys::unlock(password, head.try_into().ok()?, check).map(Keys::ZipCrypto)
            }
            Cipher::Aes(s) => {
                let (salt, verifier) = head.split_at_checked(s.salt_len())?;
                AesKeys::derive(s, password, salt, verifier.try_into().ok()?).map(Keys::Aes)
            }
        }
    }
}

fn disagree(what: &str) -> String {
    format!("the local header's {what} disagrees with the central directory")
}

/// Whether a local header agrees with the central directory: name,
/// method, encryption, and the CRC and compressed size when it states them
/// (no data descriptor, not deferred to zip64).
fn check_local(l: &LocalFixed, name: &[u8], loc: &ZipLocator) -> std::result::Result<(), String> {
    if crc32fast::hash(name) != loc.name_crc {
        return Err(disagree("name"));
    }
    if l.method != loc.cd_method() {
        return Err(disagree("compression method"));
    }
    if (l.flags & FLAG_ENCRYPTED != 0) != (loc.room_flags & RF_ENCRYPTED != 0) {
        return Err(disagree("encryption flag"));
    }
    if l.flags & FLAG_DESCRIPTOR == 0 {
        if l.crc32 != loc.crc32 {
            return Err(disagree("CRC-32"));
        }
        if l.csize != u32::MAX && u64::from(l.csize) != loc.compressed_size {
            return Err(disagree("compressed size"));
        }
    }
    Ok(())
}

#[async_trait]
impl ArchiveFormat for ZipFormat {
    type Locator = ZipLocator;
    type MountState = ();

    fn scheme(&self) -> &'static str {
        "zip"
    }

    fn describe(&self) -> &'static str {
        "zip archive"
    }

    fn probe_len(&self) -> usize {
        4
    }

    fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe {
        // A member first, or an empty archive.
        if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
            Probe::Magic
        } else if has_extension(
            file_name,
            &[
                "zip", "jar", "war", "ear", "apk", "aar", "xpi", "epub", "cbz", "whl", "nupkg",
            ],
        ) {
            Probe::Extension
        } else {
            Probe::No
        }
    }

    fn name_options(&self) -> NameOptions {
        // Names are decoded per member (the UTF-8 flag) before the index
        // sees them, so it gets UTF-8.
        NameOptions {
            encoding: NameEncoding::Utf8,
            backslash_is_separator: true,
        }
    }

    async fn parse(&self, src: &MountSource, out: &mut IndexBuilder<ZipLocator>) -> Result<()> {
        self.parse_inner(src, out).await
    }

    async fn revalidate(&self, src: &MountSource) -> Result<bool> {
        let mut r = open_container(src).await?;
        Ok(self.find_directory(&mut r, src.size).await.is_ok())
    }

    fn member_caps(&self, parent: Caps) -> Caps {
        // What every member stream can do: seek (compressed ones by
        // re-decompressing).
        parent & Caps::RANDOM_READ
    }

    fn member_caps_for(&self, parent: Caps, data: &ZipLocator) -> Caps {
        let Ok(cipher) = Cipher::of(data) else {
            return Caps::empty();
        };
        match data.method {
            // ZipCrypto must decrypt from the start to reach a position.
            METHOD_STORED if matches!(cipher, Cipher::ZipCrypto) => parent & Caps::RANDOM_READ,
            METHOD_STORED => parent & (Caps::RANDOM_READ | Caps::CHEAP_SEEK),
            METHOD_DEFLATE | METHOD_DEFLATE64 => parent & Caps::RANDOM_READ,
            _ => Caps::empty(),
        }
    }

    async fn open_member(
        &self,
        src: &MountSource,
        _state: &(),
        member: FileMember<'_, ZipLocator>,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        let loc = member.data;
        // Everything that no password can help is said before asking for
        // one.
        let cipher = Cipher::of(loc)?;
        let codec = match loc.method {
            METHOD_STORED => None,
            m => Some(Codec::new(m).ok_or_else(|| {
                fatal(format!(
                    "compression method {} is not supported",
                    method_name(m)
                ))
            })?),
        };
        let len = loc
            .compressed_size
            .checked_sub(cipher.overhead())
            .ok_or_else(|| {
                corrupt(
                    loc.header_offset,
                    format!(
                        "an encrypted member's {} bytes are too few for its encryption header",
                        loc.compressed_size
                    ),
                )
            })?;
        if codec.is_none() && len != member.size {
            return Err(corrupt(
                loc.header_offset,
                format!(
                    "a stored member's sizes disagree ({len} stored, {} declared)",
                    member.size
                ),
            ));
        }
        // Without a password nothing is read.
        let mut secret = match loc.encryption {
            Some(enc) => Some(ask(src, 0).await.ok_or_else(|| {
                Box::new(VfsError::new(
                    ErrorKind::NeedsPassword,
                    format!("this zip member is protected by {}", enc.describe()),
                ))
            })?),
            None => None,
        };
        let mut r = open_container(src).await?;
        let (local, start) = local_data_start(&mut r, loc).await?;
        if start
            .checked_add(loc.compressed_size)
            .is_none_or(|e| e > src.size)
        {
            return Err(corrupt(
                loc.header_offset,
                "the member's data runs past the end of the archive",
            ));
        }
        // The largest: a 16-byte salt and the 2-byte verifier.
        let mut head = [0u8; 16 + AES_VERIFIER];
        let head = &mut head[..cipher.head_len()];
        let mut code = [0u8; AES_CODE];
        if !head.is_empty() {
            read_at(&mut r, start, head, "encryption header").await?;
        }
        if let Cipher::Aes(_) = cipher {
            let at = start + loc.compressed_size - AES_CODE as u64;
            read_at(&mut r, at, &mut code, "authentication code").await?;
        }
        let mut attempt = 0;
        let keys = loop {
            let password = secret.as_ref().map_or(&[][..], Secret::expose);
            if let Some(k) = cipher.unlock(password, head, &local) {
                break k;
            }
            attempt += 1;
            secret = match attempt {
                MAX_ATTEMPTS.. => None,
                n => ask(src, n).await,
            };
            if secret.is_none() {
                return Err(Box::new(VfsError::new(
                    ErrorKind::BadPassword,
                    "the password does not open this zip member",
                )));
            }
        };
        let used = secret
            .as_ref()
            .zip(src.options.secrets.as_ref())
            .map(|(s, source)| UsedSecret {
                source: source.clone(),
                mount: src.id.clone(),
                serial: s.serial(),
            });
        drop(secret);
        let mut raw = RangeReader::new(r, start + head.len() as u64, len)
            .await
            .map_err(io_err)?;
        let container_failed = raw.failure_flag();
        let body = match keys {
            Keys::None => Body::Plain(raw),
            Keys::ZipCrypto(k) => Body::zipcrypto(raw, k),
            Keys::Aes(k) => Body::aes(raw, k, code),
        };
        let expected = (!loc.is_ae2()).then_some(loc.crc32);
        let stream: Box<dyn AsyncReadSeek> = match codec {
            None => Box::new(StoredMember::new(body, expected)),
            Some(c) => Box::new(InflatingMember::new(body, c, member.size, expected)),
        };
        Ok(match used {
            None => stream,
            Some(used) => Box::new(EncryptedMember {
                inner: stream,
                used: Some(used),
                container_failed,
            }),
        })
    }

    fn is_encrypted(&self, data: &ZipLocator) -> bool {
        data.encryption.is_some()
    }

    fn locality(&self, data: &ZipLocator) -> Option<u64> {
        Some(data.header_offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlaps_are_found_in_any_order() {
        assert!(check_overlaps(&mut [(0, 40), (40, 30)]).is_ok());
        assert!(check_overlaps(&mut [(40, 30), (0, 41)]).is_err());
        assert!(check_overlaps(&mut [(100, 30), (100, 30)]).is_err());
        assert!(check_overlaps(&mut []).is_ok());
    }

    #[test]
    fn probe_by_magic_and_extension() {
        let z = ZipFormat;
        assert_eq!(z.probe(b"PK\x03\x04", None), Probe::Magic);
        assert_eq!(z.probe(b"PK\x05\x06", Some("x")), Probe::Magic);
        assert_eq!(z.probe(b"MZ\x90\x00", Some("setup.zip")), Probe::Extension);
        assert_eq!(z.probe(b"MZ\x90\x00", Some("setup.exe")), Probe::No);
    }

    #[test]
    fn the_room_does_not_reach_into_the_flags() {
        for flags in [0, RF_AE2, RF_ENCRYPTED, RF_DESCRIPTOR, !ROOM_MASK] {
            let mut l = ZipLocator {
                header_offset: 0,
                compressed_size: 0,
                crc32: 0,
                method: 0,
                encryption: None,
                name_crc: 0,
                room_flags: flags | ROOM_MASK,
            };
            for (set, get) in [
                (u64::MAX, u64::from(ROOM_MASK)),
                (0, 0),
                (131_070, 131_070),
                (u64::MAX, u64::from(ROOM_MASK)),
            ] {
                l.set_room(set);
                assert_eq!(l.room(), get);
                assert_eq!(l.room_flags & !ROOM_MASK, flags);
                assert_eq!(l.is_ae2(), flags & RF_AE2 != 0);
            }
        }
    }

    #[test]
    fn locator_stays_small() {
        // limits.rs budgets 32 bytes of locator per file.
        assert_eq!(std::mem::size_of::<ZipLocator>(), 32);
    }
}
