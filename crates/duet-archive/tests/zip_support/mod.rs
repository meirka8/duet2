// SPDX-License-Identifier: MIT
//! A zip writer for tests: well-formed archives (stored or deflated, zip64
//! forced on demand, prepended data) and every field overridable, so the
//! hostile cases can lie in exactly one place. Plus the conformance
//! backends for zip.

#![allow(dead_code)]

use std::io::Write;

use async_trait::async_trait;
use duet_archive::ArchiveLimits;
use duet_types::{Caps, UnixPathBuf, VPath};
use duet_vfs::conformance::{Features, Mounted, ReadOnlyBackend, Tree, TreeEntry};
use duet_vfs::memfs::MemFs;

use crate::common::{World, keep, nested, vp};

pub const STORED: u16 = 0;
pub const DEFLATE: u16 = 8;

/// One member, with every field the hostile tests want to bend.
#[derive(Debug, Clone)]
pub struct M {
    pub name: Vec<u8>,
    pub data: Vec<u8>,
    pub method: u16,
    pub flags: u16,
    pub made_by: u16,
    pub external_attr: u32,
    pub cd_extra: Vec<u8>,
    pub local_extra: Vec<u8>,
    pub dos_date: u16,
    pub dos_time: u16,
    /// Overrides of what the central directory says.
    pub crc: Option<u32>,
    pub usize: Option<u64>,
    pub csize: Option<u64>,
    pub offset: Option<u64>,
    pub cd_method: Option<u16>,
    /// Overrides of the local header.
    pub local_name: Option<Vec<u8>>,
    pub local_method: Option<u16>,
    pub local_crc: Option<u32>,
    /// The stored bytes, instead of `data` compressed by `method`.
    pub payload: Option<Vec<u8>>,
    /// Write sizes and CRC in a data descriptor (flag bit 3).
    pub descriptor: bool,
}

impl M {
    pub fn file(name: impl AsRef<[u8]>, data: impl AsRef<[u8]>) -> M {
        M {
            name: name.as_ref().to_vec(),
            data: data.as_ref().to_vec(),
            method: STORED,
            flags: 0,
            // Unix, spec 3.0.
            made_by: (3 << 8) | 30,
            external_attr: 0o100_644 << 16,
            cd_extra: Vec::new(),
            local_extra: Vec::new(),
            // 2020-01-02 03:04:06
            dos_date: ((2020 - 1980) << 9) | (1 << 5) | 2,
            dos_time: (3 << 11) | (4 << 5) | 3,
            crc: None,
            usize: None,
            csize: None,
            offset: None,
            cd_method: None,
            local_name: None,
            local_method: None,
            local_crc: None,
            payload: None,
            descriptor: false,
        }
    }

    pub fn dir(name: &str) -> M {
        let mut m = M::file(format!("{}/", name.trim_end_matches('/')), b"");
        m.external_attr = (0o040_755 << 16) | 0x10;
        m
    }

    pub fn symlink(name: &str, target: &str) -> M {
        let mut m = M::file(name, target.as_bytes());
        m.external_attr = 0o120_777 << 16;
        m
    }

    pub fn deflated(mut self) -> M {
        self.method = DEFLATE;
        self
    }

    pub fn utf8(mut self) -> M {
        self.flags |= 1 << 11;
        self
    }

    /// Made on MS-DOS: no Unix mode.
    pub fn dos(mut self) -> M {
        self.made_by = 20;
        self.external_attr &= 0xffff;
        self
    }

    pub fn with(mut self, f: impl FnOnce(&mut M)) -> M {
        f(&mut self);
        self
    }

    fn compressed(&self) -> Vec<u8> {
        if let Some(p) = &self.payload {
            return p.clone();
        }
        match self.method {
            DEFLATE => deflate(&self.data),
            _ => self.data.clone(),
        }
    }
}

pub fn deflate(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

/// Archive-wide options.
#[derive(Debug, Clone, Default)]
pub struct Opts {
    /// Bytes in front of the first member (a self-extracting stub).
    pub prefix: Vec<u8>,
    /// Offsets count from the start of the file (`zip -A`), not from the
    /// end of `prefix`.
    pub adjust: bool,
    /// Write zip64 fields and records whatever the sizes.
    pub zip64: bool,
    pub comment: Vec<u8>,
    pub entries: Option<u64>,
    pub cd_offset: Option<u64>,
    pub cd_size: Option<u64>,
    pub disk: Option<u16>,
    /// Bytes after the end record.
    pub trailing: Vec<u8>,
}

fn u16le(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn u32le(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn u64le(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_le_bytes());
}

/// An extra field: id, length, payload.
pub fn extra(id: u16, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    u16le(&mut v, id);
    u16le(&mut v, payload.len() as u16);
    v.extend_from_slice(payload);
    v
}

/// An Info-ZIP Unicode Path field for header name `raw`.
pub fn unicode_path(raw: &[u8], name: &str) -> Vec<u8> {
    let mut p = vec![1u8];
    u32le(&mut p, crc32fast::hash(raw));
    p.extend_from_slice(name.as_bytes());
    extra(0x7075, &p)
}

pub fn zip(members: &[M]) -> Vec<u8> {
    zip_with(members, &Opts::default())
}

pub fn zip_with(members: &[M], o: &Opts) -> Vec<u8> {
    let mut out = o.prefix.clone();
    let base = if o.adjust { 0 } else { o.prefix.len() as u64 };
    let mut cd = Vec::new();
    for m in members {
        let offset = out.len() as u64 - base;
        let comp = m.compressed();
        let crc = crc32fast::hash(&m.data);
        let flags = m.flags | if m.descriptor { 1 << 3 } else { 0 };
        // Local header.
        let lname = m.local_name.clone().unwrap_or_else(|| m.name.clone());
        let mut local_extra = m.local_extra.clone();
        if o.zip64 {
            let mut z = Vec::new();
            u64le(&mut z, m.data.len() as u64);
            u64le(&mut z, comp.len() as u64);
            local_extra.extend(extra(1, &z));
        }
        u32le(&mut out, 0x0403_4b50);
        u16le(&mut out, if o.zip64 { 45 } else { 20 });
        u16le(&mut out, flags);
        u16le(&mut out, m.local_method.unwrap_or(m.method));
        u16le(&mut out, m.dos_time);
        u16le(&mut out, m.dos_date);
        if m.descriptor {
            u32le(&mut out, 0);
            u32le(&mut out, 0);
            u32le(&mut out, 0);
        } else {
            u32le(&mut out, m.local_crc.unwrap_or(crc));
            let (c, u) = if o.zip64 {
                (u32::MAX, u32::MAX)
            } else {
                (comp.len() as u32, m.data.len() as u32)
            };
            u32le(&mut out, c);
            u32le(&mut out, u);
        }
        u16le(&mut out, lname.len() as u16);
        u16le(&mut out, local_extra.len() as u16);
        out.extend_from_slice(&lname);
        out.extend_from_slice(&local_extra);
        out.extend_from_slice(&comp);
        if m.descriptor {
            u32le(&mut out, 0x0807_4b50);
            u32le(&mut out, crc);
            u32le(&mut out, comp.len() as u32);
            u32le(&mut out, m.data.len() as u32);
        }
        // Central directory header.
        let usize = m.usize.unwrap_or(m.data.len() as u64);
        let csize = m.csize.unwrap_or(comp.len() as u64);
        let offset = m.offset.unwrap_or(offset);
        let mut cd_extra = m.cd_extra.clone();
        if o.zip64 {
            let mut z = Vec::new();
            u64le(&mut z, usize);
            u64le(&mut z, csize);
            u64le(&mut z, offset);
            cd_extra.extend(extra(1, &z));
        }
        u32le(&mut cd, 0x0201_4b50);
        u16le(&mut cd, m.made_by);
        u16le(&mut cd, if o.zip64 { 45 } else { 20 });
        u16le(&mut cd, flags);
        u16le(&mut cd, m.cd_method.unwrap_or(m.method));
        u16le(&mut cd, m.dos_time);
        u16le(&mut cd, m.dos_date);
        u32le(&mut cd, m.crc.unwrap_or(crc));
        if o.zip64 {
            u32le(&mut cd, u32::MAX);
            u32le(&mut cd, u32::MAX);
        } else {
            u32le(&mut cd, csize as u32);
            u32le(&mut cd, usize as u32);
        }
        u16le(&mut cd, m.name.len() as u16);
        u16le(&mut cd, cd_extra.len() as u16);
        u16le(&mut cd, 0);
        u16le(&mut cd, 0);
        u16le(&mut cd, 0);
        u32le(&mut cd, m.external_attr);
        u32le(&mut cd, if o.zip64 { u32::MAX } else { offset as u32 });
        cd.extend_from_slice(&m.name);
        cd.extend_from_slice(&cd_extra);
    }
    let cd_offset = o.cd_offset.unwrap_or(out.len() as u64 - base);
    let cd_size = o.cd_size.unwrap_or(cd.len() as u64);
    let entries = o.entries.unwrap_or(members.len() as u64);
    out.extend_from_slice(&cd);
    if o.zip64 {
        let z64_at = out.len() as u64 - base;
        u32le(&mut out, 0x0606_4b50);
        u64le(&mut out, 44);
        u16le(&mut out, 45);
        u16le(&mut out, 45);
        u32le(&mut out, 0);
        u32le(&mut out, 0);
        u64le(&mut out, entries);
        u64le(&mut out, entries);
        u64le(&mut out, cd_size);
        u64le(&mut out, cd_offset);
        u32le(&mut out, 0x0706_4b50);
        u32le(&mut out, 0);
        u64le(&mut out, z64_at);
        u32le(&mut out, 1);
    }
    u32le(&mut out, 0x0605_4b50);
    u16le(&mut out, o.disk.unwrap_or(0));
    u16le(&mut out, o.disk.unwrap_or(0));
    if o.zip64 {
        u16le(&mut out, u16::MAX);
        u16le(&mut out, u16::MAX);
        u32le(&mut out, u32::MAX);
        u32le(&mut out, u32::MAX);
    } else {
        u16le(&mut out, entries as u16);
        u16le(&mut out, entries as u16);
        u32le(&mut out, cd_size as u32);
        u32le(&mut out, cd_offset as u32);
    }
    u16le(&mut out, o.comment.len() as u16);
    out.extend_from_slice(&o.comment);
    out.extend_from_slice(&o.trailing);
    out
}

/// A conformance tree as zip members: explicit directories, links as
/// absolute in-archive targets, files stored or deflated by `method`.
pub fn tree_zip(tree: &Tree, method: impl Fn(&str) -> u16) -> Vec<u8> {
    let members: Vec<M> = tree
        .entries
        .iter()
        .map(|e| match e {
            TreeEntry::File { path, contents } => {
                let mut m = M::file(path, contents);
                m.method = method(path);
                m
            }
            TreeEntry::Dir { path } => M::dir(path),
            TreeEntry::Symlink { path, target } => M::symlink(path, &format!("/{target}")),
        })
        .collect();
    zip(&members)
}

/// Where the conformance tree's zip lives, and how its members are
/// stored.
#[derive(Clone, Copy, Debug)]
pub enum ZipBackend {
    /// Deflated, on the local disk.
    Local,
    /// Stored, in a `MemFs` served as `sftp://host`.
    Mem,
    /// Mixed methods, in a `MemFs` without `RANDOM_READ`/`CHEAP_SEEK`
    /// (the table spills it).
    MemSpilled,
    /// Stored, inside a deflated member of another zip (the table spills
    /// the inner archive: a deflated member cannot seek cheaply).
    NestedInDeflated,
    /// Deflated, inside a stored member of another zip (served straight
    /// from the outer archive's byte range).
    NestedInStored,
}

fn mixed(path: &str) -> u16 {
    if path.len().is_multiple_of(2) {
        DEFLATE
    } else {
        STORED
    }
}

#[async_trait]
impl ReadOnlyBackend for ZipBackend {
    fn features(&self) -> Features {
        let stored = Caps::RANDOM_READ | Caps::CHEAP_SEEK | Caps::CHEAP_STAT;
        let deflated = Caps::RANDOM_READ | Caps::CHEAP_STAT;
        Features {
            symlinks: true,
            explicit_dirs: true,
            expected_caps: match self {
                ZipBackend::Mem | ZipBackend::NestedInDeflated => stored,
                _ => deflated,
            },
        }
    }

    async fn build(&self, tree: &Tree) -> Mounted {
        let (world, root) = match self {
            ZipBackend::Local => {
                let world = World::plain();
                let file = world.dir.path().join("t.zip");
                std::fs::write(&file, tree_zip(tree, |_| DEFLATE)).unwrap();
                let container = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
                (world, nested("zip", container))
            }
            ZipBackend::Mem => {
                let world = World::plain();
                world.remote.put("/a/t.zip", &tree_zip(tree, |_| STORED));
                (world, nested("zip", vp("sftp://host/a/t.zip")))
            }
            ZipBackend::MemSpilled => {
                let mem = MemFs::new()
                    .with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK);
                let world = World::new(mem, ArchiveLimits::DEFAULT);
                world.remote.put("/a/t.zip", &tree_zip(tree, mixed));
                (world, nested("zip", vp("sftp://host/a/t.zip")))
            }
            ZipBackend::NestedInDeflated | ZipBackend::NestedInStored => {
                let world = World::plain();
                let (inner, outer_method) = match self {
                    ZipBackend::NestedInDeflated => (tree_zip(tree, |_| STORED), DEFLATE),
                    _ => (tree_zip(tree, |_| DEFLATE), STORED),
                };
                let mut m = M::file("inner.zip", &inner);
                m.method = outer_method;
                let outer = zip(&[
                    M::file("before.txt", b"pad").deflated(),
                    m,
                    M::file("z", b"after"),
                ]);
                world.remote.put("/a/outer.zip", &outer);
                let outer_root = nested("zip", vp("sftp://host/a/outer.zip"));
                (world, nested("zip", outer_root.join("inner.zip").unwrap()))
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
