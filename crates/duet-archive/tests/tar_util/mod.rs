// SPDX-License-Identifier: MIT
//! Tar fixtures: a small hand-written tar writer (so hostile tests can put
//! anything in a header), compressors for every codec in the family, and
//! the conformance backends serving a tar through the mount table.

#![allow(dead_code)]

use std::io::Write;
use std::num::NonZeroU64;

use async_trait::async_trait;
use duet_archive::ArchiveLimits;
use duet_types::{Caps, UnixPathBuf, VPath};
use duet_vfs::conformance::{Features, Mounted, ReadOnlyBackend, Tree, TreeEntry};
use duet_vfs::memfs::MemFs;

use crate::common::{World, keep, nested, vp};

pub const BLOCK: usize = 512;

/// Writes the checksum field.
pub fn seal(b: &mut [u8; BLOCK]) {
    b[148..156].copy_from_slice(b"        ");
    let sum: u64 = b.iter().map(|&c| u64::from(c)).sum();
    b[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

/// A ustar header block. Names longer than 100 bytes are cut (use
/// [`TarW::pax`] or [`TarW::gnu_long`] for those).
pub fn block(name: &[u8], size: u64, typeflag: u8, link: &[u8]) -> [u8; BLOCK] {
    let mut b = [0u8; BLOCK];
    let n = name.len().min(100);
    b[..n].copy_from_slice(&name[..n]);
    b[100..107].copy_from_slice(b"0000644");
    b[108..115].copy_from_slice(b"0001750");
    b[116..123].copy_from_slice(b"0001750");
    b[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
    b[136..147].copy_from_slice(b"14524770000");
    b[156] = typeflag;
    let l = link.len().min(100);
    b[157..157 + l].copy_from_slice(&link[..l]);
    b[257..263].copy_from_slice(b"ustar\0");
    b[263..265].copy_from_slice(b"00");
    seal(&mut b);
    b
}

/// One PAX record, its length prefix computed.
pub fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
    let body = key.len() + value.len() + 3;
    let mut len = body + 1;
    while len != body + len.to_string().len() {
        len = body + len.to_string().len();
    }
    let mut r = format!("{len} {key}=").into_bytes();
    r.extend_from_slice(value);
    r.push(b'\n');
    assert_eq!(r.len(), len);
    r
}

/// A tar stream, built member by member.
#[derive(Default)]
pub struct TarW {
    pub out: Vec<u8>,
}

impl TarW {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn raw(&mut self, b: &[u8; BLOCK]) -> &mut Self {
        self.out.extend_from_slice(b);
        self
    }

    /// `data`, padded to a block.
    pub fn data(&mut self, data: &[u8]) -> &mut Self {
        self.out.extend_from_slice(data);
        let pad = (BLOCK - data.len() % BLOCK) % BLOCK;
        self.out.resize(self.out.len() + pad, 0);
        self
    }

    pub fn entry(&mut self, name: &[u8], typeflag: u8, link: &[u8], data: &[u8]) -> &mut Self {
        if name.len() > 100 || link.len() > 100 {
            let mut recs = vec![("path", name.to_vec())];
            if !link.is_empty() {
                recs.push(("linkpath", link.to_vec()));
            }
            let recs: Vec<(&str, &[u8])> = recs.iter().map(|(k, v)| (*k, v.as_slice())).collect();
            self.pax(&recs);
        }
        self.raw(&block(name, data.len() as u64, typeflag, link));
        self.data(data)
    }

    pub fn file(&mut self, name: &str, data: &[u8]) -> &mut Self {
        self.entry(name.as_bytes(), b'0', b"", data)
    }

    pub fn dir(&mut self, name: &str) -> &mut Self {
        self.entry(name.as_bytes(), b'5', b"", b"")
    }

    pub fn symlink(&mut self, name: &str, target: &str) -> &mut Self {
        self.entry(name.as_bytes(), b'2', target.as_bytes(), b"")
    }

    pub fn hardlink(&mut self, name: &str, target: &str) -> &mut Self {
        self.entry(name.as_bytes(), b'1', target.as_bytes(), b"")
    }

    /// A PAX `x` header with these records (the next member uses them).
    pub fn pax(&mut self, records: &[(&str, &[u8])]) -> &mut Self {
        let mut data = Vec::new();
        for (k, v) in records {
            data.extend(pax_record(k, v));
        }
        self.raw(&block(b"././@PaxHeader", data.len() as u64, b'x', b""));
        self.data(&data)
    }

    /// A GNU `L` (name) or `K` (link) header.
    pub fn gnu_long(&mut self, typeflag: u8, value: &[u8]) -> &mut Self {
        let mut v = value.to_vec();
        v.push(0);
        let mut b = block(b"././@LongLink", v.len() as u64, typeflag, b"");
        b[257..265].copy_from_slice(b"ustar  \0");
        seal(&mut b);
        self.raw(&b);
        self.data(&v)
    }

    /// The two zero blocks that end an archive.
    pub fn finish(&mut self) -> Vec<u8> {
        self.out.resize(self.out.len() + 2 * BLOCK, 0);
        std::mem::take(&mut self.out)
    }
}

/// The conformance tree as a tar (files, explicit directories, symlinks
/// as absolute in-archive targets).
pub fn tree_tar(tree: &Tree) -> Vec<u8> {
    let mut w = TarW::new();
    for e in &tree.entries {
        match e {
            TreeEntry::File { path, contents } => {
                w.file(path, contents);
            }
            TreeEntry::Dir { path } => {
                w.dir(&format!("{path}/"));
            }
            TreeEntry::Symlink { path, target } => {
                w.symlink(path, &format!("/{target}"));
            }
        }
    }
    w.finish()
}

/// A compression of a tar stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comp {
    Plain,
    Gz,
    /// Concatenated gzip members of `chunk` bytes each.
    GzMembers(usize),
    Bz2,
    /// Concatenated bzip2 streams of `chunk` bytes each.
    Bz2Streams(usize),
    Xz,
    /// xz blocks of `block` bytes (at least the preset-0 dictionary,
    /// 256 KiB).
    XzBlocks(u64),
    Zst,
    /// zstd frames of `chunk` bytes each.
    ZstFrames(usize),
}

pub fn gz(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

pub fn bz2(data: &[u8]) -> Vec<u8> {
    let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::new(1));
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

pub fn xz_with(data: &[u8], opts: lzma_rust2::XzOptions) -> Vec<u8> {
    let mut w = lzma_rust2::XzWriter::new(Vec::new(), opts).unwrap();
    w.write_all(data).unwrap();
    w.finish().unwrap()
}

pub fn xz(data: &[u8], block: Option<u64>) -> Vec<u8> {
    let mut o = lzma_rust2::XzOptions::with_preset(0);
    o.set_block_size(block.and_then(NonZeroU64::new));
    xz_with(data, o)
}

/// zstd with frame checksums, as the `zstd` tool writes by default.
pub fn zst(data: &[u8]) -> Vec<u8> {
    let mut e = zstd::stream::Encoder::new(Vec::new(), 3).unwrap();
    e.include_checksum(true).unwrap();
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

pub fn compress(c: Comp, data: &[u8]) -> Vec<u8> {
    fn chunks(data: &[u8], n: usize, f: fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
        if data.is_empty() {
            return f(data);
        }
        data.chunks(n).flat_map(f).collect()
    }
    match c {
        Comp::Plain => data.to_vec(),
        Comp::Gz => gz(data),
        Comp::GzMembers(n) => chunks(data, n, gz),
        Comp::Bz2 => bz2(data),
        Comp::Bz2Streams(n) => chunks(data, n, bz2),
        Comp::Xz => xz(data, None),
        Comp::XzBlocks(b) => xz(data, Some(b)),
        Comp::Zst => zst(data),
        Comp::ZstFrames(n) => chunks(data, n, zst),
    }
}

/// Every variant the conformance and round-trip tests cover.
pub const ALL: &[Comp] = &[
    Comp::Plain,
    Comp::Gz,
    Comp::GzMembers(3000),
    Comp::Bz2,
    Comp::Bz2Streams(3000),
    Comp::Xz,
    Comp::XzBlocks(256 * 1024),
    Comp::Zst,
    Comp::ZstFrames(3000),
];

/// Deterministic, moderately compressible bytes.
pub fn pattern(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut v = Vec::with_capacity(len);
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        // Half random, half runs: compresses roughly 2:1.
        let b = x.to_le_bytes();
        v.extend_from_slice(&b[..4]);
        v.extend_from_slice(&[b[4] & 0x0f; 4]);
    }
    v.truncate(len);
    v
}

// ------------------------------------------------------------ backends

/// Where the conformance tree's tar lives.
#[derive(Clone, Copy, Debug)]
pub enum Place {
    /// On the local disk (`tar:file:///tmp/.../t.tar!/`).
    Local,
    /// In a `MemFs` served as `sftp://host`.
    Mem,
    /// In a `MemFs` without `RANDOM_READ`/`CHEAP_SEEK`: spilled first.
    MemSpilled,
    /// Inside a plain tar in the `MemFs` (`tar:tar:sftp://...`).
    Nested,
}

#[derive(Clone, Copy, Debug)]
pub struct TarBackend(pub Comp, pub Place);

pub fn ext(c: Comp) -> &'static str {
    match c {
        Comp::Plain => "tar",
        Comp::Gz | Comp::GzMembers(_) => "tar.gz",
        Comp::Bz2 | Comp::Bz2Streams(_) => "tar.bz2",
        Comp::Xz | Comp::XzBlocks(_) => "tar.xz",
        Comp::Zst | Comp::ZstFrames(_) => "tar.zst",
    }
}

#[async_trait]
impl ReadOnlyBackend for TarBackend {
    fn features(&self) -> Features {
        let expected_caps = match self.0 {
            Comp::Plain => Caps::RANDOM_READ | Caps::CHEAP_SEEK | Caps::CHEAP_STAT,
            _ => Caps::RANDOM_READ | Caps::CHEAP_STAT,
        };
        Features {
            symlinks: true,
            explicit_dirs: true,
            expected_caps,
        }
    }

    async fn build(&self, tree: &Tree) -> Mounted {
        let TarBackend(comp, place) = *self;
        let bytes = compress(comp, &tree_tar(tree));
        let name = format!("t.{}", ext(comp));
        let (world, root) = match place {
            Place::Local => {
                let world = World::plain();
                let file = world.dir.path().join(&name);
                std::fs::write(&file, &bytes).unwrap();
                let container = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
                (world, nested("tar", container))
            }
            Place::Mem => {
                let world = World::plain();
                world.remote.put(&format!("/a/{name}"), &bytes);
                (world, nested("tar", vp(&format!("sftp://host/a/{name}"))))
            }
            Place::MemSpilled => {
                let mem = MemFs::new()
                    .with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK);
                let world = World::new(mem, ArchiveLimits::DEFAULT);
                world.remote.put(&format!("/a/{name}"), &bytes);
                (world, nested("tar", vp(&format!("sftp://host/a/{name}"))))
            }
            Place::Nested => {
                let world = World::plain();
                let mut outer = TarW::new();
                outer.file("before.txt", b"pad");
                outer.file(&name, &bytes);
                outer.file("z", b"after");
                world.remote.put("/a/outer.tar", &outer.finish());
                let outer_root = nested("tar", vp("sftp://host/a/outer.tar"));
                (world, nested("tar", outer_root.join(&name).unwrap()))
            }
        };
        let fs = world.vfs.clone();
        let keep = keep(world, &root).await;
        Mounted {
            fs,
            root,
            keep: Box::new(keep),
        }
    }
}
