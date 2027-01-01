// SPDX-License-Identifier: MIT
//! RAR archives as a format: the index over the headers, and the way to
//! each member's data. Not in the registry yet.
//!
//! In a solid archive only packed members build on each other; a stored one
//! is read in place there too. What cannot be read yet is listed, and says
//! why when it is opened.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use duet_types::{Caps, EntryKind, Result, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::{BlockingSource, MountSource};

use super::run::{Order, Part, What};
use super::single::Single;
use super::unpack::{
    DECODER_MEMORY, FORGET, How, Packed, Program, RarState, installed, is_local, may_copy, programs,
};
use super::{Headers, Kind, MAGIC_V4, MAGIC_V5, Member, Method, Packing, S_IFMT, Version, refused};
use crate::container::open_container;
use crate::format::{ArchiveFormat, ParseMode, Probe};
use crate::index::{ArchiveIndex, FileMember, IndexBuilder, MemberMeta, RawKind, RawMember};
use crate::io::RangeReader;
use crate::links::Links;
use crate::member::{NameEncoding, NameOptions, RejectReason};
use crate::registry::has_extension;
use crate::sandbox::Limits;
use crate::solid::budget::CHARGE_WAIT;
use crate::solid::spill::{MemberSpills, SpillConfig};
use crate::solid::stream::MemberStream;
use crate::sum::{Check, Sums};
use crate::zip::crypto::Body;
use crate::zip::stream::StoredMember;

/// File name extensions of the format.
pub const EXTENSIONS: &[&str] = &["rar"];

/// The RAR format, versions 1.5 and later.
#[derive(Debug, Clone)]
pub struct RarFormat {
    /// The caps of the mount's spill files (there is no tail ring).
    pub spill: SpillConfig,
    /// Memory the programs of one mount may take at once.
    pub decoder_memory: u64,
    /// How long a read waits for that memory, or for a program to be
    /// allowed to run, while no other gets on.
    pub patience: Duration,
    /// How long a program may print nothing.
    pub silence: Duration,
    /// How long trouble that may pass is remembered, so that not every file
    /// of an archive runs into it.
    pub forget: Duration,
    /// What unpacks, best first.
    pub programs: Vec<Program>,
    /// For tests: stored members go through a program as well. No archive
    /// put together by hand has others that a real one could unpack.
    #[doc(hidden)]
    pub stored_too: bool,
}

impl Default for RarFormat {
    fn default() -> Self {
        RarFormat {
            spill: SpillConfig {
                tail: 0,
                // Even a small file can cost a pass over a large archive.
                min_member: 1,
                ..SpillConfig::DEFAULT
            },
            decoder_memory: DECODER_MEMORY,
            patience: CHARGE_WAIT,
            silence: Limits::default().silence,
            forget: FORGET,
            programs: programs(),
            stored_too: false,
        }
    }
}

/// Where a RAR member is, and how it can be read there.
#[derive(Debug, Clone)]
pub struct RarData {
    at: u64,
    packed: u64,
    packing: Packing,
    sums: Sums,
    /// It has no data, and no checksum but that of none.
    empty: bool,
    state: State,
    /// All that has data, where members build on each other.
    order: Option<Arc<Order>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Stored,
    /// With a dictionary of so many bytes.
    Packed(u64),
    /// Packed, without a checksum of any kind: nobody could tell whether
    /// what an unpacking program gives is right.
    Unchecked,
    /// By an unknown version of RAR.
    Unknown,
    /// With a dictionary that takes too much memory.
    TooLarge,
    Encrypted,
}

/// The BLAKE2sp of no bytes.
const BLAKE2_OF_NOTHING: [u8; 32] = [
    0xdd, 0x0e, 0x89, 0x17, 0x76, 0x93, 0x3f, 0x43, 0xc7, 0xd0, 0x32, 0xb0, 0x8a, 0x91, 0x7e, 0x25,
    0x74, 0x1f, 0x8a, 0xa9, 0xa1, 0x2c, 0x12, 0xe1, 0xca, 0xc8, 0x80, 0x15, 0x00, 0xf2, 0xca, 0x4f,
];

/// A file so far, for later members that are the same one.
#[derive(Debug, Clone)]
struct Earlier {
    size: u64,
    data: RarData,
}

impl RarData {
    fn of(m: &Member, order: Option<&Arc<Order>>) -> RarData {
        RarData {
            at: m.data_at,
            packed: m.packed,
            packing: m.packing,
            sums: sums(m),
            empty: m.packed == 0
                && m.crc.unwrap_or(0) == 0
                && m.blake2.is_none_or(|b| b == BLAKE2_OF_NOTHING),
            state: State::of(m),
            order: order.cloned(),
        }
    }
}

fn sums(m: &Member) -> Sums {
    Sums {
        crc: m.crc,
        blake2: m.blake2.map(Arc::new),
    }
}

/// Bytes a [`Sums`] takes besides itself.
fn beside(s: &Sums) -> u64 {
    // With the two counters.
    if s.blake2.is_some() { 48 } else { 0 }
}

/// What a program prints of an archive in which members build on each other;
/// `None` for others. `hold` is told how much memory it takes, before.
fn order(headers: &Headers, hold: &mut dyn FnMut(u64) -> Result<()>) -> Result<Option<Order>> {
    let solid = |m: &Member| matches!(m.method, Method::Packed { solid: true, .. });
    if !headers.solid && !headers.members.iter().any(solid) {
        return Ok(None);
    }
    // Whether a program has anything to print: a special file's data (of no
    // use) too. For a hard link none does, whatever size it says it has; for
    // a copy 7-Zip does, but not if it says 0.
    let has_data = |m: &&Member| {
        !matches!(m.kind, Kind::Dir | Kind::Symlink(Some(_)) | Kind::SameAs(_))
            && m.size.is_none_or(|n| n > 0)
    };
    let with_data = || headers.members.iter().filter(has_data);
    let n = with_data().count();
    let blake2s = with_data().filter(|m| m.blake2.is_some()).count();
    hold((n * size_of::<Part>() + blake2s * 48) as u64)?;
    let mut order = Order {
        parts: Vec::with_capacity(n),
        old: headers.version == Version::V4,
        ..Order::default()
    };
    for m in with_data() {
        if matches!(m.kind, Kind::CopyOf(_)) {
            // With a password the checksum may be keyed.
            let checked = (m.crc.is_some() || m.blake2.is_some()) && m.encryption.is_none();
            match m.size.filter(|_| checked) {
                Some(size) => order.parts.push(Part {
                    at: m.data_at,
                    size,
                    sums: sums(m),
                    what: What::Copy,
                }),
                None => order.vague_copies = true,
            }
            continue;
        }
        let trouble = match (State::of(m), m.size) {
            (State::Encrypted, _) => Some("encrypted"),
            (State::Unknown, _) => Some("packed by a version of RAR that Duet doesn\u{2019}t know"),
            (State::TooLarge, _) => Some("packed in a way that takes more than 1 GiB of memory"),
            // A stored one is as long as its data.
            (State::Stored, None) => None,
            (_, None) => Some("of unknown size"),
            (State::Packed(d), _) => {
                order.dictionary = order.dictionary.max(d);
                None
            }
            (State::Stored | State::Unchecked, _) => None,
        };
        order.trouble = order.trouble.or(trouble);
        order.parts.push(Part {
            at: m.data_at,
            size: m.size.unwrap_or(m.packed),
            sums: sums(m),
            what: if m.kind == Kind::Symlink(None) {
                What::Link
            } else {
                What::File
            },
        });
    }
    Ok(Some(order))
}

impl State {
    fn of(m: &Member) -> State {
        if m.encryption.is_some() {
            return State::Encrypted;
        }
        match m.method {
            Method::Stored => State::Stored,
            Method::Packed { .. } if m.crc.is_none() && m.blake2.is_none() => State::Unchecked,
            Method::Packed { dictionary, .. } => State::Packed(dictionary),
            Method::Unknown => State::Unknown,
            Method::TooLarge(_) => State::TooLarge,
        }
    }
}

/// Whether what `m` says about itself cannot be true of the file that it is
/// said to be another name of.
///
/// A size or checksum of 0 counts as not given: such a member has no data of
/// its own. (Seen in one archive only, RAR 5 from libarchive's tests: the
/// file's size and a CRC-32 of 0. No description says what RAR writes
/// there.)
fn contradicts(m: &Member, file: &Earlier) -> bool {
    let differs = |said: u64, is: u64| said != 0 && said != is;
    // With a password they may be keyed.
    let comparable = m.encryption.is_none() && file.data.state != State::Encrypted;
    let crcs = m.crc.zip(file.data.sums.crc);
    let blake2s = m.blake2.zip(file.data.sums.blake2.as_deref().copied());
    m.size.is_some_and(|said| differs(said, file.size))
        || comparable
            && (crcs.is_some_and(|(said, is)| differs(said.into(), is.into()))
                || blake2s.is_some_and(|(said, is)| said != [0; 32] && said != is))
}

fn special(mode: Option<u32>) -> Option<EntryKind> {
    match mode? & S_IFMT {
        0o010_000 => Some(EntryKind::Fifo),
        0o020_000 => Some(EntryKind::CharDevice),
        0o060_000 => Some(EntryKind::BlockDevice),
        0o140_000 => Some(EntryKind::Socket),
        _ => None,
    }
}

/// A link's target that is the member's data; empty (which the index
/// refuses) if it cannot be read, or is not what the checksum says.
fn target<R: Read + Seek>(input: &mut R, m: &Member, max_len: usize) -> Result<Vec<u8>> {
    if State::of(m) != State::Stored || m.packed > max_len as u64 {
        return Ok(Vec::new());
    }
    let mut target = vec![0; m.packed as usize];
    input
        .seek(SeekFrom::Start(m.data_at))
        .and_then(|_| input.read_exact(&mut target))
        .map_err(BlockingSource::io_error)?;
    let mut check = Check::new(sums(m));
    check.update(&target);
    if check.finish().is_err() {
        target.clear();
    }
    Ok(target)
}

/// What the archive as a whole cannot be opened for.
fn check(headers: &Headers) -> Result<()> {
    if headers.locked.is_some() {
        return Err(refused(
            "its file names are encrypted, and Duet can\u{2019}t decrypt RAR archives yet",
        ));
    }
    // The first part alone would list files it has only the beginning of.
    if headers.volume || headers.members.iter().any(|m| m.split) {
        return Err(refused(
            "it is one part of a split archive, which Duet can\u{2019}t open",
        ));
    }
    Ok(())
}

#[async_trait]
impl ArchiveFormat for RarFormat {
    type Locator = RarData;
    type MountState = RarState;

    fn scheme(&self) -> &'static str {
        "rar"
    }

    fn describe(&self) -> &'static str {
        "RAR archive"
    }

    fn probe_len(&self) -> usize {
        MAGIC_V5.len()
    }

    fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe {
        if head.starts_with(MAGIC_V4) || head.starts_with(MAGIC_V5) {
            Probe::Magic
        } else if has_extension(file_name, EXTENSIONS) {
            Probe::Extension
        } else {
            Probe::No
        }
    }

    fn name_options(&self) -> NameOptions {
        // The header reader has turned RAR 4's `\` into `/`; in RAR 5 it is
        // an ordinary character.
        NameOptions {
            encoding: NameEncoding::Utf8OrCp437,
            backslash_is_separator: false,
        }
    }

    fn parse_mode(&self) -> ParseMode {
        ParseMode::Blocking
    }

    fn parse_blocking(
        &self,
        src: &MountSource,
        input: &mut BlockingSource,
        out: &mut IndexBuilder<RarData>,
    ) -> Result<()> {
        let limits = *out.limits();
        let cancelled = || src.options.cancel.check();
        let headers = super::read(input, src.size, &limits, &cancelled, &mut |n| out.hold(n))?;
        check(&headers)?;
        let order = order(&headers, &mut |n| out.hold_more(n))?.map(Arc::new);
        let mut files: Links<Earlier> = Links::new(*out.name_options(), limits);
        // Most archives have none, and need not remember their files.
        let any_same = headers
            .members
            .iter()
            .any(|m| matches!(m.kind, Kind::SameAs(_) | Kind::CopyOf(_)));
        for (i, m) in headers.members.iter().enumerate() {
            if i % 1024 == 0 {
                cancelled()?;
            }
            // The index would make an empty directory of it, without a word.
            if m.kind != Kind::Dir && m.name.ends_with(b"/") {
                out.reject(&m.name, RejectReason::NamedAsDirectory)?;
                continue;
            }
            // It would be dropped without a word. (Unverified: that RAR never
            // writes any. The descriptions name none.)
            if m.packed > 0 && !matches!(m.kind, Kind::File | Kind::Symlink(None)) {
                out.reject(
                    &m.name,
                    RejectReason::Other("it is a folder or link and has data of its own"),
                )?;
                continue;
            }
            let kind = match &m.kind {
                Kind::File => {
                    let data = RarData::of(m, order.as_ref());
                    out.hold_more(beside(&data.sums))?;
                    // Stored data is as long as it is.
                    let size = match (m.size, data.state) {
                        (Some(size), _) => size,
                        (None, State::Stored) => m.packed,
                        (None, _) => {
                            out.reject(&m.name, RejectReason::UnknownSize)?;
                            continue;
                        }
                    };
                    if any_same {
                        let data = data.clone();
                        files.remember(&m.name, Earlier { size, data }, out)?;
                    }
                    RawKind::File {
                        size,
                        // Judged by the header reader, which knows what is
                        // solid.
                        compressed: None,
                        data,
                    }
                }
                Kind::SameAs(of) | Kind::CopyOf(of) => {
                    let found = files.find(of).cloned();
                    let Some(file) = found.filter(|f| !contradicts(m, f)) else {
                        // To a later member, to none, or to one it says it
                        // is not: nobody can say to what.
                        out.reject(&m.name, RejectReason::BadLinkTarget)?;
                        continue;
                    };
                    files.remember(&m.name, file.clone(), out)?;
                    RawKind::File {
                        size: file.size,
                        // Counted where the data is.
                        compressed: None,
                        data: file.data,
                    }
                }
                Kind::Dir => RawKind::Dir,
                Kind::Symlink(Some(target)) => RawKind::Symlink {
                    target: target.clone(),
                },
                Kind::Symlink(None) => RawKind::Symlink {
                    target: target(input, m, limits.max_path_len)?,
                },
                Kind::Special => match special(m.mode) {
                    Some(kind) => RawKind::Special(kind),
                    // A kind of link this version does not know.
                    None => {
                        out.reject(&m.name, RejectReason::BadLinkTarget)?;
                        continue;
                    }
                },
            };
            out.add(RawMember {
                name: &m.name,
                kind,
                meta: MemberMeta {
                    modified: m.modified,
                    mode: m.mode.map(|m| m & 0o7777),
                    uid: None,
                    gid: None,
                },
            })?;
        }
        Ok(())
    }

    fn locator_bytes(&self, index: &ArchiveIndex<RarData>) -> u64 {
        let files = (0..index.node_count())
            .filter_map(|i| u32::try_from(i).ok())
            .filter_map(|id| index.file(id));
        let mut order = None;
        let mut bytes = 0;
        for f in files {
            bytes += beside(&f.data.sums);
            // One, shared by all.
            order = order.or(f.data.order.as_ref());
        }
        bytes
            + order.map_or(0, |o| {
                let own = o.parts.capacity() * size_of::<Part>();
                own as u64 + o.parts.iter().map(|p| beside(&p.sums)).sum::<u64>()
            })
    }

    fn mount_state(&self, src: &MountSource, _index: &ArchiveIndex<RarData>) -> Result<RarState> {
        Ok(RarState::new(
            self.decoder_memory,
            [self.patience, self.silence, self.forget],
            MemberSpills::new(src.options.scratch.clone(), self.spill),
            src.options.background,
        ))
    }

    fn member_caps(&self, parent: Caps) -> Caps {
        parent & Caps::RANDOM_READ
    }

    fn member_caps_for(&self, parent: Caps, data: &RarData) -> Caps {
        match data.state {
            State::Stored if !self.stored_too => parent & (Caps::RANDOM_READ | Caps::CHEAP_SEEK),
            _ => self.member_caps(parent),
        }
    }

    fn is_encrypted(&self, data: &RarData) -> bool {
        data.state == State::Encrypted
    }

    async fn open_member(
        &self,
        src: &MountSource,
        state: &RarState,
        member: FileMember<'_, RarData>,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        let data = member.data;
        let dictionary = match data.state {
            State::Stored if !self.stored_too || member.size == 0 => {
                let raw = RangeReader::new(open_container(src).await?, data.at, member.size)
                    .await
                    .map_err(|e| Box::new(VfsError::from_io(e)))?;
                let body = Body::Plain(raw);
                return Ok(Box::new(StoredMember::new(body, data.sums.clone())));
            }
            State::Stored => 0,
            // Not by its size alone: that is only what the header claims.
            _ if member.size == 0 && data.empty => return Ok(Box::new(Cursor::new(Vec::new()))),
            State::Encrypted => {
                return Err(refused(
                    "it is encrypted, and Duet can\u{2019}t decrypt RAR archives yet",
                ));
            }
            State::Unknown => {
                return Err(refused(
                    "it was packed by a version of RAR that Duet doesn\u{2019}t know",
                ));
            }
            State::TooLarge => {
                return Err(refused(
                    "unpacking it takes more than 1 GiB of memory, which is more than Duet allows",
                ));
            }
            State::Unchecked => {
                return Err(refused(
                    "it is compressed and has no checksum, so Duet couldn\u{2019}t tell whether it \
                     was unpacked right",
                ));
            }
            // No program prints anything for it. (Unverified: whether RAR
            // ever writes data for an empty file.)
            State::Packed(_) if member.size == 0 => {
                return Err(refused(
                    "the archive is damaged: it says this file is empty, and has data for it",
                ));
            }
            State::Packed(dictionary) => dictionary,
        };
        self.unpack(src, state, member.size, data, dictionary).await
    }

    fn locality(&self, data: &RarData) -> Option<u64> {
        // Packed ones of a solid archive build on those before them.
        Some(data.at)
    }
}

impl RarFormat {
    /// A stream of a packed member, by one of the programs.
    async fn unpack(
        &self,
        src: &MountSource,
        state: &RarState,
        size: u64,
        data: &RarData,
        dictionary: u64,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        let part = Part {
            at: data.at,
            size,
            sums: data.sums.clone(),
            what: What::File,
        };
        let (how, order) = match &data.order {
            Some(order) => {
                if let Some(trouble) = order.trouble {
                    return Err(refused(format!(
                        "it is in a solid archive, where files build on each other, and one of \
                         them is {trouble}"
                    )));
                }
                if !is_local(src) {
                    may_copy(src, src.size)?;
                }
                let number = order.parts.binary_search_by_key(&data.at, |p| p.at);
                let number = number.map_err(|_| refused("internal error: a file is missing"))?;
                (How::InOrder(number), order.clone())
            }
            None => {
                may_copy(src, data.packed)?;
                let one = Single {
                    packing: data.packing,
                    packed: data.packed,
                    size,
                    crc: data.sums.crc,
                };
                let order = Order {
                    parts: vec![part.clone()],
                    old: matches!(data.packing, Packing::V4 { .. }),
                    dictionary,
                    vague_copies: false,
                    trouble: None,
                };
                (How::Alone(one), Arc::new(order))
            }
        };
        let handle = tokio::runtime::Handle::current();
        let (known, for_order) = (self.programs.clone(), order.clone());
        let programs = handle
            .spawn_blocking(move || installed(&known, &for_order))
            .await
            .map_err(|e| refused(format!("looking for a program failed: {e}")))??;
        Ok(Box::new(MemberStream::new(Packed {
            src: src.clone(),
            shared: state.0.clone(),
            handle,
            how,
            order,
            part,
            programs,
        })))
    }
}
