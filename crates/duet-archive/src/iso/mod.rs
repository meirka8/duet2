// SPDX-License-Identifier: MIT
//! ISO 9660 disc images (T-6.1.6), with Rock Ridge or Joliet names.
//!
//! The image is a filesystem: from sector 16 on, volume descriptors name
//! the root directory, and each directory is a run of records that say
//! where a file's bytes or another directory are. Listing one reads the
//! descriptors and the directories, however large the files are; a file is
//! a range of the image.
//!
//! Of the trees an image can have, the one that says most is shown: with
//! Rock Ridge (`rock.rs`: Unix names, modes, links), else Joliet (a second
//! tree with Unicode names), else the plain one, without the `;1` after
//! its names. Files over 4 GiB, several records in a row, are read as one
//! (`Pieces`, `io.rs`). Boot records (El Torito) are not shown.
//!
//! A parser of our own rather than the `cdfs` crate, which does not read
//! files in several extents, has no limits to give it, can panic when a
//! parser fails and depends on `fuser` and `clap` (0.2.3).
//!
//! Hostile input:
//! - **loops**: a directory is read once. A second entry for it (its
//!   parent, itself, one of a million aliases) is left out;
//! - **sizes**: a directory or file that reaches past the image's end fails
//!   the open. Directories are read up to an allowance that grows with
//!   their entries (`ALLOWED`), so overlapping ones do not add up;
//! - **bombs**: many files may share the same bytes (that is how hard links
//!   are stored); what they add up to is the index's to limit;
//! - **names** with a slash, or `..` from Rock Ridge, are left out: each
//!   name is checked as one component before it is put into a path;
//! - continuation areas (`rock.rs`) are followed a fixed number of times.

mod rock;

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, Result, Timestamp, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::{BlockingSource, MountSource};

use crate::container::open_container;
use crate::format::{ArchiveFormat, ParseMode, Probe};
use crate::index::{
    ArchiveIndex, FileMember, IndexBuilder, MemberMeta, NodeId, RawKind, RawMember,
};
use crate::io::{Piece, Pieces, RangeReader};
use crate::member::{MemberPath, NameEncoding, RejectReason, decode_name};
use crate::raw::{self, fatal, le16, le32};
use crate::registry::has_extension;
use rock::{Rock, civil};

/// A logical sector: descriptors are this large, and no directory record
/// crosses from one into the next.
const SECTOR: usize = 2048;
/// The first volume descriptor's sector.
const FIRST_DESCRIPTOR: u64 = 16;
/// Volume descriptors looked at; an image has three or four.
const MAX_DESCRIPTORS: u64 = 64;
/// How a sector of a raw CD image (2352 bytes each, a `.bin`) starts.
const RAW_SYNC: &[u8] = b"\x00\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x00";

const HIDDEN_FORK: &str = "it is the hidden part of a Macintosh file";
const LOOP: &str = "its folder is in the image a second time, or contains itself";
const SLASH: &str = "its name contains a slash";
const NO_NAME: &str = "its name is \u{201c}.\u{201d} or \u{201c}..\u{201d}, or it has none";

/// The bytes that may be read of an image's directories and of the
/// continuation areas of their records: some to begin with, and then as
/// many per entry listed so far as an honest image can need. A directory
/// has at least a sector, and is an entry; the areas for a name of 255
/// bytes and a link of some thousand fit in two.
const ALLOWED: u64 = 4 << 20;
const ALLOWED_PER_ENTRY: [u64; 2] = [SECTOR as u64, 2 * SECTOR as u64];

/// Where a file of the image is.
#[derive(Debug, Clone)]
pub struct IsoData(Place);

#[derive(Debug, Clone)]
enum Place {
    At(u64),
    Pieces(Arc<[Piece]>),
    /// Listed, but its bytes are not what the file contains.
    Unreadable(&'static str),
}

/// The ISO 9660 format.
#[derive(Debug, Clone, Copy, Default)]
pub struct IsoFormat;

fn corrupt(at: u64, message: impl std::fmt::Display) -> Box<VfsError> {
    raw::corrupt("disc image", at, message)
}

/// The image, read with a little ahead: directories lie next to each other,
/// their continuation areas not far off.
struct Image<'a> {
    input: &'a mut BlockingSource,
    size: u64,
    /// The bytes last read, for directories and for continuation areas.
    recent: [(u64, Vec<u8>); 2],
    /// The bytes of each that were gone through so far, those that were read
    /// or gone through again included.
    used: [u64; 2],
}

#[derive(Clone, Copy)]
enum For {
    Directory = 0,
    Continuation = 1,
}

impl Image<'_> {
    /// How much is read when the bytes wanted follow the last ones, or soon
    /// after. Continuation areas are short and mostly between directories.
    const AHEAD: [u64; 2] = [64 * 1024, 2 * SECTOR as u64];

    /// `len` (a sector at most) bytes at `at`.
    fn read(&mut self, what: For, at: u64, len: usize) -> Result<&[u8]> {
        let (start, buf) = &mut self.recent[what as usize];
        let end = *start + buf.len() as u64;
        let wanted_end = at
            .checked_add(len as u64)
            .filter(|&e| e <= self.size)
            .ok_or_else(|| corrupt(at, "the image ends here, in a directory (is it complete?)"))?;
        if at < *start || wanted_end > end {
            let ahead = Self::AHEAD[what as usize];
            let near = !buf.is_empty() && at >= *start && at <= end + ahead;
            let n = if near { ahead } else { SECTOR as u64 };
            let n = n.max(len as u64).min(self.size - at) as usize;
            buf.clear();
            buf.resize(n, 0);
            let read = self
                .input
                .seek(SeekFrom::Start(at))
                .and_then(|_| self.input.read_exact(buf));
            if let Err(e) = read {
                buf.clear();
                return Err(BlockingSource::io_error(e));
            }
            *start = at;
            // Areas anywhere in the image: what they make it read. Of
            // directories that would count what is read ahead for the next.
            self.used[what as usize] += match what {
                For::Directory => len,
                For::Continuation => n,
            } as u64;
        } else {
            self.used[what as usize] += len as u64;
        }
        let from = (at - *start) as usize;
        Ok(&buf[from..from + len])
    }
}

/// What the volume descriptor of a tree says.
#[derive(Clone, Copy)]
struct Volume {
    block: u64,
    /// This disc's number, if it is one of a set.
    disc: Option<u16>,
    root: (u32, u32),
    joliet: bool,
}

impl Volume {
    fn read(d: &[u8], at: u64, joliet: bool) -> Result<Self> {
        let block = u64::from(le16(d, 128));
        if !matches!(block, 512 | 1024 | 2048) {
            return Err(corrupt(at, format!("a block size of {block} bytes")));
        }
        // The root's own directory record is part of the descriptor.
        let root = &d[156..190];
        let first = le32(root, 2)
            .checked_add(u32::from(root[1]))
            .ok_or_else(|| corrupt(at, "a block number is too large"))?;
        Ok(Volume {
            block,
            disc: (le16(d, 120) > 1).then(|| le16(d, 124)),
            root: (first, le32(root, 10)),
            joliet,
        })
    }
}

/// The trees an image has.
struct Volumes {
    plain: Option<Volume>,
    joliet: Option<Volume>,
    /// There is a UDF filesystem as well, or only that.
    udf: bool,
}

fn volumes(image: &mut Image<'_>) -> Result<Volumes> {
    let mut found = Volumes {
        plain: None,
        joliet: None,
        udf: false,
    };
    for i in FIRST_DESCRIPTOR..FIRST_DESCRIPTOR + MAX_DESCRIPTORS {
        let at = i * SECTOR as u64;
        if at + SECTOR as u64 > image.size {
            break;
        }
        let d = image.read(For::Directory, at, SECTOR)?;
        match &d[1..6] {
            b"CD001" => match d[0] {
                1 if found.plain.is_none() => found.plain = Some(Volume::read(d, at, false)?),
                // Joliet's three levels differ in the characters allowed.
                2 if found.joliet.is_none() && matches!(&d[88..91], b"%/@" | b"%/C" | b"%/E") => {
                    found.joliet = Some(Volume::read(d, at, true)?);
                }
                _ => {}
            },
            b"NSR02" | b"NSR03" => found.udf = true,
            b"BEA01" | b"BOOT2" | b"CDW02" | b"TEA01" => {}
            _ => break,
        }
    }
    Ok(found)
}

const UDF_ONLY: &str = "its files are in a UDF file system, which Duet can\u{2019}t read. Mount the \
     image, or use Open With, to see them";

/// A directory record, without the parts this reader has no use for.
struct Record<'a> {
    block: u32,
    size: u32,
    time: Option<Timestamp>,
    flags: u8,
    interleaved: bool,
    disc: u16,
    name: &'a [u8],
    system: &'a [u8],
}

impl<'a> Record<'a> {
    const DIRECTORY: u8 = 2;
    const ASSOCIATED: u8 = 4;
    const MORE: u8 = 0x80;

    /// The record at the start of `b`, and its length; `None` when the rest
    /// of the sector is unused.
    fn parse(b: &'a [u8]) -> Result<Option<(Self, usize)>, &'static str> {
        let len = match b.first() {
            None | Some(0) => return Ok(None),
            Some(&n) => usize::from(n),
        };
        let r = b.get(..len).ok_or("a directory record crosses a sector")?;
        if len < 34 {
            return Err("a directory record is too short");
        }
        let name_len = usize::from(r[32]);
        let name = r
            .get(33..33 + name_len)
            .ok_or("a name is longer than its directory record")?;
        // Padded to an even offset.
        let system = r.get((33 + name_len).next_multiple_of(2)..).unwrap_or(&[]);
        let time = civil(
            1900 + i64::from(r[18]),
            [r[19], r[20], r[21], r[22], r[23]].map(i64::from),
            r[24] as i8,
        );
        let record = Record {
            block: le32(r, 2)
                .checked_add(u32::from(r[1]))
                .ok_or("a block number is too large")?,
            size: le32(r, 10),
            time,
            flags: r[25],
            interleaved: r[26] != 0 || r[27] != 0,
            disc: le16(r, 28),
            name,
            system,
        };
        Ok(Some((record, len)))
    }

    /// The entry for the directory itself, or for the one above.
    fn is_dot(&self) -> bool {
        matches!(self.name, [0] | [1])
    }
}

/// A directory still to be read.
struct Folder {
    name: String,
    block: u32,
    size: u32,
}

/// A file whose records have not all been seen.
struct Partial {
    /// As the directory spells it: every record repeats it.
    raw: Vec<u8>,
    rock: Rock,
    first: (Option<Timestamp>, u8),
    pieces: Vec<Piece>,
    size: u64,
    unreadable: Option<&'static str>,
}

struct Walk<'a, 'b> {
    src: &'a MountSource,
    image: Image<'a>,
    volume: Volume,
    /// Rock Ridge: how many bytes to skip in each system area.
    rock: Option<usize>,
    out: &'b mut IndexBuilder<IsoData>,
    seen: HashSet<u32>,
    /// The path of the directory being read, with a `/` after it.
    path: String,
    /// Directories a Rock Ridge image keeps elsewhere because they are too
    /// deep for ISO 9660: found where they belong by a link to them. Those
    /// nothing leads to are shown where they are.
    moved: Vec<(String, Folder)>,
    /// What those paths and names take.
    moved_bytes: u64,
}

impl Walk<'_, '_> {
    /// Reads the whole tree. A stack of directories, so a deep one is no
    /// deep recursion; the index limits how deep.
    fn run(&mut self) -> Result<()> {
        let (block, size) = self.volume.root;
        let root = Folder {
            name: String::new(),
            block,
            size,
        };
        self.tree(root)?;
        while let Some((path, folder)) = self.moved.pop() {
            if self.seen.contains(&folder.block) {
                continue;
            }
            self.path = path;
            if self.enter(&folder.name, folder.block, None)? {
                self.tree(folder)?;
            }
        }
        Ok(())
    }

    fn tree(&mut self, top: Folder) -> Result<()> {
        // Per level: where the path was cut, and what is left to read.
        let mut stack = vec![(self.path.len(), vec![top])];
        while let Some((cut, folders)) = stack.last_mut() {
            self.path.truncate(*cut);
            let Some(folder) = folders.pop() else {
                stack.pop();
                continue;
            };
            self.src.options.cancel.check()?;
            if !folder.name.is_empty() {
                self.path.push_str(&folder.name);
                self.path.push('/');
            }
            let cut = self.path.len();
            let mut below = self.directory(&folder)?;
            below.reverse();
            stack.push((cut, below));
        }
        Ok(())
    }

    /// Adds the directory `name`; whether to read it.
    fn enter(&mut self, name: &str, block: u32, meta: Option<MemberMeta>) -> Result<bool> {
        let path = format!("{}{name}", self.path);
        if !self.seen.insert(block) {
            self.out
                .reject(path.as_bytes(), RejectReason::Other(LOOP))?;
            return Ok(false);
        }
        let ok =
            MemberPath::parse(path.as_bytes(), self.out.name_options(), self.out.limits()).is_ok();
        self.out.add(RawMember {
            name: path.as_bytes(),
            kind: RawKind::Dir,
            meta: meta.unwrap_or_default(),
        })?;
        Ok(ok)
    }

    /// Whether the directories and continuation areas read so far go with the
    /// entries they had.
    fn check_used(&self) -> Result<()> {
        let entries = self.out.member_count();
        for (used, per_entry) in self.image.used.into_iter().zip(ALLOWED_PER_ENTRY) {
            if used > ALLOWED + per_entry * entries {
                return Err(fatal(
                    "its directories take far more room than what is in them: they overlap, \
                     or it is damaged",
                ));
            }
        }
        Ok(())
    }

    /// Lists one directory; returns the ones in it.
    fn directory(&mut self, folder: &Folder) -> Result<Vec<Folder>> {
        let start = u64::from(folder.block) * self.volume.block;
        let size = u64::from(folder.size);
        let mut below = Vec::new();
        let mut partial: Option<Partial> = None;
        let mut done = 0;
        while done < size {
            let n = (size - done).min(SECTOR as u64) as usize;
            let mut sector = [0u8; SECTOR];
            let at = start + done;
            sector[..n].copy_from_slice(self.image.read(For::Directory, at, n)?);
            self.check_used()?;
            if done.is_multiple_of(1 << 20) {
                self.src.options.cancel.check()?;
            }
            let mut p = 0;
            while let Some((r, len)) =
                Record::parse(&sector[p..n]).map_err(|e| corrupt(at + p as u64, e))?
            {
                if !r.is_dot() {
                    self.record(at + p as u64, &r, &mut partial, &mut below)?;
                }
                p += len;
            }
            done += n as u64;
        }
        if partial.is_some() {
            return Err(corrupt(start, "a file\u{2019}s last part is missing"));
        }
        Ok(below)
    }

    fn record(
        &mut self,
        at: u64,
        r: &Record<'_>,
        partial: &mut Option<Partial>,
        below: &mut Vec<Folder>,
    ) -> Result<()> {
        if r.flags & Record::ASSOCIATED != 0 {
            return self.out.reject(r.name, RejectReason::Other(HIDDEN_FORK));
        }
        if let Some(p) = partial.as_ref()
            && (p.raw != r.name || r.flags & Record::DIRECTORY != 0)
        {
            return Err(corrupt(at, "a file\u{2019}s last part is missing"));
        }
        // Rock Ridge describes a file in its first record.
        let rock = match self.rock {
            Some(skip) if partial.is_none() => {
                let area = r.system.get(skip..).unwrap_or(&[]);
                let rock = rock::read(&mut self.image, self.volume.block, area)?;
                // One entry's areas are few: soon enough.
                self.check_used()?;
                rock
            }
            _ => Rock::default(),
        };
        if r.flags & Record::DIRECTORY != 0 || rock.child.is_some() {
            return self.folder(r, rock, below);
        }
        let first = (r.time, r.flags);
        let p = partial.get_or_insert_with(|| Partial {
            raw: r.name.to_vec(),
            rock,
            first,
            pieces: Vec::new(),
            size: 0,
            unreadable: None,
        });
        if r.interleaved {
            p.unreadable = Some("it is stored interleaved with other data, as on a video disc");
        }
        if self.volume.disc.is_some_and(|d| d != r.disc) {
            p.unreadable = Some("it is on another disc of the set");
        } else if r.size > 0 && p.rock.link.is_none() {
            let offset = u64::from(r.block) * self.volume.block;
            let len = u64::from(r.size);
            if offset + len > self.image.size {
                return Err(corrupt(
                    at,
                    format!(
                        "a file of {len} bytes at {offset} reaches past the image\u{2019}s end \
                         (is it complete?)"
                    ),
                ));
            }
            match p.pieces.last_mut() {
                Some(last) if last.offset + last.len == offset => last.len += len,
                _ => p.pieces.push(Piece {
                    start: p.size,
                    offset,
                    len,
                }),
            }
        }
        p.size += u64::from(r.size);
        if r.flags & Record::MORE != 0 {
            // Each is an entry of the directory, whether it is a file or not.
            return self.out.count_member();
        }
        match partial.take() {
            Some(p) => self.file(p),
            None => Ok(()),
        }
    }

    /// A name as one component of a path; `None` when it was left out.
    fn name(&mut self, raw: &[u8], rock: &Rock) -> Result<Option<String>> {
        let name = match &rock.name {
            Some(n) => decode_name(n, NameEncoding::Utf8OrCp437),
            None if self.volume.joliet => {
                let units = raw
                    .chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]));
                char::decode_utf16(units)
                    .collect::<Result<String, _>>()
                    .map_err(|_| RejectReason::InvalidEncoding)
                    .map(|n| plain_name(&n).to_owned())
            }
            None => decode_name(raw, NameEncoding::Utf8OrCp437).map(|n| plain_name(&n).to_owned()),
        };
        let reason = match name {
            Ok(n) if n.contains('/') => RejectReason::Other(SLASH),
            Ok(n) if matches!(n.as_str(), "" | "." | "..") => RejectReason::Other(NO_NAME),
            Ok(n) => return Ok(Some(n)),
            Err(reason) => reason,
        };
        let shown = rock.name.as_deref().unwrap_or(raw);
        let shown = [self.path.as_bytes(), shown].concat();
        self.out.reject(&shown, reason)?;
        Ok(None)
    }

    fn folder(&mut self, r: &Record<'_>, rock: Rock, below: &mut Vec<Folder>) -> Result<()> {
        let Some(name) = self.name(r.name, &rock)? else {
            return Ok(());
        };
        let (block, size) = match rock.child {
            Some(block) => {
                // The entry is a file's; how long the directory is, its own
                // first record says.
                let at = u64::from(block) * self.volume.block;
                let own = self.image.read(For::Continuation, at, 34)?;
                if own[0] < 34 || own[32..34] != [1, 0] {
                    return Err(corrupt(at, "a directory was expected here"));
                }
                (block, le32(own, 10))
            }
            None => (r.block, r.size),
        };
        let folder = Folder { name, block, size };
        if rock.moved {
            self.out.count_member()?;
            self.moved_bytes += (self.path.len() + folder.name.len()) as u64;
            if self.moved_bytes > self.out.limits().max_name_bytes {
                return Err(corrupt(0, "too many directories out of their place"));
            }
            self.moved.push((self.path.clone(), folder));
            return Ok(());
        }
        let meta = rock.meta(r.time);
        if self.enter(&folder.name, block, Some(meta))? {
            below.push(folder);
        }
        Ok(())
    }

    fn file(&mut self, p: Partial) -> Result<()> {
        let Some(name) = self.name(&p.raw, &p.rock)? else {
            return Ok(());
        };
        let meta = p.rock.meta(p.first.0);
        let path = format!("{}{name}", self.path);
        let kind = if let Some(target) = p.rock.link {
            RawKind::Symlink { target }
        } else if let Some(kind) = p.rock.special {
            RawKind::Special(kind)
        } else {
            let place = match (&p.pieces[..], p.rock.unpacked, p.unreadable) {
                (_, _, Some(why)) => Place::Unreadable(why),
                (_, Some(_), None) => Place::Unreadable(
                    "it is stored compressed (zisofs), which Duet can\u{2019}t read",
                ),
                ([], None, None) => Place::At(0),
                ([one], None, None) => Place::At(one.offset),
                (_, None, None) => Place::Pieces(p.pieces.into()),
            };
            RawKind::File {
                size: p.rock.unpacked.unwrap_or(p.size),
                compressed: p.rock.unpacked.map(|_| p.size),
                data: IsoData(place),
            }
        };
        self.out.add(RawMember {
            name: path.as_bytes(),
            kind,
            meta,
        })
    }
}

/// An ISO 9660 name without its version (`;1`) and the dot that is there
/// even without an extension (`README.;1`).
fn plain_name(name: &str) -> &str {
    let name = match name.rsplit_once(';') {
        Some((n, v)) if v.bytes().all(|b| b.is_ascii_digit()) => n,
        _ => name,
    };
    match name.strip_suffix('.') {
        Some(n) if !n.is_empty() && !n.ends_with('.') => n,
        _ => name,
    }
}

/// How a disc with a UDF file system greets a reader that knows only ISO
/// 9660: no files, or the one that explains (Windows installation discs).
fn says_nothing(out: &IndexBuilder<IsoData>) -> bool {
    match out.top_names().take(2).collect::<Vec<_>>()[..] {
        [] => true,
        [only] => only.eq_ignore_ascii_case("readme.txt"),
        _ => false,
    }
}

#[async_trait]
impl ArchiveFormat for IsoFormat {
    type Locator = IsoData;
    type MountState = ();

    fn scheme(&self) -> &'static str {
        "iso"
    }

    fn describe(&self) -> &'static str {
        "disc image"
    }

    fn is_encrypted(&self, _data: &IsoData) -> bool {
        false
    }

    fn probe_len(&self) -> usize {
        FIRST_DESCRIPTOR as usize * SECTOR + 6
    }

    fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe {
        // UDF without ISO 9660 is not read, but told apart from no image.
        match head.get(self.probe_len() - 5..self.probe_len()) {
            Some(b"CD001" | b"BEA01") => Probe::Magic,
            _ if has_extension(file_name, &["iso"]) => Probe::Extension,
            _ => Probe::No,
        }
    }

    fn parse_mode(&self) -> ParseMode {
        ParseMode::Blocking
    }

    fn parse_blocking(
        &self,
        src: &MountSource,
        input: &mut BlockingSource,
        out: &mut IndexBuilder<IsoData>,
    ) -> Result<()> {
        let mut image = Image {
            input,
            size: src.size,
            recent: Default::default(),
            used: [0; 2],
        };
        let found = volumes(&mut image)?;
        let Some(plain) = found.plain else {
            if found.udf {
                return Err(fatal(UDF_ONLY));
            }
            let n = RAW_SYNC.len();
            if src.size > n as u64 && image.read(For::Directory, 0, n)? == RAW_SYNC {
                return Err(fatal(
                    "it is a raw copy of a CD (2352-byte sectors), which Duet can\u{2019}t read",
                ));
            }
            return Err(fatal("it has no ISO 9660 file system"));
        };
        let rock = rock::skip(&mut image, &plain)?;
        let volume = match (rock, found.joliet) {
            (None, Some(joliet)) => joliet,
            _ => plain,
        };
        let mut walk = Walk {
            src,
            image,
            seen: HashSet::from([volume.root.0]),
            volume,
            rock,
            out,
            path: String::new(),
            moved: Vec::new(),
            moved_bytes: 0,
        };
        walk.run()?;
        if found.udf && says_nothing(out) {
            return Err(fatal(UDF_ONLY));
        }
        Ok(())
    }

    fn locator_bytes(&self, index: &ArchiveIndex<IsoData>) -> u64 {
        (0..index.node_count() as NodeId)
            .filter_map(|id| index.file(id))
            .map(|f| match &f.data.0 {
                Place::Pieces(p) => size_of_val(&p[..]) as u64,
                _ => 0,
            })
            .sum()
    }

    fn member_caps(&self, parent: Caps) -> Caps {
        parent & (Caps::RANDOM_READ | Caps::CHEAP_SEEK)
    }

    async fn open_member(
        &self,
        src: &MountSource,
        _state: &(),
        member: FileMember<'_, IsoData>,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        let io = |e| Box::new(VfsError::from_io(e));
        match &member.data.0 {
            Place::At(offset) => {
                let container = open_container(src).await?;
                let r = RangeReader::new(container, *offset, member.size).await;
                Ok(Box::new(r.map_err(io)?))
            }
            Place::Pieces(pieces) => {
                let container = open_container(src).await?;
                let r = Pieces::new(container, pieces.clone()).await;
                Ok(Box::new(r.map_err(io)?))
            }
            Place::Unreadable(why) => Err(Box::new(VfsError::new(ErrorKind::Fatal, *why))),
        }
    }

    fn locality(&self, data: &IsoData) -> Option<u64> {
        match &data.0 {
            Place::At(offset) => Some(*offset),
            Place::Pieces(p) => p.first().map(|p| p.offset),
            Place::Unreadable(_) => None,
        }
    }
}
