// SPDX-License-Identifier: MIT
//! RAR archives (T-6.1.5, read only): the headers, and [`RarFormat`] over
//! them. Stored members are read in place; packed ones are unpacked by an
//! installed program (`unpack`), confined by [`crate::sandbox`]. Not in the
//! registry yet: only the small archives from libarchive's tests
//! (`tests/fixtures/rar/`) have been through it.
//!
//! Two unrelated layouts share the name: that of RAR 1.5 to 4 (`v4`) and
//! that of RAR 5 and later (`v5`). Both are a chain of blocks, each a
//! header followed by its data; there is no directory, so reading the
//! table of contents walks the whole chain, skipping the data.
//!
//! The code is written from the published descriptions of the formats, not
//! from UnRAR's sources, whose licence forbids using them to write a RAR
//! archiver. What no description settles and no archive made by RAR has
//! confirmed is marked *unverified*.
//!
//! # Hostile input
//!
//! Every header is checked against its checksum, read only as far as its
//! own length, and followed by the next one strictly later in the file.
//! Headers are at most 2 MiB; members, bytes of names and the ratio of
//! declared sizes to packed ones are capped by [`ArchiveLimits`],
//! dictionaries by [`MAX_DICTIONARY`]. (The declared sizes together are the
//! index's to cap.) Data that runs past the end of the file, and any header
//! that contradicts itself, refuses the archive.

mod format;
mod run;
mod single;
mod unpack;
mod v4;
mod v5;

use std::io::{Read, Seek, SeekFrom};

use duet_types::{ErrorKind, Result, Timestamp, VfsError};
use duet_vfs::mount::BlockingSource;

use crate::index::CHARGE_STEP;
use crate::limits::{ArchiveLimits, ratio_exceeded};
pub use format::{EXTENSIONS, RarData, RarFormat};
pub use unpack::{Program, RarState, programs};

pub const MAGIC_V4: &[u8] = b"Rar!\x1a\x07\x00";
pub const MAGIC_V5: &[u8] = b"Rar!\x1a\x07\x01\x00";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    /// 1.5 to 4.x.
    V4,
    /// 5.0 and later.
    V5,
}

/// An archive's table of contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Headers {
    pub version: Version,
    /// Members may build on the data of those before them.
    pub solid: bool,
    /// It is one part of several.
    pub volume: bool,
    /// The headers from here on are encrypted: there are no `members`.
    pub locked: Option<Lock>,
    pub members: Vec<Member>,
}

/// How encrypted headers are encrypted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lock {
    /// AES-128; each header has its own salt before it. `at` is where the
    /// first one starts.
    V4 { at: u64 },
    /// AES-256; each header has its own IV before it.
    V5 {
        at: u64,
        /// The key takes 2 to the power of this many rounds.
        rounds: u8,
        salt: [u8; 16],
        /// To check a password without decrypting anything.
        check: Option<[u8; 8]>,
    },
}

/// How a member's data is encrypted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Encryption {
    /// By the ciphers of RAR 1.5 to 2, or AES-128 (RAR 3 and 4, with a
    /// salt).
    V4 { version: u8, salt: Option<[u8; 8]> },
    V5 {
        rounds: u8,
        salt: [u8; 16],
        iv: [u8; 16],
        check: Option<[u8; 8]>,
        /// The checksums are keyed with the password.
        keyed_sums: bool,
    },
    /// By something newer.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// `None` for one whose target is its data.
    Symlink(Option<Vec<u8>>),
    /// The same file as an earlier member of that name: a hard link.
    SameAs(Vec<u8>),
    /// A copy of an earlier member of that name, stored once.
    CopyOf(Vec<u8>),
    /// A pipe, device or socket.
    Special,
}

/// How a member's data is packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Not at all.
    Stored,
    Packed {
        /// It builds on the member before it.
        solid: bool,
        /// Bytes an unpacker needs to look back.
        dictionary: u64,
    },
    /// By a version of RAR this does not know.
    Unknown,
    /// With a dictionary of so many bytes, more than [`MAX_DICTIONARY`].
    TooLarge(u64),
}

/// The same as its header has it, but for whether it builds on another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packing {
    V4 {
        /// Of RAR, times ten, that is needed to unpack it.
        version: u8,
        method: u8,
        /// The dictionary's size, as three bits.
        window: u8,
    },
    V5(u32),
}

/// The largest dictionary a member may ask an unpacker for. RAR 5 can write
/// up to 4 GiB, RAR 7 more.
pub const MAX_DICTIONARY: u64 = 1 << 30;

impl Method {
    fn packed(solid: bool, dictionary: u64) -> Method {
        if dictionary > MAX_DICTIONARY {
            Method::TooLarge(dictionary)
        } else {
            Method::Packed { solid, dictionary }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// Raw bytes, or UTF-8 where the archive says which; `/` between
    /// components. Not checked in any way: that is `MemberPath`'s.
    pub name: Vec<u8>,
    pub kind: Kind,
    /// An older version of a file, kept beside the newer ones: which. The
    /// name ends in `;` and this. 0 if the archive does not say.
    pub version: Option<u64>,
    /// Where its data is, and how much.
    pub data_at: u64,
    pub packed: u64,
    /// `None` if whoever packed it did not know.
    pub size: Option<u64>,
    pub method: Method,
    pub packing: Packing,
    pub crc: Option<u32>,
    /// BLAKE2sp, instead of the CRC.
    pub blake2: Option<[u8; 32]>,
    pub encryption: Option<Encryption>,
    /// Its data begins in the part before this one, or goes on in the next.
    pub split: bool,
    /// Of RAR 4: the packer's local time, taken for UTC.
    pub modified: Option<Timestamp>,
    pub mode: Option<u32>,
}

fn refused(message: impl Into<String>) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Fatal, message.into()))
}

fn damaged(what: &str) -> Box<VfsError> {
    refused(format!("its table of contents is damaged: {what}"))
}

/// What a header points to is not there.
fn cut() -> Box<VfsError> {
    refused("its end is missing. It may be an incomplete download, or one part of a split archive")
}

/// Reads the headers of the archive of `size` bytes in `input`. Blocking,
/// at most two small reads per block, fewer where files are small.
/// `cancelled` is asked every so often. `hold` is told how many bytes the
/// members take in all, before they do, and may refuse.
pub fn read<R: Read + Seek>(
    input: &mut R,
    size: u64,
    limits: &ArchiveLimits,
    cancelled: &dyn Fn() -> Result<()>,
    hold: &mut dyn FnMut(u64) -> Result<()>,
) -> Result<Headers> {
    let mut chain = Chain {
        input,
        window: Vec::new(),
        window_at: 0,
        size,
        limits,
        cancelled,
        hold,
        held: 0,
        text: 0,
        blocks: 0,
        names: 0,
        run: (0, 0),
    };
    let mut magic = [0u8; 8];
    let have = size.min(8) as usize;
    chain.read_at(0, &mut magic[..have])?;
    if magic == *MAGIC_V5 {
        v5::read(&mut chain)
    } else if magic.starts_with(MAGIC_V4) {
        v4::read(&mut chain)
    } else if magic.starts_with(b"RE~^") {
        Err(refused(
            "it was made by RAR 1.4 or older, which Duet doesn\u{2019}t support",
        ))
    } else {
        Err(refused("it is not a RAR archive"))
    }
}

/// Bytes read at once while walking the headers: most are small and, where
/// the files are too, close together.
const WINDOW: usize = 4096;

/// The blocks of an archive, read one after another.
struct Chain<'a, R> {
    input: &'a mut R,
    /// The last [`WINDOW`] read, and where it is from.
    window: Vec<u8>,
    window_at: u64,
    size: u64,
    limits: &'a ArchiveLimits,
    cancelled: &'a dyn Fn() -> Result<()>,
    hold: &'a mut dyn FnMut(u64) -> Result<()>,
    /// What it was told last.
    held: u64,
    /// Bytes the names and link targets take.
    text: u64,
    blocks: u64,
    names: u64,
    /// The declared sizes of the packed members that build on each other,
    /// and what they take in the archive.
    run: (u64, u64),
}

impl<R: Read + Seek> Chain<'_, R> {
    /// Fills `out` from `at`, which has to be inside the file.
    fn read_at(&mut self, at: u64, out: &mut [u8]) -> Result<()> {
        if at
            .checked_add(out.len() as u64)
            .is_none_or(|end| end > self.size)
        {
            return Err(cut());
        }
        if out.len() >= WINDOW {
            return self.fill(at, out);
        }
        let held = |c: &Self| {
            let from = usize::try_from(at.checked_sub(c.window_at)?).ok()?;
            Some(from..from + out.len()).filter(|r| r.end <= c.window.len())
        };
        let range = match held(self) {
            Some(range) => range,
            None => {
                let mut window = std::mem::take(&mut self.window);
                window.resize((self.size - at).min(WINDOW as u64) as usize, 0);
                // Kept only if it was filled.
                self.fill(at, &mut window)?;
                (self.window, self.window_at) = (window, at);
                0..out.len()
            }
        };
        out.copy_from_slice(&self.window[range]);
        Ok(())
    }

    fn fill(&mut self, at: u64, out: &mut [u8]) -> Result<()> {
        self.input
            .seek(SeekFrom::Start(at))
            .and_then(|_| self.input.read_exact(out))
            .map_err(BlockingSource::io_error)
    }

    /// Counts a block, wanted or not.
    fn count(&mut self) -> Result<()> {
        self.blocks += 1;
        if self.blocks > self.limits.max_members {
            return Err(self.limits.over_members());
        }
        if self.blocks.is_multiple_of(1024) {
            (self.cancelled)()?;
        }
        Ok(())
    }

    /// Where the block after `len` bytes of data at `at` starts.
    fn skip(&self, at: u64, len: u64) -> Result<u64> {
        at.checked_add(len)
            .filter(|&end| end <= self.size)
            .ok_or_else(cut)
    }

    fn keep(&mut self, members: &mut Vec<Member>, m: Member) -> Result<()> {
        // Only where the data is the member: a hard link has the size of
        // what it leads to, and no data.
        if matches!(m.kind, Kind::File | Kind::Symlink(None))
            && m.method == Method::Stored
            && m.encryption.is_none()
            && !m.split
            && m.size.is_some_and(|s| s != m.packed)
        {
            return Err(damaged("sizes disagree"));
        }
        // A copy of an earlier file takes next to nothing in a solid
        // archive, so there it is all of them together that count.
        if matches!(m.kind, Kind::File | Kind::Symlink(None)) && m.method != Method::Stored {
            if !matches!(m.method, Method::Packed { solid: true, .. }) {
                self.run = (0, 0);
            }
            self.run.0 = self.run.0.saturating_add(m.size.unwrap_or(0));
            self.run.1 = self.run.1.saturating_add(m.packed);
            if ratio_exceeded(self.limits, self.run.0, self.run.1) {
                return Err(self.limits.over_ratio());
            }
        }
        let target = match &m.kind {
            Kind::Symlink(Some(t)) | Kind::SameAs(t) | Kind::CopyOf(t) => (t.len(), t.capacity()),
            _ => (0, 0),
        };
        self.names += (m.name.len() + target.0) as u64;
        if self.names > self.limits.max_name_bytes {
            return Err(refused(format!(
                "its names take more than {} MiB",
                self.limits.max_name_bytes >> 20
            )));
        }
        self.text += (m.name.capacity() + target.1) as u64;
        let table = |n: usize| (n * size_of::<Member>()) as u64;
        let had = members.capacity();
        if members.len() == had {
            // While it moves there are two.
            let more = had.max(64);
            (self.hold)(table(had) + table(had + more) + self.text)?;
            members.reserve_exact(more);
            self.held = table(members.capacity()) + self.text;
            (self.hold)(self.held)?;
        } else if table(had) + self.text >= self.held + CHARGE_STEP {
            self.held = table(had) + self.text;
            (self.hold)(self.held)?;
        }
        members.push(m);
        Ok(())
    }
}

const S_IFMT: u32 = 0o170_000;

/// What a Unix mode makes of a member that is not a directory by its flags.
fn kind_of(mode: Option<u32>) -> Kind {
    match mode.map_or(0, |m| m & S_IFMT) {
        0o120_000 => Kind::Symlink(None),
        0o040_000 => Kind::Dir,
        0o010_000 | 0o020_000 | 0o060_000 | 0o140_000 => Kind::Special,
        _ => Kind::File,
    }
}

/// A header's fields, never read past its end.
struct Fields<'a> {
    left: &'a [u8],
}

impl<'a> Fields<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self
            .left
            .split_at_checked(n)
            .ok_or_else(|| damaged("a header is too short"))?;
        self.left = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.bytes(N)?.try_into().expect("N bytes"))
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    /// RAR 5's numbers: seven bits a byte, lowest first, the eighth set if
    /// more follow.
    fn number(&mut self) -> Result<u64> {
        let mut n = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.u8()?;
            let bits = u64::from(b & 0x7f);
            if shift == 63 && bits > 1 {
                break;
            }
            n |= bits << shift;
            if b & 0x80 == 0 {
                return Ok(n);
            }
        }
        Err(damaged("a number is too large"))
    }

    /// A length in bytes of what is left.
    fn length(&mut self) -> Result<usize> {
        let n = self.number()?;
        usize::try_from(n)
            .ok()
            .filter(|&n| n <= self.left.len())
            .ok_or_else(|| damaged("a header is too short"))
    }
}
