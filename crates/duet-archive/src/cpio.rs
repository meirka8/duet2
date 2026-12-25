// SPDX-License-Identifier: MIT
//! The cpio stream inside an RPM package: the `newc` format, and RPM's
//! *stripped* form of it, in packages of format 6 and older ones with files
//! over 4 GiB, whose entries only name a file of the package's header
//! (`rpm.rs`).
//!
//! Hard links: every name is an entry of its own, and only the last one
//! carries the data. The others are held back until it comes.
//!
//! Hostile input: numbers that are none, names over the limit, a stream
//! that ends inside an entry and one that expands like a bomb fail the
//! open; names held back count towards `max_name_bytes`. So do a file the
//! header lists and the stream lacks, and links of which none has the data
//! the header says there is.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use duet_types::{EntryKind, Result, Timestamp, VfsError};
use duet_vfs::mount::{BlockingSource, CancelToken, Cancelled};

use crate::index::{IndexBuilder, MemberMeta, RawKind, RawMember};
use crate::limits::{ArchiveLimits, ratio_exceeded};
use crate::member::{RejectReason, display_raw};
use crate::raw;
use crate::solid::budget::NoMemory;
use crate::tar::{SeekShared, TarData, TarInput};

/// A file as a package's header describes it.
#[derive(Debug, Default)]
pub(crate) struct Listed {
    pub name: Vec<u8>,
    pub size: u64,
    pub mode: u32,
    pub mtime: i64,
    /// Which files are links of each other; `None` for one of its own.
    pub inode: Option<(u32, u32)>,
    /// Another file of the package has this one's data.
    pub data_elsewhere: bool,
    /// Not in the payload.
    pub ghost: bool,
}

/// The most bytes a name may have; what is left out for its length is
/// decided when it is decoded.
pub(crate) fn longest_name(limits: &ArchiveLimits) -> usize {
    4 * limits.max_path_len
}

/// A name as both the stream and the header can have it: `./usr`, `/usr`;
/// `.`, `./` and `/` for the root.
fn bare(name: &[u8]) -> &[u8] {
    if name == b"." {
        return b"";
    }
    let name = name
        .strip_prefix(b".")
        .filter(|n| n.starts_with(b"/"))
        .unwrap_or(name);
    name.strip_prefix(b"/").unwrap_or(name)
}

struct Entry {
    name: Vec<u8>,
    size: u64,
    mode: u32,
    mtime: i64,
    owner: Option<(u32, u32)>,
    /// Device and inode, if it has several names.
    inode: Option<(u64, u32)>,
    /// Its place in the header's list.
    listed: Option<usize>,
}

pub(crate) struct Walk<'a> {
    pub input: &'a mut dyn TarInput,
    pub out: &'a mut IndexBuilder<TarData>,
    pub seek: Arc<SeekShared>,
    /// The stream's size if it is not compressed, and as it is stored.
    pub plain: Option<u64>,
    pub stored: u64,
    pub cancel: &'a CancelToken,
    /// The files of the package's header, which are all the entries of a
    /// stripped stream say. Empty if it has no such list.
    pub listed: &'a [Listed],
    /// The memory charged for that ([`IndexBuilder::hold`]).
    pub held: u64,
    pub pos: u64,
}

/// The names of one file, and where its data is once that is known.
#[derive(Default)]
struct Links {
    /// Name, size in the header, the rest.
    waiting: Vec<(Vec<u8>, u64, MemberMeta)>,
    data: Option<(u64, TarData)>,
}

/// What a name that waits takes besides its bytes, and a file with links.
const WAITING: u64 = size_of::<(Vec<u8>, u64, MemberMeta)>() as u64 * 3 / 2 + 16;
const LINKS: u64 = size_of::<((u64, u32), Links)>() as u64 * 2;
/// They are charged in steps of this many bytes.
const CHARGE_STEP: u64 = 1 << 20;

const HEADER: usize = 110;
const TRAILER: &[u8] = b"TRAILER!!!";

fn corrupt(at: u64, why: impl std::fmt::Display) -> Box<VfsError> {
    raw::corrupt("cpio stream", at, why)
}

fn io_fatal(at: u64, e: io::Error) -> Box<VfsError> {
    if e.get_ref().is_some_and(|e| e.is::<Cancelled>()) {
        return BlockingSource::io_error(e);
    }
    if NoMemory::is(&e) {
        return Box::new(VfsError::from_io(e));
    }
    corrupt(at, e)
}

impl Walk<'_> {
    fn failed(&self, e: io::Error) -> Box<VfsError> {
        io_fatal(self.pos, e)
    }

    /// Fills `buf`.
    fn read(&mut self, buf: &mut [u8]) -> Result<()> {
        let got = self.input.read_full(buf).map_err(|e| self.failed(e))?;
        if got < buf.len() {
            return Err(corrupt(self.pos, "it ends here, inside an entry"));
        }
        self.pos += got as u64;
        Ok(())
    }

    /// Skips up to `n` bytes; returns how many there were.
    fn skip(&mut self, n: u64) -> Result<u64> {
        let mut left = n;
        while left > 0 {
            self.cancel.check()?;
            let step = left.min(64 << 20);
            let got = self.input.skip(step).map_err(|e| self.failed(e))?;
            self.pos += got;
            left -= got;
            self.check_ratio()?;
            if got < step {
                break;
            }
        }
        Ok(n - left)
    }

    /// To the next multiple of four. The stream may end before it.
    fn align(&mut self) -> Result<()> {
        self.skip(self.pos.next_multiple_of(4) - self.pos).map(drop)
    }

    fn check_ratio(&self) -> Result<()> {
        let read = self.input.compressed_pos().unwrap_or(self.stored);
        if self.plain.is_none()
            && ratio_exceeded(self.out.limits(), self.pos, read.min(self.stored))
        {
            return Err(self.out.limits().over_ratio());
        }
        Ok(())
    }

    /// Reads every entry, and a compressed stream to its end.
    pub fn run(&mut self) -> Result<()> {
        let mut files: HashMap<(u64, u32), Links> = HashMap::new();
        let mut by_name: HashMap<&[u8], usize> = HashMap::new();
        let mut missing: Vec<bool> = self.listed.iter().map(|f| !f.ghost).collect();
        // Files a stripped stream already had.
        let mut seen = vec![false; self.listed.len()];
        for (i, f) in self.listed.iter().enumerate() {
            if let Some(same) = by_name.insert(bare(&f.name), i) {
                missing[same] = false;
            }
        }
        // Names without data so far.
        let (mut waiting, mut waiting_bytes) = (0u64, 0u64);
        let mut charged = self.held;
        while let Some(e) = self.entry()? {
            let at = self.pos;
            // A few bytes can name a file with a long name: once is enough.
            if let Some(i) = e.listed
                && std::mem::replace(&mut seen[i], true)
            {
                return Err(corrupt(at, "the same file comes twice"));
            }
            let listed = e.listed.or_else(|| by_name.get(bare(&e.name)).copied());
            if let Some(i) = listed {
                missing[i] = false;
            }
            let meta = MemberMeta {
                modified: Some(Timestamp::new(e.mtime, 0)),
                mode: Some(e.mode),
                uid: e.owner.map(|o| o.0),
                gid: e.owner.map(|o| o.1),
            };
            let kind = match e.mode & 0o170_000 {
                0o040_000 => RawKind::Dir,
                0o120_000 => {
                    if e.size > self.out.limits().max_path_len as u64 {
                        self.out.reject(&e.name, RejectReason::BadLinkTarget)?;
                        self.finish_entry(e.size)?;
                        continue;
                    }
                    let mut target = vec![0; e.size as usize];
                    self.read(&mut target)?;
                    self.align()?;
                    self.add(&e.name, RawKind::Symlink { target }, meta)?;
                    continue;
                }
                0o010_000 => RawKind::Special(EntryKind::Fifo),
                0o020_000 => RawKind::Special(EntryKind::CharDevice),
                0o060_000 => RawKind::Special(EntryKind::BlockDevice),
                0o140_000 => RawKind::Special(EntryKind::Socket),
                _ => {
                    let data = TarData {
                        offset: at,
                        sparse: None,
                        seek: self.seek.clone(),
                    };
                    let Some(inode) = e.inode else {
                        self.file(&e.name, e.size, data, meta)?;
                        self.finish_entry(e.size)?;
                        continue;
                    };
                    let all = files.len() as u64 + 1;
                    let need = self.held + waiting_bytes + waiting * WAITING + all * LINKS;
                    if need >= charged + CHARGE_STEP {
                        self.out.hold(need)?;
                        charged = need;
                    }
                    let links = files.entry(inode).or_default();
                    if e.size > 0 {
                        links.data = Some((e.size, data));
                    }
                    if let Some((size, data)) = links.data.clone() {
                        for (name, _, meta) in std::mem::take(&mut links.waiting) {
                            waiting -= 1;
                            waiting_bytes -= name.len() as u64;
                            self.file(&name, size, data.clone(), meta)?;
                        }
                        self.file(&e.name, size, data, meta)?;
                    } else {
                        waiting += 1;
                        waiting_bytes += e.name.len() as u64;
                        // They are counted when they are added.
                        if waiting > self.out.limits().max_members {
                            return Err(self.out.limits().over_members());
                        }
                        if waiting_bytes > self.out.limits().max_name_bytes {
                            return Err(corrupt(at, "too many links without a file"));
                        }
                        let size = listed.map_or(0, |i| self.listed[i].size);
                        if links.waiting.is_empty() {
                            // A first push makes room for four.
                            links.waiting.reserve_exact(1);
                        }
                        links.waiting.push((e.name, size, meta));
                    }
                    self.finish_entry(e.size)?;
                    continue;
                }
            };
            self.add(&e.name, kind, meta)?;
            self.finish_entry(e.size)?;
        }
        if let Some(i) = missing.iter().position(|&m| m) {
            return Err(self.lacks(&self.listed[i].name));
        }
        // Names whose data never came are of empty files.
        for links in files.into_values() {
            for (name, size, meta) in links.waiting {
                if size > 0 {
                    return Err(self.lacks(&name));
                }
                let data = TarData {
                    offset: 0,
                    sparse: None,
                    seek: self.seek.clone(),
                };
                self.file(&name, 0, data, meta)?;
            }
        }
        while self.plain.is_none() && self.skip(64 << 20)? > 0 {}
        Ok(())
    }

    fn lacks(&self, name: &[u8]) -> Box<VfsError> {
        let name = display_raw(name);
        corrupt(self.pos, format!("\u{201c}{name}\u{201d} is missing"))
    }

    fn add(&mut self, name: &[u8], kind: RawKind<TarData>, meta: MemberMeta) -> Result<()> {
        self.out.add(RawMember { name, kind, meta })
    }

    fn file(&mut self, name: &[u8], size: u64, data: TarData, meta: MemberMeta) -> Result<()> {
        let kind = RawKind::File {
            size,
            compressed: None,
            data,
        };
        self.out.add(RawMember { name, kind, meta })
    }

    fn finish_entry(&mut self, size: u64) -> Result<()> {
        if self.skip(size)? < size {
            return Err(corrupt(self.pos, "it ends here, inside a file"));
        }
        self.align()
    }

    /// The next entry's header; `None` for the last.
    fn entry(&mut self) -> Result<Option<Entry>> {
        self.cancel.check()?;
        self.check_ratio()?;
        let at = self.pos;
        let mut h = [0u8; HEADER];
        self.read(&mut h[..6])?;
        match &h[..6] {
            // With and without a checksum, which RPM never writes.
            b"070701" | b"070702" => {}
            b"07070X" => return self.stripped(at).map(Some),
            _ => return Err(corrupt(at, "an entry was expected here")),
        }
        self.read(&mut h[6..])?;
        let field = |i: usize| hex(&h[6 + 8 * i..14 + 8 * i]).ok_or_else(|| bad_number(at));
        let name_len = u64::from(field(11)?);
        if name_len == 0 || name_len > longest_name(self.out.limits()) as u64 + 1 {
            return Err(corrupt(at, format!("a name of {name_len} bytes")));
        }
        let mut name = vec![0; name_len as usize];
        self.read(&mut name)?;
        self.align()?;
        if name.pop() != Some(0) {
            return Err(corrupt(at, "a name without an end"));
        }
        if name == TRAILER {
            return Ok(None);
        }
        let device = u64::from(field(7)?) << 32 | u64::from(field(8)?);
        Ok(Some(Entry {
            name,
            size: u64::from(field(6)?),
            mode: field(1)?,
            mtime: i64::from(field(5)?),
            owner: Some((field(2)?, field(3)?)),
            inode: (field(4)? > 1).then_some((device, field(0)?)),
            listed: None,
        }))
    }

    fn stripped(&mut self, at: u64) -> Result<Entry> {
        let mut index = [0u8; 8];
        self.read(&mut index)?;
        self.align()?;
        let index = hex(&index).ok_or_else(|| bad_number(at))? as usize;
        let f = self
            .listed
            .get(index)
            .ok_or_else(|| corrupt(at, "an entry for a file the package does not list"))?;
        Ok(Entry {
            name: f.name.clone(),
            size: if f.data_elsewhere { 0 } else { f.size },
            mode: f.mode,
            mtime: f.mtime,
            owner: None,
            inode: f.inode.map(|(dev, ino)| (u64::from(dev), ino)),
            listed: Some(index),
        })
    }
}

fn bad_number(at: u64) -> Box<VfsError> {
    corrupt(at, "a malformed number")
}

fn hex(digits: &[u8]) -> Option<u32> {
    digits
        .iter()
        .try_fold(0u32, |n, &c| Some(n << 4 | (c as char).to_digit(16)?))
}

#[cfg(test)]
mod tests {
    use duet_types::ErrorKind;

    use super::*;

    #[test]
    fn a_lack_of_memory_keeps_its_kind() {
        let none = NoMemory("close one".into());
        let e = io_fatal(7, io::Error::new(io::ErrorKind::OutOfMemory, none));
        assert_eq!((e.kind(), e.message()), (ErrorKind::Memory, "close one"));
        let e = io_fatal(7, io::Error::new(io::ErrorKind::InvalidData, "bad"));
        assert_eq!(e.kind(), ErrorKind::Fatal);
    }
}
