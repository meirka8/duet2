// SPDX-License-Identifier: MIT
//! ISO 9660 fixtures: a small writer of images (so hostile tests can put
//! anything in a directory record), and the conformance backend.

#![allow(dead_code)]

use std::sync::Arc;

use async_trait::async_trait;
use duet_archive::iso::{IsoData, IsoFormat};
use duet_archive::{ArchiveIndex, ArchiveLimits, ArchiveProvider};
use duet_types::{Caps, UnixPathBuf, VPath};
use duet_vfs::TypedProvider;
use duet_vfs::conformance::{Features, Mounted, ReadOnlyBackend, Tree, TreeEntry};
use duet_vfs::memfs::MemFs;

use crate::common::{World, ar_gnu, keep, nested, source, vp};

pub const SECTOR: usize = 2048;

/// How names are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Names {
    Plain,
    Joliet,
    Rock,
}

#[derive(Debug, Clone)]
pub enum What {
    Dir(Vec<N>),
    File(Vec<u8>),
    /// A file whose pieces are apart in the image.
    Pieces(Vec<Vec<u8>>),
    Link(String),
    /// A record as given.
    Raw {
        block: u32,
        size: u32,
        flags: u8,
    },
}

#[derive(Debug, Clone)]
pub struct N {
    pub name: Vec<u8>,
    pub what: What,
    /// Rock Ridge fields after those of the name.
    pub fields: Vec<u8>,
    /// Bytes of the directory record to overwrite: offset, value.
    pub patch: Vec<(usize, u8)>,
}

impl N {
    pub fn new(name: impl AsRef<[u8]>, what: What) -> N {
        N {
            name: name.as_ref().to_vec(),
            what,
            fields: Vec::new(),
            patch: Vec::new(),
        }
    }
    pub fn file(name: &str, data: impl AsRef<[u8]>) -> N {
        N::new(name, What::File(data.as_ref().to_vec()))
    }
    pub fn dir(name: &str, below: Vec<N>) -> N {
        N::new(name, What::Dir(below))
    }
    pub fn link(name: &str, target: &str) -> N {
        N::new(name, What::Link(target.to_owned()))
    }
    pub fn raw(name: &str, block: u32, size: u32, flags: u8) -> N {
        N::new(name, What::Raw { block, size, flags })
    }
    pub fn field(mut self, sig: &[u8; 2], body: &[u8]) -> N {
        self.fields.extend(field(sig, body));
        self
    }
    pub fn patch(mut self, at: usize, value: u8) -> N {
        self.patch.push((at, value));
        self
    }
}

pub fn field(sig: &[u8; 2], body: &[u8]) -> Vec<u8> {
    let mut f = vec![sig[0], sig[1], body.len() as u8 + 4, 1];
    f.extend_from_slice(body);
    f
}

/// Both byte orders.
pub fn both(n: u32) -> [u8; 8] {
    let mut b = [0; 8];
    b[..4].copy_from_slice(&n.to_le_bytes());
    b[4..].copy_from_slice(&n.to_be_bytes());
    b
}

pub fn px(mode: u32) -> Vec<u8> {
    [mode, 1, 1000, 1000].map(both).concat()
}

pub fn ce(block: u32, offset: u32, len: u32) -> Vec<u8> {
    field(b"CE", &[block, offset, len].map(both).concat())
}

pub fn sl(target: &str) -> Vec<u8> {
    let mut body = vec![0];
    let (root, rest) = match target.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, target),
    };
    if root {
        body.extend([8, 0]);
    }
    for c in rest.split('/') {
        match c {
            ".." => body.extend([4, 0]),
            "." => body.extend([2, 0]),
            c => {
                body.extend([0, c.len() as u8]);
                body.extend(c.bytes());
            }
        }
    }
    field(b"SL", &body)
}

/// 2023-11-14 22:13:20 UTC, written an hour east of it.
const TIME: [u8; 7] = [123, 11, 14, 23, 13, 20, 4];

fn record(name: &[u8], block: u32, size: u32, flags: u8, system: &[u8]) -> Vec<u8> {
    let mut r = vec![0u8; 33];
    r[2..10].copy_from_slice(&both(block));
    r[10..18].copy_from_slice(&both(size));
    r[18..25].copy_from_slice(&TIME);
    r[25] = flags;
    r[28..32].copy_from_slice(&[1, 0, 0, 1]);
    r[32] = name.len() as u8;
    r.extend_from_slice(name);
    r.resize(r.len().next_multiple_of(2), 0);
    r.extend_from_slice(system);
    r.resize(r.len().next_multiple_of(2), 0);
    assert!(r.len() < 256, "a record of {} bytes", r.len());
    r[0] = r.len() as u8;
    r
}

/// The image under construction, one block after the other.
pub struct Iso {
    pub out: Vec<u8>,
    names: Names,
}

impl Iso {
    fn block(&self) -> u32 {
        (self.out.len() / SECTOR) as u32
    }

    fn append(&mut self, data: &[u8]) -> u32 {
        let at = self.block();
        self.out.extend_from_slice(data);
        self.out.resize(self.out.len().next_multiple_of(SECTOR), 0);
        at
    }

    fn name(&self, n: &N, serial: usize) -> Vec<u8> {
        match self.names {
            Names::Plain => n.name.clone(),
            Names::Joliet => String::from_utf8(n.name.clone())
                .unwrap()
                .encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect(),
            Names::Rock => format!("F{serial}.;1").into_bytes(),
        }
    }

    /// Writes a directory and what is in it; its block and size.
    fn dir(&mut self, nodes: &[N], root: bool) -> (u32, u32) {
        let mut records = Vec::new();
        for (i, n) in nodes.iter().enumerate() {
            let name = self.name(n, i);
            // What is stored: block, size, flags, per record.
            let mut parts: Vec<(u32, u32, u8)> = match &n.what {
                What::Dir(below) => {
                    let (block, size) = self.dir(below, false);
                    vec![(block, size, 2)]
                }
                What::File(data) => vec![(self.append(data), data.len() as u32, 0)],
                What::Pieces(pieces) => {
                    let mut parts = Vec::new();
                    for p in pieces {
                        parts.push((self.append(p), p.len() as u32, 0x80));
                        self.append(b"not part of the file");
                    }
                    parts.last_mut().unwrap().2 = 0;
                    parts
                }
                What::Link(_) => vec![(0, 0, 0)],
                What::Raw { block, size, flags } => vec![(*block, *size, *flags)],
            };
            let mut system = Vec::new();
            if self.names == Names::Rock {
                let mode = match &n.what {
                    What::Dir(_) => 0o040_755,
                    What::Raw { flags: 2, .. } => 0o040_755,
                    What::Link(_) => 0o120_777,
                    _ => 0o100_644,
                };
                system.extend(field(b"PX", &px(mode)));
                for (i, part) in n.name.chunks(200).enumerate() {
                    let more = (i + 1) * 200 < n.name.len();
                    system.extend(field(b"NM", &[&[u8::from(more)], part].concat()));
                }
                if let What::Link(target) = &n.what {
                    system.extend(sl(target));
                }
                system.extend(&n.fields);
                if system.len() > 180 {
                    let block = self.append(&system);
                    system = ce(block, 0, system.len() as u32);
                }
            }
            for (block, size, flags) in parts.drain(..) {
                let mut r = record(&name, block, size, flags, &system);
                for &(at, value) in &n.patch {
                    r[at] = value;
                }
                records.push(r);
            }
        }
        let own_system = if root && self.names == Names::Rock {
            [field(b"SP", &[0xbe, 0xef, 0]), field(b"PX", &px(0o040_755))].concat()
        } else {
            Vec::new()
        };
        let block = self.block();
        // `.` needs the size: a record's length does not depend on it.
        let mut size = 0u32;
        for _ in 0..2 {
            let mut dir = Vec::new();
            let dots = [
                record(&[0], block, size, 2, &own_system),
                record(&[1], block, size, 2, &[]),
            ];
            for r in dots.iter().chain(&records) {
                if dir.len() % SECTOR + r.len() > SECTOR {
                    dir.resize(dir.len().next_multiple_of(SECTOR), 0);
                }
                dir.extend_from_slice(r);
            }
            dir.resize(dir.len().next_multiple_of(SECTOR), 0);
            size = dir.len() as u32;
            self.out.truncate(block as usize * SECTOR);
            self.append(&dir);
        }
        (block, size)
    }
}

fn descriptor(kind: u8, root: (u32, u32), joliet: bool) -> Vec<u8> {
    let mut d = vec![0u8; SECTOR];
    d[0] = kind;
    d[1..6].copy_from_slice(b"CD001");
    d[6] = 1;
    if joliet {
        d[88..91].copy_from_slice(b"%/E");
    }
    d[120] = 1;
    d[124] = 1;
    d[128..130].copy_from_slice(&2048u16.to_le_bytes());
    d[156..190].copy_from_slice(&record(&[0], root.0, root.1, 2, &[]));
    d
}

/// The sector of the primary volume descriptor.
pub const PRIMARY: usize = 16 * SECTOR;

/// An image of `nodes`. With Joliet names the plain tree holds one file
/// that says so.
pub fn iso(names: Names, nodes: &[N]) -> Vec<u8> {
    let mut iso = Iso {
        out: vec![0; 19 * SECTOR],
        names,
    };
    let root = iso.dir(nodes, true);
    let descriptors = match names {
        Names::Joliet => {
            iso.names = Names::Plain;
            let plain = iso.dir(&[N::file("PLAIN.TXT;1", "plain")], true);
            [descriptor(1, plain, false), descriptor(2, root, true)].concat()
        }
        _ => descriptor(1, root, false),
    };
    iso.out[PRIMARY..PRIMARY + descriptors.len()].copy_from_slice(&descriptors);
    let end = PRIMARY + descriptors.len();
    iso.out[end..end + 7].copy_from_slice(b"\xffCD001\x01");
    iso.out
}

/// The conformance tree as nodes; links are absolute in the image.
fn nodes(tree: &Tree) -> Vec<N> {
    fn put(level: &mut Vec<N>, path: &str, n: What) {
        let (first, rest) = match path.split_once('/') {
            Some((f, r)) => (f, Some(r)),
            None => (path, None),
        };
        let at = level.iter().position(|n| n.name == first.as_bytes());
        match rest {
            None if at.is_some() => {}
            None => level.push(N::new(first, n)),
            Some(rest) => {
                let at = at.unwrap_or_else(|| {
                    level.push(N::dir(first, Vec::new()));
                    level.len() - 1
                });
                let What::Dir(below) = &mut level[at].what else {
                    panic!("{first} is no directory");
                };
                put(below, rest, n);
            }
        }
    }
    let mut root = Vec::new();
    for e in &tree.entries {
        let what = match e {
            TreeEntry::File { contents, .. } => What::File(contents.clone()),
            TreeEntry::Dir { .. } => What::Dir(Vec::new()),
            TreeEntry::Symlink { target, .. } => What::Link(format!("/{target}")),
        };
        put(&mut root, e.path(), what);
    }
    root
}

// ------------------------------------------------------------ parsing

pub type Index = ArchiveIndex<IsoData>;

pub async fn parse_with(bytes: &[u8], limits: ArchiveLimits) -> duet_types::Result<Arc<Index>> {
    let mem = MemFs::new();
    mem.put("/t.iso", bytes);
    let src = source(mem, "/t.iso", "iso");
    TypedProvider::open_index(&ArchiveProvider::new(IsoFormat, limits), &src).await
}

// ------------------------------------------------------------ backend

#[derive(Debug, Clone, Copy)]
pub enum IsoBackend {
    /// Rock Ridge, on the local disk.
    Local,
    /// Rock Ridge, in a `MemFs` that cannot seek: spilled.
    MemSpilled,
    /// Rock Ridge, in an `ar` in a `MemFs`.
    Nested,
}

#[async_trait]
impl ReadOnlyBackend for IsoBackend {
    fn features(&self) -> Features {
        Features {
            symlinks: true,
            explicit_dirs: true,
            expected_caps: Caps::RANDOM_READ | Caps::CHEAP_SEEK | Caps::CHEAP_STAT,
        }
    }

    async fn build(&self, tree: &Tree) -> Mounted {
        let bytes = iso(Names::Rock, &nodes(tree));
        let (world, root) = match self {
            IsoBackend::Local => {
                let world = World::plain();
                let file = world.dir.path().join("t.iso");
                std::fs::write(&file, &bytes).unwrap();
                let file = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
                (world, nested("iso", file))
            }
            IsoBackend::MemSpilled => {
                let mem = MemFs::new()
                    .with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK);
                let world = World::new(mem, ArchiveLimits::DEFAULT);
                world.remote.put("/a/t.iso", &bytes);
                (world, nested("iso", vp("sftp://host/a/t.iso")))
            }
            IsoBackend::Nested => {
                let world = World::plain();
                let outer = world.remote_ar("o.a", &ar_gnu(&[(b"x", b"x"), (b"t.iso", &bytes)]));
                (world, nested("iso", outer.join("t.iso").unwrap()))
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
