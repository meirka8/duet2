// SPDX-License-Identifier: MIT
//! `ar` archives (`.a` static libraries; the outer layer of `.deb`):
//! the first real format on the framework (T-6.1.2; T-6.1.6 lists `ar`).
//!
//! Layout: the global header `!<arch>\n`, then members, each a 60-byte
//! header (name 16, mtime 12, uid 6, gid 6, mode 8 octal, size 10, `` `\n``)
//! and `size` bytes of data padded to an even offset. Name variants:
//! - GNU/SysV: `name/`; `/` is the symbol table, `/SYM64/` the 64-bit one,
//!   `//` the long-name table, `/123` a long name at offset 123 in it
//!   (terminated by `/\n`);
//! - BSD: `name` padded with spaces, or `#1/N` with the name in the first
//!   `N` bytes of the data; `__.SYMDEF*` is the symbol table.
//!
//! Symbol tables are skipped (counted against `max_members`). Thin
//! archives (`!<thin>\n`) name files *outside* the archive by path and are
//! refused. Members are stored, never compressed, so a member stream is a
//! byte range of the container ([`RangeReader`]).
//!
//! Hostile input handled here: a header past the end, a declared size
//! larger than what is left of the container, non-numeric fields, a
//! long-name reference outside the table or without one, a second name
//! table, a name table over `max_name_table`, a BSD name longer than its
//! member or than `max_path_len`. Every one is a `Fatal` error naming the
//! offset; names themselves go through the shared sanitiser.

use async_trait::async_trait;
use duet_types::{Caps, ErrorKind, Result, Timestamp, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::MountSource;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::container::open_container;
use crate::format::{ArchiveFormat, Probe};
use crate::index::{FileMember, IndexBuilder, MemberMeta, RawKind, RawMember};
use crate::io::RangeReader;
use crate::member::RejectReason;
use crate::raw;
use crate::registry::has_extension;

pub const MAGIC: &[u8; 8] = b"!<arch>\n";
pub const THIN_MAGIC: &[u8; 8] = b"!<thin>\n";
pub(crate) const HEADER: u64 = 60;

/// The `ar` format.
#[derive(Debug, Clone, Copy, Default)]
pub struct ArFormat;

/// Where an `ar` member's data is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArLocator {
    pub offset: u64,
}

pub(crate) fn corrupt(offset: u64, what: impl std::fmt::Display) -> Box<VfsError> {
    raw::fatal(format!("corrupt archive at byte {offset}: {what}"))
}

fn io_err(e: std::io::Error) -> Box<VfsError> {
    Box::new(VfsError::from_io(e))
}

/// A decimal (or octal) header field: digits, then only spaces. Empty is
/// `None`.
fn field(raw: &[u8], radix: u32, offset: u64, name: &str) -> Result<Option<u64>> {
    let text =
        std::str::from_utf8(raw).map_err(|_| corrupt(offset, format!("bad {name} field")))?;
    let digits = text.trim_end_matches(' ');
    if digits.is_empty() {
        return Ok(None);
    }
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(corrupt(
            offset,
            format!("bad {name} field '{}'", text.escape_default()),
        ));
    }
    u64::from_str_radix(digits, radix)
        .map(Some)
        .map_err(|_| corrupt(offset, format!("bad {name} field '{digits}'")))
}

/// What a member's header says.
pub(crate) struct Header<'a> {
    /// Without the spaces that fill it up.
    pub name: &'a [u8],
    pub data_start: u64,
    /// The data's length: it ends within the archive.
    pub len: u64,
    pub meta: MemberMeta,
}

/// The header `h` at `pos` of an archive of `size` bytes, checked.
pub(crate) fn header_fields(h: &[u8; HEADER as usize], pos: u64, size: u64) -> Result<Header<'_>> {
    if &h[58..60] != b"`\n" {
        return Err(corrupt(pos, "bad member header terminator"));
    }
    let len =
        field(&h[48..58], 10, pos, "size")?.ok_or_else(|| corrupt(pos, "empty size field"))?;
    let data_start = pos + HEADER;
    let left = size.saturating_sub(data_start);
    if len > left {
        return Err(corrupt(
            pos,
            format!("member declares {len} bytes but only {left} remain"),
        ));
    }
    let name_len = h[..16]
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |i| i + 1);
    let small = |v: Option<u64>| v.and_then(|v| u32::try_from(v).ok());
    Ok(Header {
        name: &h[..name_len],
        data_start,
        len,
        meta: MemberMeta {
            modified: field(&h[16..28], 10, pos, "mtime")?
                .and_then(|s| i64::try_from(s).ok())
                .map(|s| Timestamp::new(s, 0)),
            uid: small(field(&h[28..34], 10, pos, "uid")?),
            gid: small(field(&h[34..40], 10, pos, "gid")?),
            mode: small(field(&h[40..48], 8, pos, "mode")?),
        },
    })
}

impl ArFormat {
    async fn parse_inner(
        &self,
        src: &MountSource,
        out: &mut IndexBuilder<ArLocator>,
    ) -> Result<()> {
        let size = src.size;
        let mut r = open_container(src).await?;
        let mut magic = [0u8; 8];
        if size < 8 {
            return Err(corrupt(0, "too short for an ar archive"));
        }
        r.read_exact(&mut magic).await.map_err(io_err)?;
        if &magic == THIN_MAGIC {
            return Err(Box::new(VfsError::new(
                ErrorKind::Fatal,
                "thin ar archives refer to files outside the archive and are not opened",
            )));
        }
        if &magic != MAGIC {
            return Err(corrupt(0, "not an ar archive (bad magic)"));
        }
        let limits = *out.limits();
        let mut long_names: Option<Vec<u8>> = None;
        let mut pos: u64 = 8;
        let mut header = [0u8; HEADER as usize];
        loop {
            if out.member_count().is_multiple_of(256) {
                src.options.cancel.check()?;
            }
            if pos >= size {
                break;
            }
            if size - pos < HEADER {
                return Err(corrupt(pos, "truncated member header"));
            }
            // One seek per header (members are skipped, not read): cheap on
            // the `CHEAP_SEEK` parents this format requires.
            r.seek(std::io::SeekFrom::Start(pos))
                .await
                .map_err(io_err)?;
            r.read_exact(&mut header).await.map_err(io_err)?;
            let h = header_fields(&header, pos, size)?;
            let (len, data_start, meta) = (h.len, h.data_start, h.meta);
            let data_end = data_start + len;
            let trimmed = h.name;

            let name_buf: Vec<u8>;
            let mut start = data_start;
            let name: &[u8] = if trimmed == b"/" || trimmed == b"/SYM64/" || is_bsd_symtab(trimmed)
            {
                out.count_member()?;
                pos = next(data_end, size);
                continue;
            } else if trimmed == b"//" {
                out.count_member()?;
                if long_names.is_some() {
                    return Err(corrupt(pos, "a second long-name table"));
                }
                if len > limits.max_name_table {
                    return Err(Box::new(VfsError::new(
                        ErrorKind::Fatal,
                        format!(
                            "the long-name table is {len} bytes, more than {} \
                             (archive limit max_name_table)",
                            limits.max_name_table
                        ),
                    )));
                }
                let mut table = vec![0u8; len as usize];
                r.read_exact(&mut table).await.map_err(io_err)?;
                long_names = Some(table);
                pos = next(data_end, size);
                continue;
            } else if trimmed.len() > 1
                && trimmed[0] == b'/'
                && trimmed[1..].iter().all(u8::is_ascii_digit)
            {
                let off = field(&trimmed[1..], 10, pos, "long-name offset")?.unwrap_or(0);
                let table = long_names
                    .as_deref()
                    .ok_or_else(|| corrupt(pos, "long name without a long-name table"))?;
                let off = usize::try_from(off)
                    .ok()
                    .filter(|&o| o < table.len())
                    .ok_or_else(|| corrupt(pos, "long-name offset outside the table"))?;
                let rest = &table[off..];
                // Look no further than the longest acceptable name: a
                // reference into a 16 MiB entry must not copy and decode
                // 16 MiB per member.
                let window = &rest[..rest.len().min(limits.max_path_len + 2)];
                let Some(end) = window
                    .iter()
                    .position(|&b| b == b'\n')
                    .or((window.len() == rest.len()).then_some(rest.len()))
                else {
                    out.reject(
                        &rest[..rest.len().min(64)],
                        RejectReason::PathTooLongAtLeast {
                            len: window.len(),
                            max: limits.max_path_len,
                        },
                    )?;
                    pos = next(data_end, size);
                    continue;
                };
                let entry = &rest[..end];
                name_buf = entry.strip_suffix(b"/").unwrap_or(entry).to_vec();
                &name_buf
            } else if let Some(n) = trimmed.strip_prefix(b"#1/") {
                let n = field(n, 10, pos, "BSD name length")?
                    .ok_or_else(|| corrupt(pos, "empty BSD name length"))?;
                if n > len {
                    return Err(corrupt(pos, "BSD name longer than its member"));
                }
                start = data_start + n;
                if n > limits.max_path_len as u64 {
                    out.reject(
                        trimmed,
                        RejectReason::PathTooLong {
                            len: n as usize,
                            max: limits.max_path_len,
                        },
                    )?;
                    pos = next(data_end, size);
                    continue;
                }
                let mut buf = vec![0u8; n as usize];
                r.read_exact(&mut buf).await.map_err(io_err)?;
                // BSD pads the name with NULs.
                while buf.last() == Some(&0) {
                    buf.pop();
                }
                // macOS writes its symbol table under a long name.
                if is_bsd_symtab(&buf) {
                    out.count_member()?;
                    pos = next(data_end, size);
                    continue;
                }
                name_buf = buf;
                &name_buf
            } else {
                // GNU short names end with `/`; BSD short names do not.
                trimmed.strip_suffix(b"/").unwrap_or(trimmed)
            };
            let member_len = data_end - start;
            out.add(RawMember {
                name,
                kind: RawKind::File {
                    size: member_len,
                    compressed: None,
                    data: ArLocator { offset: start },
                },
                meta,
            })?;
            pos = next(data_end, size);
        }
        Ok(())
    }
}

/// BSD symbol-table member names (exact: any other `__.SYMDEF…` name is
/// an ordinary member).
fn is_bsd_symtab(name: &[u8]) -> bool {
    matches!(
        name,
        b"__.SYMDEF" | b"__.SYMDEF SORTED" | b"__.SYMDEF_64" | b"__.SYMDEF_64 SORTED"
    )
}

/// The next header's offset: data is padded to an even offset (a missing
/// final pad byte is tolerated).
pub(crate) fn next(data_end: u64, size: u64) -> u64 {
    if !data_end.is_multiple_of(2) && data_end < size {
        data_end + 1
    } else {
        data_end
    }
}

#[async_trait]
impl ArchiveFormat for ArFormat {
    type Locator = ArLocator;
    type MountState = ();

    fn scheme(&self) -> &'static str {
        "ar"
    }

    fn is_encrypted(&self, _data: &Self::Locator) -> bool {
        false
    }

    fn describe(&self) -> &'static str {
        "ar archive"
    }

    fn probe_len(&self) -> usize {
        MAGIC.len()
    }

    fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe {
        if head.starts_with(MAGIC) || head.starts_with(THIN_MAGIC) {
            Probe::Magic
        } else if has_extension(file_name, &["a", "ar"]) {
            Probe::Extension
        } else {
            Probe::No
        }
    }

    async fn parse(&self, src: &MountSource, out: &mut IndexBuilder<ArLocator>) -> Result<()> {
        self.parse_inner(src, out).await
    }

    async fn revalidate(&self, src: &MountSource) -> Result<bool> {
        let mut r = open_container(src).await?;
        let mut magic = [0u8; 8];
        Ok(r.read_exact(&mut magic).await.is_ok() && &magic == MAGIC)
    }

    fn member_caps(&self, parent: Caps) -> Caps {
        // Stored members: a seek is a seek of the container.
        parent & (Caps::RANDOM_READ | Caps::CHEAP_SEEK)
    }

    async fn open_member(
        &self,
        src: &MountSource,
        _state: &(),
        member: FileMember<'_, ArLocator>,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        let inner = open_container(src).await?;
        let r = RangeReader::new(inner, member.data.offset, member.size)
            .await
            .map_err(io_err)?;
        Ok(Box::new(r))
    }

    fn locality(&self, data: &ArLocator) -> Option<u64> {
        Some(data.offset)
    }
}
