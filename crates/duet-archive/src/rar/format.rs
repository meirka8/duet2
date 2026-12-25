// SPDX-License-Identifier: MIT
//! RAR archives as a format: the index over the headers, and members that
//! are stored, which need no unpacking program. Not in the registry yet.
//!
//! In a solid archive only packed members build on each other; a stored one
//! is read in place there too. What cannot be read yet is listed, and says
//! why when it is opened.

use std::io::{Cursor, Read, Seek, SeekFrom};

use async_trait::async_trait;
use duet_types::{Caps, EntryKind, Result, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::{BlockingSource, MountSource};

use super::{Headers, Kind, MAGIC_V4, MAGIC_V5, Member, Method, S_IFMT, refused};
use crate::container::open_container;
use crate::format::{ArchiveFormat, ParseMode, Probe};
use crate::index::{FileMember, IndexBuilder, MemberMeta, RawKind, RawMember};
use crate::io::RangeReader;
use crate::links::Links;
use crate::member::{NameEncoding, NameOptions, RejectReason};
use crate::registry::has_extension;
use crate::zip::crypto::Body;
use crate::zip::stream::StoredMember;

/// File name extensions of the format.
pub const EXTENSIONS: &[&str] = &["rar"];

/// The RAR format, versions 1.5 and later.
#[derive(Debug, Clone, Copy, Default)]
pub struct RarFormat;

/// Where a RAR member is, and whether it can be read there.
#[derive(Debug, Clone, Copy)]
pub struct RarData {
    at: u64,
    crc: Option<u32>,
    /// It has no data, and no checksum of any.
    empty: bool,
    state: State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Stored,
    /// Stored, with only a checksum Duet cannot compute.
    Unverifiable,
    Packed,
    /// Packed, without a checksum of any kind: nobody could tell whether
    /// what an unpacking program gives is right.
    Unchecked,
    /// By an unknown version of RAR.
    Unknown,
    /// With a dictionary that takes too much memory.
    TooLarge,
    Encrypted,
}

impl RarData {
    fn of(m: &Member) -> RarData {
        RarData {
            at: m.data_at,
            crc: m.crc,
            empty: m.packed == 0 && m.crc.unwrap_or(0) == 0,
            state: State::of(m),
        }
    }
}

impl State {
    fn of(m: &Member) -> State {
        if m.encryption.is_some() {
            return State::Encrypted;
        }
        match m.method {
            Method::Stored if m.crc.is_none() && m.blake2.is_some() => State::Unverifiable,
            Method::Stored => State::Stored,
            Method::Packed { .. } if m.crc.is_none() && m.blake2.is_none() => State::Unchecked,
            Method::Packed { .. } => State::Packed,
            Method::Unknown => State::Unknown,
            Method::TooLarge(_) => State::TooLarge,
        }
    }
}

/// Whether what `m` says about itself cannot be true of the file (its size
/// and data) that it is said to be another name of.
///
/// A size or checksum of 0 counts as not given: such a member has no data of
/// its own. (Unverified: no description says what RAR writes there.)
fn contradicts(m: &Member, size: u64, data: &RarData) -> bool {
    let differs = |said: u64, is: u64| said != 0 && said != is;
    // With a password they may be keyed.
    let comparable = m.encryption.is_none() && data.state != State::Encrypted;
    m.size.is_some_and(|said| differs(said, size))
        || comparable
            && m.crc
                .zip(data.crc)
                .is_some_and(|(said, is)| differs(said.into(), is.into()))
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
    if RarData::of(m).state != State::Stored || m.packed > max_len as u64 {
        return Ok(Vec::new());
    }
    let mut target = vec![0; m.packed as usize];
    input
        .seek(SeekFrom::Start(m.data_at))
        .and_then(|_| input.read_exact(&mut target))
        .map_err(BlockingSource::io_error)?;
    if m.crc.is_some_and(|c| c != crc32fast::hash(&target)) {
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
    type MountState = ();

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
        let headers = super::read(input, src.size, &limits, &cancelled)?;
        check(&headers)?;
        // The files so far, for later members that are the same file.
        let mut files: Links<(u64, RarData)> = Links::new(*out.name_options(), limits);
        for (i, m) in headers.members.iter().enumerate() {
            if i % 1024 == 0 {
                cancelled()?;
            }
            // The index would make an empty directory of it, without a word.
            if m.kind != Kind::Dir && m.name.ends_with(b"/") {
                out.reject(&m.name, RejectReason::NamedAsDirectory)?;
                continue;
            }
            let kind = match &m.kind {
                Kind::File => {
                    let data = RarData::of(m);
                    // Stored data is as long as it is.
                    let size = match (m.size, data.state) {
                        (Some(size), _) => size,
                        (None, State::Stored | State::Unverifiable) => m.packed,
                        (None, _) => {
                            out.reject(&m.name, RejectReason::UnknownSize)?;
                            continue;
                        }
                    };
                    files.remember(&m.name, (size, data));
                    RawKind::File {
                        size,
                        // Judged by the header reader, which knows what is
                        // solid.
                        compressed: None,
                        data,
                    }
                }
                Kind::SameAs(of) => {
                    let found = files.find(of).copied();
                    let Some((size, data)) = found.filter(|(s, d)| !contradicts(m, *s, d)) else {
                        // To a later member, to none, or to one it says it
                        // is not: nobody can say to what.
                        out.reject(&m.name, RejectReason::BadLinkTarget)?;
                        continue;
                    };
                    files.remember(&m.name, (size, data));
                    RawKind::File {
                        size,
                        // Counted where the data is.
                        compressed: None,
                        data,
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

    fn member_caps(&self, parent: Caps) -> Caps {
        parent & Caps::RANDOM_READ
    }

    fn member_caps_for(&self, parent: Caps, data: &RarData) -> Caps {
        match data.state {
            State::Stored => parent & (Caps::RANDOM_READ | Caps::CHEAP_SEEK),
            _ => self.member_caps(parent),
        }
    }

    fn is_encrypted(&self, data: &RarData) -> bool {
        data.state == State::Encrypted
    }

    async fn open_member(
        &self,
        src: &MountSource,
        _state: &(),
        member: FileMember<'_, RarData>,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        let data = member.data;
        match data.state {
            State::Stored => {}
            // Not by its size alone: that is only what the header claims.
            _ if member.size == 0 && data.empty => return Ok(Box::new(Cursor::new(Vec::new()))),
            State::Encrypted => {
                return Err(refused(
                    "it is encrypted, and Duet can\u{2019}t decrypt RAR archives yet",
                ));
            }
            State::Unverifiable => {
                return Err(refused(
                    "it has a BLAKE2 checksum, which Duet can\u{2019}t check yet",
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
            State::Packed => {
                return Err(refused(
                    "it is compressed, and Duet can\u{2019}t unpack RAR archives yet",
                ));
            }
        }
        let raw = RangeReader::new(open_container(src).await?, data.at, member.size)
            .await
            .map_err(|e| Box::new(VfsError::from_io(e)))?;
        Ok(Box::new(StoredMember::new(Body::Plain(raw), data.crc)))
    }

    fn locality(&self, data: &RarData) -> Option<u64> {
        // Packed ones of a solid archive build on those before them.
        Some(data.at)
    }
}
