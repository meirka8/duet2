// SPDX-License-Identifier: MIT
//! RPM fixtures: a writer of packages with a cpio payload in both forms,
//! whose every table and number a hostile test can set.

#![allow(dead_code)]

use sha2::Digest;

use crate::tar_util::{Comp, compress};

/// A file of a package.
#[derive(Debug, Clone)]
pub struct F {
    pub name: String,
    pub mode: u32,
    pub data: Vec<u8>,
    pub inode: u32,
}

impl F {
    pub fn new(name: &str, mode: u32, data: impl AsRef<[u8]>) -> F {
        F {
            name: name.to_owned(),
            mode,
            data: data.as_ref().to_vec(),
            inode: 0,
        }
    }
    pub fn file(name: &str, data: impl AsRef<[u8]>) -> F {
        F::new(name, 0o100_644, data)
    }
    pub fn dir(name: &str) -> F {
        F::new(name, 0o040_755, b"")
    }
    pub fn link(name: &str, target: &str) -> F {
        F::new(name, 0o120_777, target)
    }
    /// One name of the file `inode`; only the last one should have data.
    pub fn hard(name: &str, inode: u32, data: impl AsRef<[u8]>) -> F {
        F {
            inode,
            ..F::file(name, data)
        }
    }
}

fn align(out: &mut Vec<u8>, to: usize) {
    out.resize(out.len().next_multiple_of(to), 0);
}

/// One `newc` entry.
pub fn entry(out: &mut Vec<u8>, f: &F, serial: u32, size: u32) {
    let (inode, links) = match f.inode {
        0 => (serial + 1000, 1),
        n => (n, 2),
    };
    let name = f.name.as_bytes();
    let fields = [
        inode,
        f.mode,
        0,
        0,
        links,
        1_700_000_000,
        size,
        0,
        1,
        0,
        0,
        name.len() as u32 + 1,
        0,
    ];
    out.extend(b"070701");
    for n in fields {
        out.extend(format!("{n:08x}").bytes());
    }
    out.extend(name);
    out.push(0);
    align(out, 4);
    out.extend(&f.data);
    align(out, 4);
}

pub fn cpio(files: &[F]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, f) in files.iter().enumerate() {
        entry(&mut out, f, i as u32, f.data.len() as u32);
    }
    trailer(&mut out);
    out
}

pub fn trailer(out: &mut Vec<u8>) {
    entry(out, &F::new("TRAILER!!!", 0, b""), 0, 0);
}

/// Entries that only say which file of the header they are.
pub fn stripped(files: &[F]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, f) in files.iter().enumerate() {
        out.extend(format!("07070X{i:08x}").bytes());
        align(&mut out, 4);
        out.extend(&f.data);
        align(&mut out, 4);
    }
    trailer(&mut out);
    out
}

/// A tagged value: tag, type, count, bytes.
pub type V = (u32, u32, u32, Vec<u8>);

pub fn text(tag: u32, s: &str) -> V {
    (tag, 6, 1, [s.as_bytes(), &[0]].concat())
}

pub fn texts(tag: u32, all: &[&str]) -> V {
    let bytes = all.iter().flat_map(|s| [s.as_bytes(), &[0]].concat());
    (tag, 8, all.len() as u32, bytes.collect())
}

pub fn ints(tag: u32, all: impl IntoIterator<Item = u32>) -> V {
    let all: Vec<u32> = all.into_iter().collect();
    let bytes = all.iter().flat_map(|n| n.to_be_bytes()).collect();
    (tag, 4, all.len() as u32, bytes)
}

pub fn table(values: &[V]) -> Vec<u8> {
    let mut index = Vec::new();
    let mut store: Vec<u8> = Vec::new();
    for (tag, kind, count, bytes) in values {
        align(&mut store, 8);
        for n in [*tag, *kind, store.len() as u32, *count] {
            index.extend(n.to_be_bytes());
        }
        store.extend(bytes);
    }
    let mut out = vec![0x8e, 0xad, 0xe8, 1, 0, 0, 0, 0];
    out.extend((values.len() as u32).to_be_bytes());
    out.extend((store.len() as u32).to_be_bytes());
    out.extend(index);
    out.extend(store);
    out
}

/// Whether the package's header has the value `tag`.
pub fn has_tag(rpm: &[u8], tag: u32) -> bool {
    let be32 = |at: usize| u32::from_be_bytes(rpm[at..at + 4].try_into().unwrap()) as usize;
    let header = header_of(rpm).start;
    (0..be32(header + 8)).any(|i| be32(header + 16 + 16 * i) == tag as usize)
}

/// What the header says of `files`, as rpm does: `./dir/name`, or `name` in
/// a source package.
pub fn file_tags(files: &[F]) -> Vec<V> {
    let mut dirs: Vec<&str> = Vec::new();
    let mut dir_of = Vec::new();
    let mut names = Vec::new();
    for f in files {
        let p = match f.name.strip_prefix("./") {
            Some(_) => &f.name[1..],
            None => &f.name,
        };
        let (dir, name) = p.split_at(p.rfind('/').map_or(0, |i| i + 1));
        let at = dirs.iter().position(|d| *d == dir).unwrap_or_else(|| {
            dirs.push(dir);
            dirs.len() - 1
        });
        dir_of.push(at as u32);
        names.push(name);
    }
    // Every name of a file has its size there.
    let size = |f: &F| match f.inode {
        0 => f.data.len(),
        n => {
            let same = files.iter().filter(|o| o.inode == n);
            same.map(|o| o.data.len()).max().unwrap()
        }
    };
    let n = files.len() as u32;
    let sizes = files.iter().flat_map(|f| (size(f) as u64).to_be_bytes());
    let modes = files.iter().flat_map(|f| (f.mode as u16).to_be_bytes());
    let inodes = files.iter().enumerate().map(|(i, f)| match f.inode {
        0 => i as u32 + 1000,
        n => n,
    });
    vec![
        (5008, 5, n, sizes.collect()),
        (1030, 3, n, modes.collect()),
        ints(1034, files.iter().map(|_| 1_700_000_000)),
        ints(1037, files.iter().map(|_| 0)),
        ints(1095, files.iter().map(|_| 1)),
        ints(1096, inodes),
        ints(1116, dir_of),
        texts(1117, &names),
        texts(1118, &dirs),
    ]
}

/// A package with these header values and payload bytes, without a digest
/// of the header.
pub fn package(values: &[V], payload: &[u8]) -> Vec<u8> {
    package_with(&[], values, payload)
}

/// The same with the header's SHA-256 in the signature, as rpm 4.14 and
/// later have it, and the space they reserve there.
pub fn signed(values: &[V], payload: &[u8]) -> Vec<u8> {
    let digest = text(273, &sha256(&table(values)));
    package_with(&[digest, (1008, 7, 40, vec![0; 40])], values, payload)
}

fn sha256(data: &[u8]) -> String {
    let hash = sha2::Sha256::digest(data);
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// Where the header starts and where it ends.
pub fn header_of(rpm: &[u8]) -> std::ops::Range<usize> {
    let be32 = |at: usize| u32::from_be_bytes(rpm[at..at + 4].try_into().unwrap()) as usize;
    let end = |at: usize| at + 16 + 16 * be32(at + 8) + be32(at + 12);
    let start = end(96).next_multiple_of(8);
    start..end(start)
}

/// With more values in the signature.
pub fn package_with(signature: &[V], values: &[V], payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; 96];
    out[..5].copy_from_slice(&[0xed, 0xab, 0xee, 0xdb, 3]);
    let usual = [(1000, 4, 1, vec![0, 0, 1, 0]), text(1002, "odd")];
    out.extend(table(&[signature, &usual].concat()));
    align(&mut out, 8);
    out.extend(table(values));
    out.extend(payload);
    out
}

/// The payload's SHA-256, as rpm 4.14 and later have it.
pub fn digest_tags(payload: &[u8]) -> Vec<V> {
    vec![texts(5092, &[&sha256(payload)]), ints(5093, [8])]
}

/// What the header says of `files` in format 4.
pub fn old_file_tags(files: &[F]) -> Vec<V> {
    let mut tags = file_tags(files);
    let sizes = std::mem::take(&mut tags[0].3);
    let sizes = sizes
        .chunks(8)
        .map(|b| u32::from_be_bytes(b[4..].try_into().unwrap()));
    tags[0] = ints(1028, sizes.collect::<Vec<_>>());
    tags
}

/// A package of format 4.
pub fn rpm(files: &[F], comp: Comp) -> Vec<u8> {
    let values = [text(1000, "demo"), text(1124, "cpio"), text(1125, "x")];
    let payload = compress(comp, &cpio(files));
    let values = [values.to_vec(), old_file_tags(files), digest_tags(&payload)];
    signed(&values.concat(), &payload)
}

/// An old one, without a digest and a list of files Duet knows.
pub fn rpm_unlisted(files: &[F], comp: Comp) -> Vec<u8> {
    package(&[text(1124, "cpio")], &compress(comp, &cpio(files)))
}

/// Of format 6, and as rpm writes it for a package with a file over 4 GiB.
pub fn rpm_stripped(files: &[F], comp: Comp) -> Vec<u8> {
    let payload = compress(comp, &stripped(files));
    let values = [
        vec![text(1124, "cpio")],
        file_tags(files),
        digest_tags(&payload),
    ];
    signed(&values.concat(), &payload)
}
