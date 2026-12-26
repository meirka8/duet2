// SPDX-License-Identifier: MIT
//! 7z test archives: a writer that puts down whatever it is told (for
//! layouts and lies no real program makes), AES ones by `sevenz-rust2`'s
//! writer, the files in `fixtures/sevenz` (by 7-Zip 26.06), and the
//! conformance backends.

#![allow(dead_code)]

use std::io::{Cursor, Write};

use std::sync::Arc;

use async_trait::async_trait;
use duet_archive::sevenz::{SevenZData, SevenZFormat, SevenZState};
use duet_archive::{ArchiveFormat, ArchiveIndex, ArchiveLimits, ArchiveProvider};
use duet_types::{Caps, UnixPathBuf, VPath, VfsError};
use duet_vfs::conformance::{Features, Mounted, ReadOnlyBackend, Tree, TreeEntry};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{MountSource, ScratchSpace, SecretSource};
use duet_vfs::{AsyncReadSeek, TypedProvider};
use sevenz_rust2::encoder_options::{AesEncoderOptions, Lzma2Options};
use sevenz_rust2::{Archive, ArchiveEntry, ArchiveWriter, Password, SourceReader};
use tokio::io::AsyncReadExt;

use super::common::*;

pub const COPY: &[u8] = &[0];
pub const LZMA2: &[u8] = &[0x21];

pub const DIR: u32 = 0o040_755;
pub const LINK: u32 = 0o120_777;
pub const FILE: u32 = 0o100_644;

/// One entry; `data` goes into the current block when it is not empty.
#[derive(Clone, Debug)]
pub struct E {
    pub name: Vec<u16>,
    pub data: Vec<u8>,
    pub mode: Option<u32>,
    pub crc: Option<u32>,
    pub anti: bool,
    /// The header has no checksum for it.
    pub unchecked: bool,
}

impl E {
    pub fn new(name: &str, mode: u32, data: impl Into<Vec<u8>>) -> E {
        E {
            name: name.encode_utf16().collect(),
            data: data.into(),
            mode: Some(mode),
            crc: None,
            anti: false,
            unchecked: false,
        }
    }

    pub fn file(name: &str, data: impl Into<Vec<u8>>) -> E {
        E::new(name, FILE, data)
    }

    pub fn dir(name: &str) -> E {
        E::new(name, DIR, "")
    }

    pub fn link(name: &str, target: &str) -> E {
        E::new(name, LINK, target)
    }
}

pub type Coder = (Vec<u8>, Vec<u8>);

pub const DELTA: &[u8] = &[3];
pub const AES: &[u8] = &[6, 0xf1, 7, 1];

/// One block: the coder's id and properties, the packed bytes, and the
/// number of (non-empty) entries in it.
#[derive(Clone)]
pub struct B {
    pub id: Vec<u8>,
    pub props: Vec<u8>,
    pub packed: Vec<u8>,
    /// Coders the data passes through after that one: id and properties.
    pub then: Vec<Coder>,
    /// Overrides what the block says it unpacks to.
    pub unpacked: Option<u64>,
    pub entries: Vec<E>,
}

/// `log2` of the dictionary as an LZMA2 property.
fn dict_prop(log2: u8) -> u8 {
    (log2 - 12) * 2
}

pub fn lzma2(data: &[u8]) -> Vec<u8> {
    let mut o = lzma_rust2::Lzma2Options::with_preset(1);
    o.lzma_options.dict_size = 1 << 20;
    let mut w = lzma_rust2::Lzma2Writer::new(Vec::new(), o);
    w.write_all(data).unwrap();
    w.finish().unwrap()
}

impl B {
    pub fn copy(entries: Vec<E>) -> B {
        let packed = entries.iter().flat_map(|e| e.data.clone()).collect();
        B {
            id: COPY.to_vec(),
            props: Vec::new(),
            packed,
            then: Vec::new(),
            unpacked: None,
            entries,
        }
    }

    pub fn lzma2(entries: Vec<E>) -> B {
        let mut b = B::copy(entries);
        b.packed = lzma2(&b.packed);
        b.id = LZMA2.to_vec();
        b.props = vec![dict_prop(20)];
        b
    }
}

fn num(out: &mut Vec<u8>, n: u64) {
    // The nine-byte form is always allowed.
    if n < 0x80 {
        out.push(n as u8);
    } else {
        out.push(0xff);
        out.extend(n.to_le_bytes());
    }
}

fn bits(out: &mut Vec<u8>, it: impl Iterator<Item = bool>) {
    let v: Vec<bool> = it.collect();
    for c in v.chunks(8) {
        out.push(
            c.iter()
                .enumerate()
                .fold(0, |a, (i, &b)| a | (u8::from(b) << (7 - i))),
        );
    }
}

/// `b`'s coders, the last one to run first.
fn folder(h: &mut Vec<u8>, b: &B) {
    num(h, 1 + b.then.len() as u64);
    let first = (b.id.clone(), b.props.clone());
    for (id, props) in b.then.iter().rev().chain([&first]) {
        h.push(id.len() as u8 | if props.is_empty() { 0 } else { 0x20 });
        h.extend(id);
        if !props.is_empty() {
            num(h, props.len() as u64);
            h.extend(props);
        }
    }
    for i in 0..b.then.len() as u64 {
        num(h, i);
        num(h, i + 1);
    }
}

/// An archive whose table of contents is itself packed, in `b`, which
/// unpacks to `size` bytes.
pub fn packed_header(b: &B, size: u64, crc: Option<u32>) -> Vec<u8> {
    let mut h = vec![0x17, 0x06, 0, 1, 0x09];
    num(&mut h, b.packed.len() as u64);
    h.extend([0, 0x07, 0x0b, 1, 0]);
    folder(&mut h, b);
    h.push(0x0c);
    (0..=b.then.len()).for_each(|_| num(&mut h, size));
    if let Some(crc) = crc {
        h.extend([0x0a, 1]);
        h.extend(crc.to_le_bytes());
    }
    h.extend([0, 0]);
    container(&b.packed, &h)
}

/// A block of `entries`, encrypted and nothing else.
pub fn aes(password: &str, entries: Vec<E>) -> B {
    let mut b = B::copy(entries);
    let mut w = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    w.set_encrypt_header(false);
    let options = AesEncoderOptions::new(Password::new(password));
    w.set_content_methods(vec![options.into()]);
    let e = ArchiveEntry::new_file("x");
    w.push_archive_entry(e, Some(Cursor::new(b.packed)))
        .unwrap();
    let bytes = w.finish().unwrap().into_inner();
    let a = Archive::read(&mut Cursor::new(&bytes), &Password::empty()).unwrap();
    b.packed = bytes[32..][..a.pack_sizes()[0] as usize].to_vec();
    b.id = AES.to_vec();
    b.props = a.blocks[0].coders[0].properties().to_vec();
    b
}

/// The header of an archive of `blocks`, packed one after another.
pub fn header(blocks: &[B]) -> Vec<u8> {
    let mut h = vec![0x01];
    let files: Vec<&E> = blocks.iter().flat_map(|b| &b.entries).collect();
    let streams = |b: &B| b.entries.iter().filter(|e| !e.data.is_empty()).count();
    let blocks: Vec<&B> = blocks.iter().filter(|b| streams(b) > 0).collect();
    if !blocks.is_empty() {
        h.extend([0x04, 0x06, 0]);
        num(&mut h, blocks.len() as u64);
        h.push(0x09);
        blocks
            .iter()
            .for_each(|b| num(&mut h, b.packed.len() as u64));
        h.extend([0, 0x07, 0x0b]);
        num(&mut h, blocks.len() as u64);
        h.push(0);
        blocks.iter().for_each(|b| folder(&mut h, b));
        h.push(0x0c);
        let sum = |b: &B| b.entries.iter().map(|e| e.data.len() as u64).sum();
        for b in &blocks {
            let size = b.unpacked.unwrap_or_else(|| sum(b));
            (0..=b.then.len()).for_each(|_| num(&mut h, size));
        }
        h.extend([0, 0x08, 0x0d]);
        blocks.iter().for_each(|b| num(&mut h, streams(b) as u64));
        h.push(0x09);
        for b in &blocks {
            let sizes: Vec<_> = b.entries.iter().filter(|e| !e.data.is_empty()).collect();
            for e in &sizes[..sizes.len() - 1] {
                num(&mut h, e.data.len() as u64);
            }
        }
        let full = || files.iter().filter(|e| !e.data.is_empty());
        h.push(0x0a);
        if full().any(|e| e.unchecked) {
            h.push(0);
            bits(&mut h, full().map(|e| !e.unchecked));
        } else {
            h.push(1);
        }
        for e in full().filter(|e| !e.unchecked) {
            h.extend(
                e.crc
                    .unwrap_or_else(|| crc32fast::hash(&e.data))
                    .to_le_bytes(),
            );
        }
        h.extend([0, 0]);
    }
    let prop = |h: &mut Vec<u8>, id: u8, body: Vec<u8>| {
        h.push(id);
        num(h, body.len() as u64);
        h.extend(body);
    };
    h.push(0x05);
    num(&mut h, files.len() as u64);
    let empty: Vec<&&E> = files.iter().filter(|e| e.data.is_empty()).collect();
    if !empty.is_empty() {
        let mut v = Vec::new();
        bits(&mut v, files.iter().map(|e| e.data.is_empty()));
        prop(&mut h, 0x0e, v);
        let mut v = Vec::new();
        bits(&mut v, empty.iter().map(|e| e.mode != Some(DIR)));
        prop(&mut h, 0x0f, v);
        let mut v = Vec::new();
        bits(&mut v, empty.iter().map(|e| e.anti));
        prop(&mut h, 0x10, v);
    }
    let mut v = vec![0];
    for e in &files {
        e.name
            .iter()
            .chain(&[0])
            .for_each(|u| v.extend(u.to_le_bytes()));
    }
    prop(&mut h, 0x11, v);
    let mut v = vec![0];
    bits(&mut v, files.iter().map(|e| e.mode.is_some()));
    v.push(0);
    for m in files.iter().filter_map(|e| e.mode) {
        v.extend(((m << 16) | 0x8000).to_le_bytes());
    }
    prop(&mut h, 0x15, v);
    h.extend([0, 0]);
    h
}

/// The archive file around `data` and `header`.
pub fn container(data: &[u8], header: &[u8]) -> Vec<u8> {
    let mut start = Vec::new();
    start.extend((data.len() as u64).to_le_bytes());
    start.extend((header.len() as u64).to_le_bytes());
    start.extend(crc32fast::hash(header).to_le_bytes());
    let mut out = b"7z\xbc\xaf\x27\x1c\0\x04".to_vec();
    out.extend(crc32fast::hash(&start).to_le_bytes());
    out.extend(start);
    out.extend(data);
    out.extend(header);
    out
}

pub fn sevenz(blocks: &[B]) -> Vec<u8> {
    let data: Vec<u8> = blocks
        .iter()
        .filter(|b| b.entries.iter().any(|e| !e.data.is_empty()))
        .flat_map(|b| b.packed.clone())
        .collect();
    container(&data, &header(blocks))
}

/// Names and contents.
pub type Members = Vec<(String, Vec<u8>)>;

/// Blocks of AES over LZMA2, each with its password; of LZMA2 alone where
/// that is empty. `names` encrypts the names with the first password.
pub fn encrypted(blocks: &[(&str, Members)], names: bool) -> Vec<u8> {
    let mut w = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    for (password, files) in blocks {
        let mut methods = vec![Lzma2Options::from_level(1).into()];
        if !password.is_empty() {
            methods.insert(0, AesEncoderOptions::new(Password::new(password)).into());
        }
        w.set_content_methods(methods);
        w.set_encrypt_header(names);
        let entries = files
            .iter()
            .map(|(n, _)| ArchiveEntry::new_file(n))
            .collect();
        let data = files
            .iter()
            .map(|(_, d)| SourceReader::new(Cursor::new(d.clone())))
            .collect();
        w.push_archive_entries(entries, data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

pub fn fixture(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/sevenz")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

// ------------------------------------------------------------ direct use

/// The format and a mount state used directly.
pub struct Raw {
    pub fmt: SevenZFormat,
    pub src: MountSource,
    pub index: Arc<ArchiveIndex<SevenZData>>,
    pub state: SevenZState,
    _tmp: tempfile::TempDir,
}

pub fn raw_source(bytes: &[u8], secrets: Option<Arc<dyn SecretSource>>) -> MountSource {
    let mem = MemFs::new();
    mem.put("/t.7z", bytes);
    let mut src = source(mem, "/t.7z", "sevenz");
    src.options.secrets = secrets;
    src
}

pub async fn index(
    src: &MountSource,
    limits: ArchiveLimits,
) -> Result<Arc<ArchiveIndex<SevenZData>>, Box<VfsError>> {
    TypedProvider::open_index(&ArchiveProvider::new(SevenZFormat::default(), limits), src).await
}

pub async fn index_error(bytes: &[u8]) -> Box<VfsError> {
    index(&raw_source(bytes, None), ArchiveLimits::DEFAULT)
        .await
        .map(|_| ())
        .expect_err("refused")
}

impl Raw {
    pub async fn with(
        bytes: &[u8],
        fmt: SevenZFormat,
        secrets: Option<Arc<dyn SecretSource>>,
    ) -> Raw {
        Raw::of(raw_source(bytes, secrets), fmt).await
    }

    pub async fn of(src: MountSource, fmt: SevenZFormat) -> Raw {
        Raw::caching_in(src, fmt, "mounts").await
    }

    /// `cache`: below the temporary folder.
    pub async fn caching_in(mut src: MountSource, fmt: SevenZFormat, cache: &str) -> Raw {
        let tmp = tempfile::tempdir().unwrap();
        src.options.scratch = Some(ScratchSpace::standalone(tmp.path().join(cache), None));
        let index = index(&src, ArchiveLimits::DEFAULT).await.unwrap();
        let state = fmt.mount_state(&src, &index).unwrap();
        Raw {
            fmt,
            src,
            index,
            state,
            _tmp: tmp,
        }
    }

    pub async fn new(bytes: &[u8]) -> Raw {
        Raw::with(bytes, SevenZFormat::default(), None).await
    }

    pub async fn try_open(&self, name: &str) -> Result<Box<dyn AsyncReadSeek>, Box<VfsError>> {
        let path = UnixPathBuf::new(&format!("/{name}")).unwrap();
        let id = self.index.lookup(&path, true).unwrap();
        let member = self.index.file(id).unwrap();
        self.fmt.open_member(&self.src, &self.state, member).await
    }

    pub async fn open(&self, name: &str) -> Box<dyn AsyncReadSeek> {
        self.try_open(name).await.unwrap()
    }

    pub async fn try_read(&self, name: &str) -> std::io::Result<Vec<u8>> {
        let mut v = Vec::new();
        self.open(name).await.read_to_end(&mut v).await?;
        Ok(v)
    }

    pub async fn read(&self, name: &str) -> Vec<u8> {
        self.try_read(name).await.unwrap()
    }
}

// ------------------------------------------------------------ backends

/// Where the conformance tree's 7z lives.
#[derive(Clone, Copy, Debug)]
pub enum Place {
    Local,
    Mem,
    /// The parent cannot seek: copied first.
    MemSpilled,
    /// Inside another 7z, in a solid block.
    Nested,
}

#[derive(Clone, Copy, Debug)]
pub struct SevenZBackend {
    pub place: Place,
    /// Everything in one block, or one block per file.
    pub solid: bool,
}

pub fn tree_entries(tree: &Tree) -> Vec<E> {
    tree.entries
        .iter()
        .map(|e| match e {
            TreeEntry::File { path, contents } => E::file(path, contents.clone()),
            TreeEntry::Dir { path, .. } => E::dir(path),
            TreeEntry::Symlink { path, target } => E::link(path, target),
        })
        .collect()
}

#[async_trait]
impl ReadOnlyBackend for SevenZBackend {
    fn features(&self) -> Features {
        Features {
            symlinks: true,
            explicit_dirs: true,
            expected_caps: Caps::RANDOM_READ | Caps::CHEAP_STAT,
        }
    }

    async fn build(&self, tree: &Tree) -> Mounted {
        let entries = tree_entries(tree);
        let blocks = if self.solid {
            vec![B::lzma2(entries)]
        } else {
            entries.into_iter().map(|e| B::lzma2(vec![e])).collect()
        };
        let bytes = sevenz(&blocks);
        let (world, root) = match self.place {
            Place::Local => {
                let world = World::plain();
                let file = world.dir.path().join("t.7z");
                std::fs::write(&file, &bytes).unwrap();
                let c = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
                (world, nested("sevenz", c))
            }
            Place::Mem | Place::MemSpilled => {
                let mem = match self.place {
                    Place::Mem => MemFs::new(),
                    _ => MemFs::new()
                        .with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK),
                };
                let world = World::new(mem, ArchiveLimits::DEFAULT);
                world.remote.put("/a/t.7z", &bytes);
                (world, nested("sevenz", vp("sftp://host/a/t.7z")))
            }
            Place::Nested => {
                let world = World::plain();
                let outer = sevenz(&[B::lzma2(vec![
                    E::file("before", "pad"),
                    E::file("t.7z", bytes),
                    E::file("z", "after"),
                ])]);
                world.remote.put("/a/outer.7z", &outer);
                let outer = nested("sevenz", vp("sftp://host/a/outer.7z"));
                (world, nested("sevenz", outer.join("t.7z").unwrap()))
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
