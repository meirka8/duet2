// SPDX-License-Identifier: MIT
//! Debian packages (T-6.1.6): `.deb`, `.udeb`, `.ddeb`.
//!
//! A package is an `ar` archive of `debian-binary` (the format's version),
//! `control.tar[.*]` (the package's description and scripts) and
//! `data.tar[.*]` (the files it installs). It is shown as
//!
//! ```text
//! control/        the files of control.tar.*
//! data/           the files of data.tar.*, as they are installed under /
//! debian-binary   and any other member (`_gpgorigin`), as a file
//! ```
//!
//! The two tars are read where they are, by the tar code and with its seek
//! index ([`crate::tar`]): nothing is unpacked to be mounted a second time.
//! What that means for the time it takes is the same as for a tar: one
//! inside a compressor has no table of contents, so it is decompressed once
//! to be listed; an uncompressed one (`dpkg-deb -Znone`) is skipped through.
//!
//! An absolute link in `data/` (`/usr/bin/x`) leads to `data/usr/bin/x`.
//!
//! Hostile input: the `ar` headers are checked as [`crate::ar`]'s are; a
//! second `control.tar` or `data.tar` (which one would be installed is up
//! to the tool), or none, fails the open; a member that calls itself
//! `data` or `control` loses to the folder; the names, links, limits and
//! the expansion of the tars are the tar walk's and the index's business,
//! and `..` or an absolute name is judged before the folder's name is put
//! in front of it.

use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, Result, Timestamp, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::{BlockingSource, MountSource};

use crate::ar::{self, corrupt, field};
use crate::format::{ArchiveFormat, ParseMode, Probe};
use crate::index::{ArchiveIndex, FileMember, IndexBuilder, MemberMeta, RawKind, RawMember};
use crate::member::RejectReason;
use crate::registry::has_extension;
use crate::tar::{SeekShared, TarData, TarFormat, TarState, Window, Windowed};

const HEADER: u64 = 60;
const MAGIC: &[u8] = b"!<arch>\n";
/// What the first member is called, whatever `ar` wrote it.
const FIRST: &[u8] = b"debian-binary";

/// The folders, and what the tars they come from are called.
const PARTS: [(&str, &str); 2] = [("control", "control.tar"), ("data", "data.tar")];

/// The Debian package format.
#[derive(Debug, Clone, Copy, Default)]
pub struct DebFormat {
    /// How the tars inside are read.
    pub tar: TarFormat,
}

/// A tar in the package.
struct Part {
    name: String,
    offset: u64,
    len: u64,
}

fn is_part(name: &[u8], tar: &str) -> bool {
    // `.lzma`, last written in 2011, has no decoder here: a file like any
    // other.
    name.strip_prefix(tar.as_bytes())
        .is_some_and(|rest| matches!(rest, b"" | b".gz" | b".xz" | b".zst" | b".bz2"))
}

fn fatal(message: String) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Fatal, message))
}

const SLASH: &str = "its name contains a slash";

/// Reads the `ar` headers: the tars go to the result, everything else into
/// `out`.
fn members(
    src: &MountSource,
    input: &mut BlockingSource,
    out: &mut IndexBuilder<TarData>,
) -> Result<[Option<Part>; 2]> {
    let size = src.size;
    let mut magic = [0u8; 8];
    input
        .read_exact(&mut magic)
        .map_err(BlockingSource::io_error)?;
    if magic != MAGIC {
        return Err(corrupt(0, "not an ar archive (bad magic)"));
    }
    let mut parts = [None, None];
    // The other members' bytes are the container's own.
    let whole = Arc::new(SeekShared::plain(size));
    let mut pos = MAGIC.len() as u64;
    while pos < size {
        src.options.cancel.check()?;
        if size - pos < HEADER {
            return Err(corrupt(pos, "truncated member header"));
        }
        let mut h = [0u8; HEADER as usize];
        input
            .seek(SeekFrom::Start(pos))
            .and_then(|_| input.read_exact(&mut h))
            .map_err(BlockingSource::io_error)?;
        if &h[58..60] != b"`\n" {
            return Err(corrupt(pos, "bad member header terminator"));
        }
        let len =
            field(&h[48..58], 10, pos, "size")?.ok_or_else(|| corrupt(pos, "empty size field"))?;
        let offset = pos + HEADER;
        let left = size - offset;
        if len > left {
            return Err(corrupt(
                pos,
                format!("member declares {len} bytes but only {left} remain"),
            ));
        }
        let name = h[..16].trim_ascii_end();
        let name = name.strip_suffix(b"/").unwrap_or(name);
        if let Some(i) = PARTS.iter().position(|(_, tar)| is_part(name, tar)) {
            out.count_member()?;
            let part = Part {
                name: String::from_utf8_lossy(name).into_owned(),
                offset,
                len,
            };
            if parts[i].replace(part).is_some() {
                return Err(corrupt(pos, format!("a second {}", PARTS[i].1)));
            }
        } else if name.contains(&b'/') {
            // `data/bin/sh` would pass for a file of `data.tar`. (Also the
            // long names of BSD, `#1/20`, which `dpkg` does not know.)
            out.reject(name, RejectReason::Other(SLASH))?;
        } else {
            out.add(RawMember {
                name,
                kind: RawKind::File {
                    size: len,
                    compressed: None,
                    data: TarData {
                        offset,
                        sparse: None,
                        seek: whole.clone(),
                    },
                },
                meta: MemberMeta {
                    modified: field(&h[16..28], 10, pos, "mtime")?
                        .and_then(|s| i64::try_from(s).ok())
                        .map(|s| Timestamp::new(s, 0)),
                    mode: field(&h[40..48], 8, pos, "mode")?.and_then(|v| u32::try_from(v).ok()),
                    ..MemberMeta::default()
                },
            })?;
        }
        pos = ar::next(offset + len, size);
    }
    Ok(parts)
}

#[async_trait]
impl ArchiveFormat for DebFormat {
    type Locator = TarData;
    type MountState = TarState;

    fn scheme(&self) -> &'static str {
        "deb"
    }

    fn describe(&self) -> &'static str {
        "Debian package"
    }

    fn is_encrypted(&self, _data: &TarData) -> bool {
        false
    }

    fn probe_len(&self) -> usize {
        MAGIC.len() + HEADER as usize
    }

    fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe {
        match head.strip_prefix(MAGIC) {
            Some(first) if first.starts_with(FIRST) => Probe::Specific,
            // Some other `ar` archive, whatever its name.
            Some(_) => Probe::No,
            None if has_extension(file_name, &["deb", "udeb", "ddeb"]) => Probe::Extension,
            None => Probe::No,
        }
    }

    fn parse_mode(&self) -> ParseMode {
        ParseMode::Blocking
    }

    fn parse_blocking(
        &self,
        src: &MountSource,
        input: &mut BlockingSource,
        out: &mut IndexBuilder<TarData>,
    ) -> Result<()> {
        let parts = members(src, input, out)?;
        for (i, ((folder, tar), part)) in PARTS.iter().zip(parts).enumerate() {
            let part = part.ok_or_else(|| {
                fatal(format!(
                    "it has no {tar} this version of Duet can read: the package is damaged, or very old (.lzma)"
                ))
            })?;
            let window = Window {
                base: part.offset,
                len: part.len,
                stream: i as u8 + 1,
            };
            out.enter_folder(folder)?;
            let mut r = Windowed::new(&mut *input, window).map_err(BlockingSource::io_error)?;
            let shared = Arc::new(SeekShared::within(window));
            self.tar
                .index(src, &mut r, part.len, out, &shared)
                .map_err(|e| match e.kind() {
                    ErrorKind::Fatal => fatal(format!("{}: {}", part.name, e.message())),
                    _ => e,
                })?;
        }
        Ok(())
    }

    fn locator_bytes(&self, index: &ArchiveIndex<TarData>) -> u64 {
        self.tar.locator_bytes(index)
    }

    fn mount_state(&self, src: &MountSource, index: &ArchiveIndex<TarData>) -> Result<TarState> {
        self.tar.mount_state(src, index)
    }

    fn member_caps(&self, parent: Caps) -> Caps {
        self.tar.member_caps(parent)
    }

    fn member_caps_for(&self, parent: Caps, data: &TarData) -> Caps {
        self.tar.member_caps_for(parent, data)
    }

    async fn open_member(
        &self,
        src: &MountSource,
        state: &TarState,
        member: FileMember<'_, TarData>,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        self.tar.open_member(src, state, member).await
    }

    fn locality(&self, data: &TarData) -> Option<u64> {
        Some(data.seek.member_key(data.offset))
    }
}
