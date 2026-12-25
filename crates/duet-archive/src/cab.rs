// SPDX-License-Identifier: MIT
//! Microsoft cabinets (T-6.1.6).
//!
//! A cabinet has a table of its files at the start; their data is in up to
//! 65 535 *folders*, streams of blocks of 32 KiB that are compressed one
//! after the other and can only be unpacked from the first. So listing one
//! reads the table, and a file is read like one of a solid tar, by the
//! same streams, decoder pool and spill cache ([`crate::tar`]): a folder is
//! a stream with one checkpoint.
//!
//! Methods: stored, MSZIP and LZX. Quantum, which hardly anything but
//! Microsoft's own tools of the nineties wrote and no crate reads, is
//! listed and refused by name when a file is opened. A cabinet that is one
//! of several parts is refused as a whole.
//!
//! Hostile input: offsets and sizes are checked against the cabinet and
//! the folder, a name has at most 4095 bytes, a block at most what the
//! format allows, and what comes out of one is as long as it says or an
//! error; checksums, where there are any, are verified. A panic of the LZX
//! decoder would be an error like the others.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;

/// How a folder is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Folder {
    /// `typeCompress` as the cabinet has it.
    pub method: u16,
    pub blocks: u16,
    /// Bytes of each block's header that are for others.
    pub reserved: u8,
}

/// The bytes a block unpacks to, but for a folder's last.
const BLOCK: usize = 32 * 1024;
/// The most a block may take: LZX may add this to what it cannot compress.
const MAX_PACKED: usize = BLOCK + 6144;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Stored,
    MsZip,
    /// The window, a power of two.
    Lzx(u16),
    Quantum,
    Unknown,
}

impl Folder {
    fn method(self) -> Method {
        match (self.method & 0xf, self.method >> 8 & 0x1f) {
            (0, _) => Method::Stored,
            (1, _) => Method::MsZip,
            (2, _) => Method::Quantum,
            (3, window @ 15..=21) => Method::Lzx(window),
            _ => Method::Unknown,
        }
    }

    /// What it unpacks to at most.
    fn size(self) -> u64 {
        u64::from(self.blocks) * BLOCK as u64
    }

    /// Why its files cannot be read.
    fn unreadable(self) -> Option<String> {
        let method = match self.method() {
            Method::Quantum => "Quantum compression".to_owned(),
            Method::Unknown => format!("an unknown compression ({:#x})", self.method),
            _ => return None,
        };
        Some(format!("it uses {method}, which Duet can\u{2019}t read"))
    }
}

pub use format::CabFormat;
pub(crate) use unpack::Unpack;

mod format {
    use async_trait::async_trait;
    use duet_types::{Caps, Result, VfsError};
    use duet_vfs::AsyncReadSeek;
    use duet_vfs::mount::{BlockingSource, MountSource};

    use super::*;
    use crate::format::{ArchiveFormat, ParseMode, Probe};
    use crate::index::{ArchiveIndex, FileMember, IndexBuilder, MemberMeta, RawKind, RawMember};
    use crate::member::{NameEncoding, NameOptions};
    use crate::raw::{fatal, le16, le32};
    use crate::registry::has_extension;
    use crate::tar::{Codec, SeekShared, TarData, TarFormat, TarState, Window};
    use crate::zip::cd::dos_time;

    const MAGIC: &[u8] = b"MSCF\0\0\0\0";
    /// The longest name read, with its NUL. The format says 256; not every
    /// program that writes cabinets does.
    const MAX_NAME: u64 = 4096;

    /// The cabinet format.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct CabFormat {
        /// How files are read.
        pub tar: TarFormat,
    }

    fn corrupt(what: &str) -> Box<VfsError> {
        fatal(format!("corrupt cabinet: {what}"))
    }

    fn read<const N: usize>(r: &mut impl Read) -> Result<[u8; N]> {
        let mut b = [0; N];
        r.read_exact(&mut b).map_err(io_error)?;
        Ok(b)
    }

    fn io_error(e: std::io::Error) -> Box<VfsError> {
        match e.kind() {
            std::io::ErrorKind::UnexpectedEof => corrupt("it ends in its table of files"),
            _ => BlockingSource::io_error(e),
        }
    }

    fn parse(
        src: &MountSource,
        input: &mut BlockingSource,
        out: &mut IndexBuilder<TarData>,
    ) -> Result<()> {
        let mut r = BufReader::new(input);
        let h: [u8; 36] = read(&mut r)?;
        if !h.starts_with(MAGIC) {
            return Err(corrupt("bad magic"));
        }
        // Something may follow it (a signature), nothing be missing.
        let size = u64::from(le32(&h, 8));
        if size > src.size {
            return Err(corrupt(&format!(
                "it should have {size} bytes, and has {}",
                src.size
            )));
        }
        let flags = le16(&h, 30);
        if flags & 3 != 0 {
            let number = u32::from(le16(&h, 34)) + 1;
            return Err(fatal(format!(
                "it is part {number} of a set of cabinets, which Duet can\u{2019}t read"
            )));
        }
        let mut reserved = (0, 0);
        if flags & 4 != 0 {
            let b: [u8; 4] = read(&mut r)?;
            reserved = (i64::from(b[2]), b[3]);
            r.seek_relative(i64::from(le16(&b, 0))).map_err(io_error)?;
        }
        // A folder takes eight bytes there, and more here.
        out.hold(u64::from(le16(&h, 26)) * (SeekShared::SOLID_BYTES + 32))?;
        let mut folders = Vec::new();
        for i in 1..=le16(&h, 26) {
            let b: [u8; 8] = read(&mut r)?;
            r.seek_relative(reserved.0).map_err(io_error)?;
            let base = u64::from(le32(&b, 0));
            let folder = Folder {
                method: le16(&b, 6),
                blocks: le16(&b, 4),
                reserved: reserved.1,
            };
            let window = Window {
                base,
                len: size
                    .checked_sub(base)
                    .ok_or_else(|| corrupt("a folder lies behind its end"))?,
                stream: i,
            };
            let shared = SeekShared::solid(window, Codec::Cabinet(folder), folder.size());
            folders.push((folder.size(), Arc::new(shared)));
        }
        r.seek(SeekFrom::Start(u64::from(le32(&h, 16))))
            .map_err(io_error)?;
        let mut name = Vec::new();
        for i in 0..le16(&h, 28) {
            if i.is_multiple_of(256) {
                src.options.cancel.check()?;
            }
            let b: [u8; 16] = read(&mut r)?;
            name.clear();
            r.by_ref()
                .take(MAX_NAME)
                .read_until(0, &mut name)
                .map_err(io_error)?;
            if name.pop() != Some(0) {
                return Err(corrupt("a name without an end"));
            }
            let (size, offset) = (u64::from(le32(&b, 0)), u64::from(le32(&b, 4)));
            let (room, folder) = folders
                .get(usize::from(le16(&b, 8)))
                .ok_or_else(|| corrupt("a file in a folder it does not have"))?;
            if offset + size > *room {
                return Err(corrupt("a file is larger than the folder it is in"));
            }
            out.add(RawMember {
                name: &name,
                kind: RawKind::File {
                    size,
                    compressed: None,
                    data: TarData {
                        offset,
                        sparse: None,
                        seek: folder.clone(),
                    },
                },
                meta: MemberMeta {
                    modified: dos_time(le16(&b, 10), le16(&b, 12)),
                    ..MemberMeta::default()
                },
            })?;
        }
        Ok(())
    }

    #[async_trait]
    impl ArchiveFormat for CabFormat {
        type Locator = TarData;
        type MountState = TarState;

        fn scheme(&self) -> &'static str {
            "cab"
        }

        fn describe(&self) -> &'static str {
            "cabinet"
        }

        fn is_encrypted(&self, _data: &TarData) -> bool {
            false
        }

        fn name_options(&self) -> NameOptions {
            // A flag says whether a name is UTF-8; it is not always right.
            // The others are in the code page of the Windows they come from.
            NameOptions {
                encoding: NameEncoding::Utf8OrWindows1252,
                backslash_is_separator: true,
            }
        }

        fn probe_len(&self) -> usize {
            MAGIC.len()
        }

        fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe {
            if head.starts_with(MAGIC) {
                Probe::Magic
            } else if has_extension(file_name, &["cab"]) {
                Probe::Extension
            } else {
                Probe::No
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
            parse(src, input, out)
        }

        fn locator_bytes(&self, index: &ArchiveIndex<TarData>) -> u64 {
            self.tar.locator_bytes(index)
        }

        fn mount_state(
            &self,
            src: &MountSource,
            index: &ArchiveIndex<TarData>,
        ) -> Result<TarState> {
            self.tar.mount_state(src, index)
        }

        fn member_caps(&self, parent: Caps) -> Caps {
            self.tar.member_caps(parent)
        }

        async fn open_member(
            &self,
            src: &MountSource,
            state: &TarState,
            member: FileMember<'_, TarData>,
        ) -> Result<Box<dyn AsyncReadSeek>> {
            if let Some(Codec::Cabinet(folder)) = member.data.seek.index().map(|i| i.codec)
                && let Some(why) = folder.unreadable()
            {
                return Err(fatal(why));
            }
            self.tar.open_member(src, state, member).await
        }

        fn locality(&self, data: &TarData) -> Option<u64> {
            Some(data.seek.member_key(data.offset))
        }
    }
}

mod unpack {
    use std::io;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use lzxd::{Lzxd, WindowSize};
    use miniz_oxide::inflate::TINFLStatus;
    use miniz_oxide::inflate::core::inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
    use miniz_oxide::inflate::core::{DecompressorOxide, decompress};

    use super::*;
    use crate::solid::budget::{Charge, MemBudget};
    use crate::solid::source::Caller;
    use crate::tar::{Decode, InBuf, corrupt};

    enum State {
        Stored,
        /// The last 32 KiB unpacked, then room for the next block; how
        /// much of the first is filled.
        MsZip(Box<DecompressorOxide>, Vec<u8>, usize),
        Lzx(Box<Lzxd>),
    }

    /// Unpacks a folder from its start.
    pub(crate) struct Unpack<R> {
        input: InBuf<R>,
        folder: Folder,
        done: u16,
        state: State,
        packed: Vec<u8>,
        /// The block unpacked last, and how much of it was handed out.
        block: Vec<u8>,
        used: usize,
        memory: u64,
        _charge: Option<Charge>,
    }

    fn bad(what: impl std::fmt::Display) -> io::Error {
        corrupt("cabinet", what)
    }

    /// Runs the LZX decoder, which is made for data that is what it should
    /// be. None is known that makes it panic, so one that
    /// does is a mistake worth the crash file Duet writes of it, but not
    /// worth more than this file. The decoder is not used again after it.
    fn guarded(f: impl FnOnce() -> Result<(), lzxd::DecompressError>) -> Result<(), String> {
        match catch_unwind(AssertUnwindSafe(f)) {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(_) => Err("the LZX data makes no sense".to_owned()),
        }
    }

    impl<R: Read> Unpack<R> {
        pub fn new(
            input: InBuf<R>,
            folder: Folder,
            budget: Option<Arc<MemBudget>>,
            caller: Caller,
        ) -> io::Result<Self> {
            let window = match folder.method() {
                Method::Lzx(window) => 1u64 << window,
                _ => 0,
            };
            // Before it is allocated.
            let memory = window + 128 * 1024;
            let charge = budget
                .map(|b| b.charge(memory, Some(&|| caller.gone())))
                .transpose()?;
            let state = match folder.method() {
                Method::Stored => State::Stored,
                Method::MsZip => State::MsZip(Box::default(), vec![0; 2 * BLOCK], 0),
                Method::Lzx(window) => State::Lzx(Box::new(Lzxd::new(match window {
                    15 => WindowSize::KB32,
                    16 => WindowSize::KB64,
                    17 => WindowSize::KB128,
                    18 => WindowSize::KB256,
                    19 => WindowSize::KB512,
                    20 => WindowSize::MB1,
                    _ => WindowSize::MB2,
                }))),
                Method::Quantum | Method::Unknown => {
                    return Err(io::Error::other(folder.unreadable().unwrap_or_default()));
                }
            };
            Ok(Unpack {
                input,
                folder,
                done: 0,
                state,
                packed: Vec::new(),
                block: Vec::new(),
                used: 0,
                memory,
                _charge: charge,
            })
        }

        fn next_block(&mut self) -> io::Result<()> {
            let mut h = [0u8; 8 + 255];
            let h = &mut h[..8 + usize::from(self.folder.reserved)];
            self.input.read_exact(h)?;
            let sum = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
            let packed = usize::from(u16::from_le_bytes([h[4], h[5]]));
            let size = usize::from(u16::from_le_bytes([h[6], h[7]]));
            // One of size 0 goes on in the next cabinet of a set.
            if size == 0 || size > BLOCK || packed > MAX_PACKED {
                return Err(bad(format!("a block of {packed} bytes for {size}")));
            }
            self.packed.resize(packed, 0);
            self.input.read_exact(&mut self.packed)?;
            // What is reserved counts (cabextract leaves it out; the format,
            // 7-Zip and libarchive do not).
            if sum != 0 && checksum(&h[4..], checksum(&self.packed, 0)) != sum {
                return Err(bad("a block\u{2019}s checksum is wrong"));
            }
            self.used = 0;
            self.block.clear();
            match &mut self.state {
                State::Stored => self.block.extend_from_slice(&self.packed),
                State::MsZip(inflate, buf, have) => {
                    let data = self
                        .packed
                        .strip_prefix(b"CK")
                        .ok_or_else(|| bad("not an MSZIP block"))?;
                    inflate.init();
                    let (status, _, n) = decompress(
                        inflate,
                        data,
                        &mut buf[..*have + size],
                        *have,
                        // It refuses to look back further than there is.
                        TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
                    );
                    if status != TINFLStatus::Done {
                        return Err(bad(format!("a block does not unpack ({status:?})")));
                    }
                    let end = *have + n;
                    self.block.extend_from_slice(&buf[*have..end]);
                    let keep = end.min(BLOCK);
                    buf.copy_within(end - keep..end, 0);
                    *have = keep;
                }
                State::Lzx(lzx) => {
                    let packed = &self.packed;
                    let block = &mut self.block;
                    let r = guarded(|| {
                        let data = lzx.decompress_next(packed, size)?;
                        block.extend_from_slice(data);
                        Ok(())
                    });
                    r.map_err(bad)?;
                }
            }
            if self.block.len() != size {
                return Err(bad(format!(
                    "a block has {} bytes instead of {size}",
                    self.block.len()
                )));
            }
            self.done += 1;
            Ok(())
        }
    }

    impl<R: Read + Send> Decode for Unpack<R> {
        fn decode(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.used == self.block.len() {
                if self.done == self.folder.blocks {
                    return Ok(0);
                }
                self.next_block()?;
            }
            let n = (self.block.len() - self.used).min(out.len());
            out[..n].copy_from_slice(&self.block[self.used..self.used + n]);
            self.used += n;
            Ok(n)
        }

        fn input_pos(&self) -> u64 {
            self.input.offset()
        }

        fn memory(&self) -> u64 {
            self.memory
        }
    }

    /// The cabinet's own sum: little-endian words, the bytes that are left
    /// the other way round.
    pub(super) fn checksum(data: &[u8], seed: u32) -> u32 {
        let words = data.chunks_exact(4);
        let rest = words.remainder().iter();
        let rest = rest.fold(0u32, |n, &b| n << 8 | u32::from(b));
        words.fold(seed, |n, w| {
            n ^ u32::from_le_bytes([w[0], w[1], w[2], w[3]])
        }) ^ rest
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_panic_of_the_decoder_is_an_error() {
            let e = guarded(|| panic!("a mistake in the decoder")).unwrap_err();
            assert_eq!(e, "the LZX data makes no sense");
        }

        /// A reader that is gone does not wait for memory.
        #[test]
        fn nobody_waits_for_a_reader_that_is_gone() {
            let budget = MemBudget::new(1);
            let _held = budget.charge(1, None).unwrap();
            let caller = Caller::default();
            caller.set(&Arc::new(std::sync::atomic::AtomicBool::new(true)));
            let folder = Folder {
                method: 15 << 8 | 3,
                blocks: 1,
                reserved: 0,
            };
            let input = InBuf::new(io::empty(), 0);
            let Err(e) = Unpack::new(input, folder, Some(budget), caller) else {
                panic!("it has no memory");
            };
            assert!(e.to_string().contains("abandoned"), "{e}");
        }
    }
}
