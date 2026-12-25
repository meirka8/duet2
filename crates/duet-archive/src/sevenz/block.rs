// SPDX-License-Identifier: MIT
//! What a 7z archive's blocks need to be read: methods, memory, passwords.
//!
//! A *block* ("folder" in 7-Zip's sources) is one compressed stream that
//! holds one file or, in a solid archive, many. It can only be decoded from
//! its start.

use duet_types::{ErrorKind, Result, VfsError};
use sevenz_rust2::{Archive, Block, Coder, EncoderMethod};

/// The most memory one block's decoder may need: 1 GiB dictionaries work.
/// `7z` itself makes 64 to 256 MiB ones unless told otherwise.
pub const MAX_BLOCK_MEMORY: u64 = 1152 << 20;

/// The window zstd frames may ask for. Unlike the other methods' it is not
/// in the header, so this much is charged for every zstd coder. (128 MiB is
/// what `zstd` itself accepts without `--long`.)
const ZSTD_WINDOW: u64 = 128 << 20;

/// The most coders (methods and filters in a row) one block may have. Each
/// is another pass over every byte. 7-Zip's longest chain is that of an
/// encrypted executable: BCJ2, a compressor for three of its four streams,
/// and AES for each.
pub const MAX_CODERS: usize = 8;

/// Fixed buffers on top of the dictionaries: the container windows, BCJ2's
/// inputs, the chunk under way.
const BUFFERS: u64 = 2 << 20;

/// Bytes before the packed streams.
pub(super) const SIGNATURE_HEADER: u64 = 32;

/// One block, as far as Duet needs to know it.
#[derive(Debug, Clone)]
pub(super) struct BlockInfo {
    /// Its data is encrypted (7zAES).
    pub(super) encrypted: bool,
    /// A method Duet cannot decode, by name.
    pub(super) unsupported: Option<Box<str>>,
    /// Coders its data passes through.
    pub(super) coders: usize,
    /// Different keys its AES coders derive from the password. Each can take
    /// most of a second, which nothing interrupts.
    keys: usize,
    /// Two methods that compress, one on top of the other.
    twice: Option<(&'static str, &'static str)>,
    /// What all its coders put out together, as declared.
    pub(super) through: u64,
    /// Decoder memory, at most.
    pub(super) memory: u64,
    /// Where the data is when it is neither compressed nor encrypted.
    pub(super) stored_at: Option<u64>,
    /// Bytes it unpacks to.
    pub(super) unpacked: u64,
    /// Bytes it takes in the archive.
    pub(super) packed: u64,
}

const LISTED: &[&[u8]] = &[
    EncoderMethod::ID_COPY,
    EncoderMethod::ID_LZMA,
    EncoderMethod::ID_LZMA2,
    EncoderMethod::ID_PPMD,
    EncoderMethod::ID_BZIP2,
    EncoderMethod::ID_ZSTD,
    EncoderMethod::ID_BCJ_X86,
    EncoderMethod::ID_BCJ2,
    EncoderMethod::ID_BCJ_ARM,
    EncoderMethod::ID_BCJ_ARM64,
    EncoderMethod::ID_BCJ_ARM_THUMB,
    EncoderMethod::ID_BCJ_PPC,
    EncoderMethod::ID_BCJ_IA64,
    EncoderMethod::ID_BCJ_SPARC,
    EncoderMethod::ID_BCJ_RISCV,
    EncoderMethod::ID_DELTA,
    EncoderMethod::ID_AES256_SHA256,
];

/// Methods that compress, by name. None may be fed by another one, directly
/// or through others: `Block`s that are, are refused.
///
/// Each can take in much more than it gives out. zstd has empty frames and
/// blocks, and bzip2 code lengths that go up and down for ever: no output at
/// all. LZMA2 has chunks of a single byte, which take 4 to 12 bytes, and the
/// others can be made to pack badly too. Fed by the file, that is bounded by
/// its size, and a read nobody waits for ends there. Fed by another of them
/// it is not: a chain multiplies it, and a decoder in the middle cannot be
/// stopped. 1.3 MiB of LZMA2 six times over kept a processor core busy for
/// minutes after the reader and the mount were gone.
///
/// The filters and AES give out as much as they take, and BCJ2 has its
/// compressed streams beside each other. To be gone through again when
/// Duet gets another method (Brotli and LZ4 belong here).
const COMPRESSING: &[(&[u8], &str)] = &[
    (EncoderMethod::ID_LZMA, "LZMA"),
    (EncoderMethod::ID_LZMA2, "LZMA2"),
    (EncoderMethod::ID_PPMD, "PPMd"),
    (EncoderMethod::ID_BZIP2, "BZip2"),
    (EncoderMethod::ID_ZSTD, "zstd"),
];

/// The coders whose output coder `at` reads.
fn feeders(block: &Block, at: usize) -> impl Iterator<Item = usize> + '_ {
    // Streams are numbered through the block, in the coders' order.
    let before = |n: fn(&Coder) -> u64, i: usize| -> u64 { block.coders[..i].iter().map(n).sum() };
    let first = before(Coder::num_in_streams, at);
    let inputs = first..first + block.coders[at].num_in_streams();
    block
        .bind_pairs()
        .filter(move |(input, _)| inputs.contains(input))
        .filter_map(move |(_, output)| {
            (0..block.coders.len()).find(|&i| {
                let first = before(Coder::num_out_streams, i);
                (first..first + block.coders[i].num_out_streams()).contains(&output)
            })
        })
}

/// Two [`COMPRESSING`] methods of which the second feeds the first, directly
/// or through others: in the order they were applied.
fn compressed_twice(block: &Block) -> Option<(&'static str, &'static str)> {
    let compressing = |i: usize| {
        let id = block.coders[i].encoder_method_id();
        let found = COMPRESSING.iter().find(|(m, _)| *m == id);
        found.map(|(_, name)| *name)
    };
    (0..block.coders.len()).find_map(|at| {
        let first = compressing(at)?;
        let mut seen = vec![false; block.coders.len()];
        let mut next: Vec<usize> = feeders(block, at).collect();
        while let Some(i) = next.pop() {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            if let Some(second) = compressing(i) {
                return Some((first, second));
            }
            next.extend(feeders(block, i));
        }
        None
    })
}

/// The method's name for a message: never text from the archive.
fn method_name(id: &[u8]) -> Box<str> {
    const DEFLATE64: &[u8] = &[4, 1, 9];
    if id == DEFLATE64 {
        return "Deflate64".into();
    }
    match EncoderMethod::by_id(id) {
        Some(m) => m.name().into(),
        None => {
            use std::fmt::Write as _;
            let mut s = String::from("number ");
            for b in id.iter().take(16) {
                let _ = write!(s, "{b:02x}");
            }
            s.into()
        }
    }
}

fn le32(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map_or(0, |b| u64::from(u32::from_le_bytes(b)))
}

/// Memory one coder's dictionary or model takes. `unpacked` is what the
/// coder puts out: LZMA keeps no more of a dictionary than that.
fn dictionary(coder: &Coder, unpacked: u64) -> u64 {
    let props = coder.properties();
    let lzma = |dict: u64| dict.min(unpacked).max(4096);
    match coder.encoder_method_id() {
        id if id == EncoderMethod::ID_LZMA => {
            // The first byte holds lc + 9 * (lp + 5 * pb); the probability
            // model has 0x300 << (lc + lp) 16-bit entries.
            let d = props.first().copied().unwrap_or(0) % 45;
            let model = (0x300u64 * 2) << (d % 9 + d / 9);
            lzma(le32(props, 1)) + model + (64 << 10)
        }
        id if id == EncoderMethod::ID_LZMA2 => {
            let bits = u64::from(props.first().copied().unwrap_or(0) & 63).min(40);
            let dict = (2 | (bits & 1)) << (bits / 2 + 11);
            lzma(dict) + (256 << 10)
        }
        id if id == EncoderMethod::ID_PPMD => le32(props, 1) + (64 << 10),
        id if id == EncoderMethod::ID_BZIP2 => 4 << 20,
        id if id == EncoderMethod::ID_ZSTD => ZSTD_WINDOW,
        _ => 0,
    }
}

/// What an AES coder derives its key from, besides the password: the work
/// factor and the salt.
fn key_of(coder: &Coder) -> (u8, &[u8]) {
    let p = coder.properties();
    let (a, b) = (
        p.first().copied().unwrap_or(0),
        p.get(1).copied().unwrap_or(0),
    );
    let salt = usize::from(a >> 7) + usize::from(b >> 4);
    (a & 0x3f, p.get(2..2 + salt).unwrap_or_default())
}

impl BlockInfo {
    /// `index` is `block`'s in `archive`.
    pub(super) fn of(archive: &Archive, index: usize, block: &Block) -> BlockInfo {
        let first = archive
            .stream_map
            .block_first_pack_stream_index()
            .get(index)
            .copied()
            .unwrap_or(0);
        let packed = archive
            .pack_sizes()
            .iter()
            .skip(first)
            .take(block.packed_streams().len())
            .fold(0u64, |sum, n| sum.saturating_add(*n));
        let unpacked = block.get_unpack_size();
        let stored = match block.coders.as_slice() {
            [only] => only.encoder_method_id() == EncoderMethod::ID_COPY,
            _ => false,
        };
        let stored_at = archive
            .stream_map
            .pack_stream_offsets()
            .get(first)
            .filter(|_| stored)
            .and_then(|at| {
                at.checked_add(archive.pack_pos())?
                    .checked_add(SIGNATURE_HEADER)
            });
        let memory = block
            .coders
            .iter()
            .map(|c| dictionary(c, block.get_unpack_size_for_coder(c)))
            .fold(BUFFERS, u64::saturating_add);
        let mut keys: Vec<_> = block
            .coders
            .iter()
            .filter(|c| c.encoder_method_id() == EncoderMethod::ID_AES256_SHA256)
            .map(key_of)
            .collect();
        keys.sort_unstable();
        keys.dedup();
        BlockInfo {
            encrypted: !keys.is_empty(),
            coders: block.coders.len(),
            keys: keys.len(),
            twice: compressed_twice(block),
            through: block
                .coders
                .iter()
                .map(|c| block.get_unpack_size_for_coder(c))
                .fold(0, u64::saturating_add),
            unsupported: block
                .coders
                .iter()
                .map(Coder::encoder_method_id)
                .find(|id| !LISTED.contains(id))
                .map(method_name),
            memory,
            stored_at,
            unpacked,
            packed,
        }
    }

    /// Fails if Duet cannot decode the block, whatever the password.
    pub(super) fn check(&self) -> Result<()> {
        let message = if let Some(name) = &self.unsupported {
            format!(
                "it is compressed with {name}, a method Duet can\u{2019}t unpack in 7z archives"
            )
        } else if self.coders > MAX_CODERS {
            format!(
                "it is packed with {} methods in a row, more than the {MAX_CODERS} Duet allows",
                self.coders
            )
        } else if let Some((first, second)) = self.twice {
            format!(
                "it is compressed twice, with {first} and then with {second}. Duet doesn\u{2019}t \
                 unpack that: a small archive could keep the computer busy for hours"
            )
        } else if self.keys > 1 {
            "it needs several keys made from the password at once, which no ordinary 7z archive \
             does, and which Duet doesn\u{2019}t allow"
                .into()
        } else if self.memory > MAX_BLOCK_MEMORY {
            format!(
                "unpacking it takes {} MiB of memory, more than the {} MiB Duet allows",
                self.memory >> 20,
                MAX_BLOCK_MEMORY >> 20
            )
        } else {
            return Ok(());
        };
        Err(Box::new(VfsError::new(ErrorKind::Fatal, message)))
    }

    /// What all coders together put out for the block's first `end` bytes:
    /// each its part of what it is declared to, whatever the last one makes
    /// of that.
    pub(super) fn work(&self, end: u64) -> u64 {
        let all = u128::from(end) * u128::from(self.through);
        let part = all.div_ceil(u128::from(self.unpacked.max(1)));
        u64::try_from(part).unwrap_or(u64::MAX).max(end)
    }

    /// The limit handed to the decoder, for each dictionary: what
    /// [`dictionary`] made of the header, so the two cannot disagree by
    /// much without the decoder refusing.
    pub(super) fn limit_kb(&self) -> usize {
        usize::try_from(self.memory.div_ceil(1024)).unwrap_or(usize::MAX >> 10)
    }
}
