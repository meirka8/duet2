// SPDX-License-Identifier: MIT
//! Pure parsing of tar's 512-byte headers, PAX extended records and sparse
//! maps: no I/O, every length checked, nothing allocated that a field asks
//! for (the caller bounds what it reads before handing it here).
//!
//! Formats understood: v7, POSIX ustar (`prefix` + `name`), GNU
//! (`ustar  \0`, base-256 numbers, `L`/`K` long names, old `S` sparse
//! headers), and POSIX.1-2001 PAX (`x`/`g` records; GNU sparse 0.0, 0.1
//! and 1.0 in PAX form).

use std::fmt;

use duet_types::Timestamp;

/// A tar block.
pub const BLOCK: usize = 512;

/// Why a header (or a record in one) is unusable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderError {
    /// The stored checksum does not match the header's bytes.
    Checksum { stored: u64, computed: u64 },
    /// A numeric field is not octal / base-256, or overflows.
    BadNumber { field: &'static str },
    /// A PAX record is malformed.
    BadPax(&'static str),
    /// A sparse map is malformed (unsorted, overlapping, past the size).
    BadSparse(&'static str),
}

impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HeaderError::Checksum { stored, computed } => write!(
                f,
                "header checksum mismatch (stored {stored}, computed {computed}): corrupt or \
                 not a tar archive"
            ),
            HeaderError::BadNumber { field } => {
                write!(f, "the header's {field} field is not a valid number")
            }
            HeaderError::BadPax(why) => write!(f, "malformed PAX extended header: {why}"),
            HeaderError::BadSparse(why) => write!(f, "malformed sparse map: {why}"),
        }
    }
}

/// Which header layout a block uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    V7,
    Ustar,
    Gnu,
}

/// The fields of one header block, raw names included.
#[derive(Debug, Clone)]
pub struct Header {
    /// `name`, or `prefix/name` for ustar; bytes up to the first NUL.
    pub name: Vec<u8>,
    pub linkname: Vec<u8>,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// The size field: bytes of data that follow the header.
    pub size: u64,
    pub mtime: i64,
    pub typeflag: u8,
    /// GNU `S` headers: the sparse entries in this block, whether an
    /// extension block follows, and the file's real size.
    pub gnu_sparse: Option<GnuSparse>,
}

/// The sparse part of an old-GNU `S` header.
#[derive(Debug, Clone, Default)]
pub struct GnuSparse {
    pub entries: Vec<(u64, u64)>,
    pub extended: bool,
    pub real_size: u64,
}

/// Bytes up to the first NUL.
fn cstr(b: &[u8]) -> &[u8] {
    match b.iter().position(|&c| c == 0) {
        Some(i) => &b[..i],
        None => b,
    }
}

/// A numeric field: octal ASCII (leading spaces, terminated by NUL or
/// space), or GNU base-256 (high bit of the first byte set; `0xff` is
/// negative).
pub fn number(field: &[u8], name: &'static str) -> Result<i128, HeaderError> {
    let bad = || HeaderError::BadNumber { field: name };
    let Some(&first) = field.first() else {
        return Ok(0);
    };
    if first & 0x80 != 0 {
        // Base-256, big-endian; a first byte of 0xff marks a negative
        // number in two's complement over the whole field.
        if field.len() > 15 {
            return Err(bad());
        }
        let negative = first == 0xff;
        let mut u: u128 = 0;
        for (i, &b) in field.iter().enumerate() {
            let b = if i == 0 && !negative { b & 0x7f } else { b };
            u = (u << 8) | u128::from(b);
        }
        let v = if negative {
            u as i128 - (1i128 << (8 * field.len()))
        } else {
            u as i128
        };
        if v.unsigned_abs() > u128::from(u64::MAX) {
            return Err(bad());
        }
        return Ok(v);
    }
    let mut i = 0;
    while i < field.len() && field[i] == b' ' {
        i += 1;
    }
    let mut v: i128 = 0;
    while i < field.len() {
        let c = field[i];
        match c {
            b'0'..=b'7' => {
                v = v.checked_mul(8).ok_or_else(bad)? + i128::from(c - b'0');
                if v > i128::from(u64::MAX) {
                    return Err(bad());
                }
            }
            0 | b' ' => break,
            _ => return Err(bad()),
        }
        i += 1;
    }
    // After the terminator only NULs and spaces may follow.
    if field[i..].iter().any(|&c| c != 0 && c != b' ') {
        return Err(bad());
    }
    Ok(v)
}

fn unsigned(field: &[u8], name: &'static str) -> Result<u64, HeaderError> {
    u64::try_from(number(field, name)?).map_err(|_| HeaderError::BadNumber { field: name })
}

fn small(field: &[u8], name: &'static str) -> Result<u32, HeaderError> {
    // uid/gid/mode: tolerate values past u32 by keeping the low bits, as
    // GNU tar does for ids; but never fail an archive over them.
    Ok(unsigned(field, name)? as u32)
}

/// Whether `block` is all zeros (an end-of-archive marker).
pub fn is_zero(block: &[u8; BLOCK]) -> bool {
    block.iter().all(|&b| b == 0)
}

/// The header's checksum: the stored value must equal the sum of all bytes
/// with the checksum field read as spaces (unsigned, or signed as some old
/// tars computed it).
pub fn checksum_ok(block: &[u8; BLOCK]) -> Result<(), HeaderError> {
    let stored = unsigned(&block[148..156], "checksum")?;
    let mut unsigned_sum: u64 = 0;
    let mut signed_sum: i64 = 0;
    for (i, &b) in block.iter().enumerate() {
        let b = if (148..156).contains(&i) { b' ' } else { b };
        unsigned_sum += u64::from(b);
        signed_sum += i64::from(b as i8);
    }
    if stored == unsigned_sum || i64::try_from(stored).is_ok_and(|s| s == signed_sum) {
        Ok(())
    } else {
        Err(HeaderError::Checksum {
            stored,
            computed: unsigned_sum,
        })
    }
}

/// Parses one non-zero header block.
pub fn parse(block: &[u8; BLOCK]) -> Result<Header, HeaderError> {
    checksum_ok(block)?;
    let magic = &block[257..265];
    let flavor = if magic == b"ustar  \0" {
        Flavor::Gnu
    } else if &magic[..6] == b"ustar\0" || &magic[..6] == b"ustar " {
        Flavor::Ustar
    } else {
        Flavor::V7
    };
    let mut name = cstr(&block[0..100]).to_vec();
    if flavor == Flavor::Ustar {
        let prefix = cstr(&block[345..500]);
        if !prefix.is_empty() {
            let mut full = prefix.to_vec();
            full.push(b'/');
            full.extend_from_slice(&name);
            name = full;
        }
    }
    let typeflag = block[156];
    let size = unsigned(&block[124..136], "size")?;
    let mtime = number(&block[136..148], "mtime")?;
    let mtime = i64::try_from(mtime).map_err(|_| HeaderError::BadNumber { field: "mtime" })?;
    let gnu_sparse = if typeflag == b'S' && flavor == Flavor::Gnu {
        let mut s = GnuSparse {
            entries: Vec::new(),
            extended: block[482] != 0,
            real_size: unsigned(&block[483..495], "realsize")?,
        };
        sparse_entries(&block[386..482], &mut s.entries)?;
        Some(s)
    } else {
        None
    };
    Ok(Header {
        name,
        linkname: cstr(&block[157..257]).to_vec(),
        mode: small(&block[100..108], "mode")?,
        uid: small(&block[108..116], "uid")?,
        gid: small(&block[116..124], "gid")?,
        size,
        mtime,
        typeflag,
        gnu_sparse,
    })
}

/// Old-GNU sparse entries (24 bytes each: offset, numbytes), stopping at
/// the first empty one.
pub fn sparse_entries(area: &[u8], out: &mut Vec<(u64, u64)>) -> Result<(), HeaderError> {
    for e in area.chunks_exact(24) {
        if e[0] == 0 {
            break;
        }
        out.push((
            unsigned(&e[..12], "sparse offset")?,
            unsigned(&e[12..], "sparse numbytes")?,
        ));
    }
    Ok(())
}

/// One old-GNU sparse extension block: 21 entries, then the
/// `isextended` flag at byte 504.
pub fn sparse_extension(
    block: &[u8; BLOCK],
    out: &mut Vec<(u64, u64)>,
) -> Result<bool, HeaderError> {
    sparse_entries(&block[..504], out)?;
    Ok(block[504] != 0)
}

/// The PAX keys tar cares about, accumulated from `x` (or `g`) records.
#[derive(Debug, Clone, Default)]
pub struct Pax {
    pub path: Option<Vec<u8>>,
    pub linkpath: Option<Vec<u8>>,
    pub size: Option<u64>,
    pub mtime: Option<Timestamp>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub sparse: PaxSparse,
}

/// GNU sparse keys in PAX form.
#[derive(Debug, Clone, Default)]
pub struct PaxSparse {
    pub major: Option<u64>,
    pub minor: Option<u64>,
    /// `GNU.sparse.name`: the file's real name.
    pub name: Option<Vec<u8>>,
    /// `GNU.sparse.realsize` (1.0) or `GNU.sparse.size` (0.x).
    pub real_size: Option<u64>,
    /// 0.0's repeated offset/numbytes pairs, or 0.1's map.
    pub map: Vec<(u64, u64)>,
    /// 0.0: an offset waiting for its numbytes.
    pending_offset: Option<u64>,
}

impl PaxSparse {
    pub fn is_sparse(&self) -> bool {
        self.major.is_some() || self.real_size.is_some() || !self.map.is_empty()
    }
}

fn decimal(v: &[u8], what: &'static str) -> Result<u64, HeaderError> {
    if v.is_empty() || v.len() > 20 || !v.iter().all(u8::is_ascii_digit) {
        return Err(HeaderError::BadPax(what));
    }
    let mut n: u64 = 0;
    for &c in v {
        n = n
            .checked_mul(10)
            .and_then(|n| n.checked_add(u64::from(c - b'0')))
            .ok_or(HeaderError::BadPax(what))?;
    }
    Ok(n)
}

/// A PAX time: `[-]secs[.fraction]`.
fn pax_time(v: &[u8]) -> Result<Timestamp, HeaderError> {
    let (neg, v) = match v.strip_prefix(b"-") {
        Some(rest) => (true, rest),
        None => (false, v),
    };
    let (secs, frac) = match v.iter().position(|&c| c == b'.') {
        Some(i) => (&v[..i], &v[i + 1..]),
        None => (v, &b""[..]),
    };
    let secs = decimal(secs, "mtime")?;
    let secs = i64::try_from(secs).map_err(|_| HeaderError::BadPax("mtime"))?;
    if !frac.iter().all(u8::is_ascii_digit) {
        return Err(HeaderError::BadPax("mtime"));
    }
    let mut nanos: u32 = 0;
    for i in 0..9 {
        nanos = nanos * 10 + frac.get(i).map_or(0, |&c| u32::from(c - b'0'));
    }
    Ok(if neg {
        // -1.25 is 1.25 s before the epoch: secs -2, nanos 0.75e9.
        if nanos == 0 {
            Timestamp { secs: -secs, nanos }
        } else {
            Timestamp {
                secs: -secs - 1,
                nanos: 1_000_000_000 - nanos,
            }
        }
    } else {
        Timestamp { secs, nanos }
    })
}

/// The most sparse-map pairs one PAX `GNU.sparse.map` may hold. The
/// parser bounds the whole record set anyway; this keeps one key from
/// building a huge vector out of a short value like `0,0,0,0,...`.
pub const MAX_SPARSE_ENTRIES: usize = 65_536;

/// Parses PAX records (`"%d %s=%s\n"`, the length counting the whole
/// record) from `data` into `pax`. Later records override earlier ones.
pub fn parse_pax(data: &[u8], pax: &mut Pax) -> Result<(), HeaderError> {
    let mut rest = data;
    while !rest.is_empty() {
        // Trailing NUL padding after the last record (some writers).
        if rest.iter().all(|&b| b == 0) {
            break;
        }
        let space = rest
            .iter()
            .take(21)
            .position(|&c| c == b' ')
            .ok_or(HeaderError::BadPax("a record has no length"))?;
        let len = decimal(&rest[..space], "record length")?;
        let len = usize::try_from(len).map_err(|_| HeaderError::BadPax("record length"))?;
        if len <= space + 1 || len > rest.len() {
            return Err(HeaderError::BadPax(
                "a record's length is out of range of the header",
            ));
        }
        let record = &rest[space + 1..len];
        rest = &rest[len..];
        let Some(record) = record.strip_suffix(b"\n") else {
            return Err(HeaderError::BadPax("a record does not end in a newline"));
        };
        let eq = record
            .iter()
            .position(|&c| c == b'=')
            .ok_or(HeaderError::BadPax("a record has no '='"))?;
        let (key, value) = (&record[..eq], &record[eq + 1..]);
        apply(key, value, pax)?;
    }
    Ok(())
}

fn apply(key: &[u8], value: &[u8], pax: &mut Pax) -> Result<(), HeaderError> {
    match key {
        b"path" => pax.path = Some(value.to_vec()),
        b"linkpath" => pax.linkpath = Some(value.to_vec()),
        b"size" => pax.size = Some(decimal(value, "size")?),
        b"mtime" => pax.mtime = Some(pax_time(value)?),
        b"uid" => pax.uid = Some(decimal(value, "uid")? as u32),
        b"gid" => pax.gid = Some(decimal(value, "gid")? as u32),
        b"GNU.sparse.major" => pax.sparse.major = Some(decimal(value, "GNU.sparse.major")?),
        b"GNU.sparse.minor" => pax.sparse.minor = Some(decimal(value, "GNU.sparse.minor")?),
        b"GNU.sparse.name" => pax.sparse.name = Some(value.to_vec()),
        b"GNU.sparse.realsize" | b"GNU.sparse.size" => {
            pax.sparse.real_size = Some(decimal(value, "GNU.sparse.realsize")?)
        }
        b"GNU.sparse.offset" => {
            pax.sparse.pending_offset = Some(decimal(value, "GNU.sparse.offset")?);
        }
        b"GNU.sparse.numbytes" => {
            let off = pax
                .sparse
                .pending_offset
                .take()
                .ok_or(HeaderError::BadPax("GNU.sparse.numbytes without an offset"))?;
            if pax.sparse.map.len() >= MAX_SPARSE_ENTRIES {
                return Err(HeaderError::BadSparse("too many sparse entries"));
            }
            pax.sparse
                .map
                .push((off, decimal(value, "GNU.sparse.numbytes")?));
        }
        b"GNU.sparse.map" => {
            pax.sparse.map.clear();
            if value.is_empty() {
                return Ok(());
            }
            let mut nums = value.split(|&c| c == b',');
            while let Some(off) = nums.next() {
                let len = nums
                    .next()
                    .ok_or(HeaderError::BadSparse("GNU.sparse.map has an odd count"))?;
                if pax.sparse.map.len() >= MAX_SPARSE_ENTRIES {
                    return Err(HeaderError::BadSparse("too many sparse entries"));
                }
                pax.sparse.map.push((
                    decimal(off, "GNU.sparse.map")?,
                    decimal(len, "GNU.sparse.map")?,
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

/// One stretch of a sparse file's data: `len` bytes at `logical` in the
/// file, stored at `stored` within the member's data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    pub logical: u64,
    pub stored: u64,
    pub len: u64,
}

/// Validates a sparse map (`(offset, numbytes)` pairs) for a file of
/// `real_size` bytes whose stored data is `stored_size` bytes, and turns it
/// into chunks (empty ones dropped). Entries must be in order and must not
/// overlap; together they must account for exactly the stored bytes.
pub fn sparse_chunks(
    map: &[(u64, u64)],
    real_size: u64,
    stored_size: u64,
) -> Result<Vec<Chunk>, HeaderError> {
    let mut out = Vec::new();
    let mut end = 0u64;
    let mut stored = 0u64;
    for &(off, len) in map {
        if off < end {
            return Err(HeaderError::BadSparse(
                "entries overlap or are out of order",
            ));
        }
        let e = off
            .checked_add(len)
            .ok_or(HeaderError::BadSparse("an entry overflows"))?;
        if e > real_size {
            return Err(HeaderError::BadSparse("an entry lies past the file's size"));
        }
        if len > 0 {
            out.push(Chunk {
                logical: off,
                stored,
                len,
            });
        }
        stored = stored
            .checked_add(len)
            .ok_or(HeaderError::BadSparse("the entries overflow"))?;
        end = e;
    }
    if stored != stored_size {
        return Err(HeaderError::BadSparse(
            "the entries do not add up to the stored data",
        ));
    }
    Ok(out)
}

/// Rounds `n` up to a whole number of blocks.
pub fn padded(n: u64) -> Option<u64> {
    n.checked_add(BLOCK as u64 - 1)
        .map(|v| v & !(BLOCK as u64 - 1))
}

/// Builds a valid header block (tests and probes of our own fixtures).
#[cfg(test)]
pub(crate) fn test_block(name: &[u8], size: u64, typeflag: u8) -> [u8; BLOCK] {
    let mut b = [0u8; BLOCK];
    b[..name.len()].copy_from_slice(name);
    b[100..107].copy_from_slice(b"0000644");
    b[108..115].copy_from_slice(b"0001750");
    b[116..123].copy_from_slice(b"0001750");
    let s = format!("{size:011o}");
    b[124..135].copy_from_slice(s.as_bytes());
    b[136..147].copy_from_slice(b"14524770000");
    b[156] = typeflag;
    b[257..263].copy_from_slice(b"ustar\0");
    b[263..265].copy_from_slice(b"00");
    seal(&mut b);
    b
}

/// Writes the checksum field for `b`.
#[cfg(test)]
pub(crate) fn seal(b: &mut [u8; BLOCK]) {
    b[148..156].copy_from_slice(b"        ");
    let sum: u64 = b.iter().map(|&c| u64::from(c)).sum();
    let s = format!("{sum:06o}\0 ");
    b[148..156].copy_from_slice(s.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn octal_and_base256_numbers() {
        assert_eq!(number(b"0000644\0", "m").unwrap(), 0o644);
        assert_eq!(number(b"  644 \0", "m").unwrap(), 0o644);
        assert_eq!(number(b"\0\0\0\0", "m").unwrap(), 0);
        assert!(number(b"12x4", "m").is_err());
        assert!(number(b"12 4", "m").is_err(), "digits after the terminator");
        let mut big = [0u8; 12];
        big[0] = 0x80;
        big[4..].copy_from_slice(&(1u64 << 40).to_be_bytes());
        assert_eq!(number(&big, "size").unwrap(), 1 << 40);
        // -1 in base-256.
        assert_eq!(number(&[0xff; 12], "mtime").unwrap(), -1);
        // Past 64 bits of magnitude.
        let mut huge = [0xffu8; 12];
        huge[0] = 0x80;
        assert!(number(&huge, "size").is_err());
        assert!(number(b"77777777777777777777777", "size").is_err());
    }

    #[test]
    fn checksums_are_verified() {
        let mut b = test_block(b"a.txt", 5, b'0');
        assert!(parse(&b).is_ok());
        b[0] = b'b';
        assert!(matches!(parse(&b), Err(HeaderError::Checksum { .. })));
    }

    #[test]
    fn ustar_prefix_joins_the_name() {
        let mut b = test_block(b"file", 0, b'0');
        b[345..348].copy_from_slice(b"dir");
        seal(&mut b);
        assert_eq!(parse(&b).unwrap().name, b"dir/file");
    }

    #[test]
    fn pax_records_parse_and_bound_their_lengths() {
        let mut p = Pax::default();
        parse_pax(
            b"16 path=a/b/c.d\n18 size=123456789\n22 mtime=17.000000123\n",
            &mut p,
        )
        .unwrap();
        assert_eq!(p.path.as_deref(), Some(&b"a/b/c.d"[..]));
        assert_eq!(p.size, Some(123_456_789));
        assert_eq!(
            p.mtime,
            Some(Timestamp {
                secs: 17,
                nanos: 123
            })
        );
        for bad in [
            &b"99999999999 path=x\n"[..],
            b"5 a=b\n",
            b"x path=y\n",
            b"9 path=x",
            b"10 pathxyz\n",
            b"18446744073709551616 path=x\n",
            b"12 size=-1\n",
        ] {
            assert!(parse_pax(bad, &mut Pax::default()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn negative_pax_times() {
        assert_eq!(
            pax_time(b"-1.25").unwrap(),
            Timestamp {
                secs: -2,
                nanos: 750_000_000
            }
        );
    }

    #[test]
    fn sparse_maps_are_validated() {
        let c = sparse_chunks(&[(0, 10), (100, 5), (200, 0)], 200, 15).unwrap();
        assert_eq!(
            c,
            vec![
                Chunk {
                    logical: 0,
                    stored: 0,
                    len: 10
                },
                Chunk {
                    logical: 100,
                    stored: 10,
                    len: 5
                }
            ]
        );
        assert!(sparse_chunks(&[(10, 10), (5, 1)], 100, 11).is_err());
        assert!(sparse_chunks(&[(0, 10)], 5, 10).is_err());
        assert!(sparse_chunks(&[(0, 10)], 100, 9).is_err());
        assert!(sparse_chunks(&[(u64::MAX, 2)], u64::MAX, 2).is_err());
    }

    proptest! {
        #[test]
        fn arbitrary_blocks_never_panic(bytes in proptest::collection::vec(any::<u8>(), BLOCK)) {
            let b: [u8; BLOCK] = bytes.try_into().unwrap();
            let _ = parse(&b);
        }

        #[test]
        fn sealed_arbitrary_blocks_never_panic(
            bytes in proptest::collection::vec(any::<u8>(), BLOCK)
        ) {
            let mut b: [u8; BLOCK] = bytes.try_into().unwrap();
            seal(&mut b);
            let _ = parse(&b);
        }

        #[test]
        fn arbitrary_pax_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..300)) {
            let _ = parse_pax(&bytes, &mut Pax::default());
        }

        #[test]
        fn pax_shaped_records_never_panic(
            recs in proptest::collection::vec(("[0-9]{1,4}", "[a-zA-Z.]{0,20}", "[0-9,.-]{0,30}"), 0..8)
        ) {
            let mut data = Vec::new();
            for (len, k, v) in recs {
                data.extend_from_slice(format!("{len} {k}={v}\n").as_bytes());
            }
            let _ = parse_pax(&data, &mut Pax::default());
        }

        #[test]
        fn sparse_chunks_never_panic(
            map in proptest::collection::vec((any::<u64>(), any::<u64>()), 0..20),
            real in any::<u64>(),
            stored in any::<u64>(),
        ) {
            if let Ok(chunks) = sparse_chunks(&map, real, stored) {
                let mut end = 0;
                for c in chunks {
                    prop_assert!(c.logical >= end);
                    end = c.logical + c.len;
                    prop_assert!(end <= real);
                }
            }
        }
    }
}
