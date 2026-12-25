// SPDX-License-Identifier: MIT
//! RAR archives as folders (T-6.1.5), as far as that takes no unpacking
//! program: the index, stored members, and what is refused. The archives
//! are put together by hand (`rar_support`).

mod common;
mod rar_support;

use async_trait::async_trait;
use common::*;
use duet_archive::rar::RarFormat;
use duet_archive::{ArchiveLimits, ArchiveProvider, Formats};
use duet_types::{Caps, EntryKind, ErrorKind, Timestamp, UnixPathBuf, VPath, VfsError};
use duet_vfs::conformance::{Features, Mounted, ReadOnlyBackend, Tree, TreeEntry};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::MountLease;
use rar_support::*;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// A world that knows RAR, which the registry does not yet.
fn world(remote: MemFs, limits: ArchiveLimits) -> World {
    let w = World::new(remote, limits);
    w.table
        .register_provider(std::sync::Arc::new(ArchiveProvider::new(RarFormat, limits)))
        .unwrap();
    w
}

// --------------------------------------------------------- conformance

#[derive(Clone, Copy, Debug)]
enum Place {
    Local,
    Mem,
    /// The parent cannot seek: copied first.
    MemSpilled,
    /// Stored inside another RAR.
    Nested,
}

#[derive(Clone, Copy, Debug)]
struct RarBackend {
    place: Place,
    v5: bool,
}

fn archive(tree: &Tree, v5: bool) -> Vec<u8> {
    let entries = tree.entries.iter();
    if v5 {
        let all: Vec<_> = entries
            .map(|e| match e {
                TreeEntry::File { path, contents } => Block5::file(path, contents),
                TreeEntry::Dir { path, .. } => Block5::dir(path),
                TreeEntry::Symlink { path, target } => Block5::link(path, 1, target),
            })
            .collect();
        rar5(&all)
    } else {
        let all: Vec<_> = entries
            .map(|e| match e {
                TreeEntry::File { path, contents } => {
                    Block4::file(&path.replace('/', "\\"), contents)
                }
                TreeEntry::Dir { path, .. } => Block4::dir(&path.replace('/', "\\")),
                TreeEntry::Symlink { path, target } => {
                    Block4::link(&path.replace('/', "\\"), target)
                }
            })
            .collect();
        rar4(&all)
    }
}

#[async_trait]
impl ReadOnlyBackend for RarBackend {
    fn features(&self) -> Features {
        Features {
            symlinks: true,
            explicit_dirs: true,
            expected_caps: Caps::RANDOM_READ | Caps::CHEAP_STAT,
        }
    }

    async fn build(&self, tree: &Tree) -> Mounted {
        let bytes = archive(tree, self.v5);
        let mem = match self.place {
            Place::MemSpilled => {
                MemFs::new().with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK)
            }
            _ => MemFs::new(),
        };
        let w = world(mem, ArchiveLimits::DEFAULT);
        let root = match self.place {
            Place::Local => {
                let file = w.dir.path().join("t.rar");
                std::fs::write(&file, &bytes).unwrap();
                nested(
                    "rar",
                    VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap()),
                )
            }
            Place::Mem | Place::MemSpilled => {
                w.remote.put("/a/t.rar", &bytes);
                nested("rar", vp("sftp://host/a/t.rar"))
            }
            Place::Nested => {
                let outer = rar5(&[Block5::file("x", b"pad"), Block5::file("t.rar", &bytes)]);
                w.remote.put("/a/outer.rar", &outer);
                let outer = nested("rar", vp("sftp://host/a/outer.rar"));
                nested("rar", outer.join("t.rar").unwrap())
            }
        };
        let fs = w.vfs.clone();
        let keep = keep(w, &root).await;
        Mounted {
            fs,
            root,
            keep: Box::new(keep),
        }
    }
}

macro_rules! conformance {
    ($($m:ident => $place:expr, $v5:expr;)*) => {$(
        mod $m {
            #[allow(unused_imports)]
            use super::*;
            duet_vfs::read_only_conformance!(RarBackend { place: $place, v5: $v5 });
        }
    )*};
}

conformance! {
    rar5_local => Place::Local, true;
    rar5_mem => Place::Mem, true;
    rar5_spilled => Place::MemSpilled, true;
    rar5_in_rar => Place::Nested, true;
    rar4_local => Place::Local, false;
}

// ------------------------------------------------------------- helpers

struct Opened {
    w: World,
    root: VPath,
    tab: MountLease,
}

async fn try_open(bytes: &[u8]) -> Result<Opened, Box<VfsError>> {
    let w = world(MemFs::new(), ArchiveLimits::DEFAULT);
    w.remote.put("/t.rar", bytes);
    let root = nested("rar", vp("sftp://host/t.rar"));
    let tab = w.table.mount(root.mount(), "tab").await?;
    Ok(Opened { w, root, tab })
}

async fn open(bytes: &[u8]) -> Opened {
    try_open(bytes).await.unwrap_or_else(|e| panic!("{e}"))
}

async fn refusal(bytes: &[u8]) -> String {
    let e = try_open(bytes).await.err().expect("refused");
    assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
    e.to_string()
}

impl Opened {
    fn at(&self, path: &str) -> VPath {
        path.split('/')
            .fold(self.root.clone(), |p, n| p.join(n).unwrap())
    }

    async fn read(&self, path: &str) -> std::io::Result<Vec<u8>> {
        let opened = self.w.vfs.open_read(&self.at(path)).await;
        let mut v = Vec::new();
        opened
            .map_err(std::io::Error::other)?
            .read_to_end(&mut v)
            .await?;
        Ok(v)
    }

    async fn why_not(&self, path: &str) -> String {
        let e = self.w.vfs.open_read(&self.at(path)).await.err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
        e.to_string()
    }
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n as u32).map(|i| (i * 7 / 5) as u8).collect()
}

/// Method 3 without anything else.
const PACKED: u64 = 3 << 7;

// ------------------------------------------------------------- members

#[tokio::test]
async fn stored_members_read_in_place_and_are_checked() {
    let data = pattern(400_000);
    let mut bad5 = rar5(&[Block5::file("bad", &data), Block5::file("good", b"x")]);
    let mut bad4 = rar4(&[Block4::file("bad", &data), Block4::file("good", b"x")]);
    for bytes in [&mut bad5, &mut bad4] {
        let o = open(bytes).await;
        assert!(o.read("bad").await.unwrap() == data);
        let caps = o.w.vfs.caps_for(&o.at("bad"));
        assert!(caps.contains(Caps::RANDOM_READ | Caps::CHEAP_SEEK));
        let mut r = o.w.vfs.open_read(&o.at("bad")).await.unwrap();
        for pos in [300_000usize, 5, 399_990] {
            r.seek(std::io::SeekFrom::Start(pos as u64)).await.unwrap();
            let mut b = [0u8; 10];
            r.read_exact(&mut b).await.unwrap();
            assert_eq!(b, data[pos..pos + 10]);
        }
        // One wrong byte, also behind the back of a reader who skips it.
        bytes[200_000] ^= 1;
        let o = open(bytes).await;
        let e = o.read("bad").await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
        let mut r = o.w.vfs.open_read(&o.at("bad")).await.unwrap();
        r.seek(std::io::SeekFrom::End(-1)).await.unwrap();
        let e = r.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
        assert_eq!(o.read("good").await.unwrap(), b"x");
    }
}

/// A solid archive's stored members do not depend on the packed ones
/// around them.
#[tokio::test]
async fn stored_members_of_a_solid_archive() {
    let mut five = b"Rar!\x1a\x07\x01\x00".to_vec();
    Block5::main(4).write(&mut five);
    for b in [
        Block5::packed("packed", PACKED, 100, b"??"),
        Block5::file("one", b"first"),
        Block5::packed("more", PACKED | 0x40, 100, b"??"),
        Block5::file("two", b"second"),
        Block5::end(),
    ] {
        b.write(&mut five);
    }
    let mut four = b"Rar!\x1a\x07\x00".to_vec();
    Block4::main(8).write(&mut four);
    let mut packed = Block4::entry(0x10, 0o100_600, b"packed", &[], b"??", Some((2, 100)));
    packed.fields[18] = 0x33;
    for b in [
        packed,
        Block4::entry(0x10, 0o100_600, b"one", &[], b"first", None),
        Block4::file("two", b"second"),
        Block4::end(),
    ] {
        b.write(&mut four);
    }
    for bytes in [five, four] {
        let o = open(&bytes).await;
        assert_eq!(o.read("two").await.unwrap(), b"second");
        assert_eq!(o.read("one").await.unwrap(), b"first");
        assert!(o.why_not("packed").await.contains("compressed"));
        let packed = o.at("packed");
        assert_eq!(o.w.vfs.stat(&packed, false).await.unwrap().size, 100);
        assert!(!o.w.vfs.caps_for(&packed).contains(Caps::CHEAP_SEEK));
        let order = ["packed", "one", "two"].map(|n| o.w.vfs.read_locality(&o.at(n)));
        assert!(order.is_sorted() && order[0].is_some());
    }
}

#[tokio::test]
async fn details_come_through() {
    let o = open(&rar5(&[
        Block5::file("d/file", b"data"),
        Block5::dir("d"),
        Block5::link("link", 1, "d/file"),
        Block5::link("hard", 4, "d/file"),
        Block5::link("copy", 5, "hard"),
    ]))
    .await;
    assert_eq!(o.tab.hidden_members(), 0);
    let m = o.w.vfs.stat(&o.at("d/file"), false).await.unwrap();
    assert_eq!(m.mode, Some(0o640));
    assert_eq!(m.modified, Some(Timestamp::new(1_700_000_000, 0)));
    let d = o.w.vfs.stat(&o.at("d"), false).await.unwrap();
    assert_eq!((d.kind, d.mode), (EntryKind::Directory, Some(0o755)));
    let l = o.w.vfs.stat(&o.at("link"), false).await.unwrap();
    assert_eq!(l.symlink_target.as_deref(), Some("d/file"));
    for name in ["link", "hard", "copy"] {
        assert_eq!(o.read(name).await.unwrap(), b"data", "{name}");
    }

    // RAR 4 keeps a link's target as data.
    let fifo = Block4::entry(0, 0o010_600, b"fifo", &[], b"", None);
    let o = open(&rar4(&[
        Block4::file("d\\file", b"data"),
        Block4::link("link", "d/file"),
        fifo,
    ]))
    .await;
    assert_eq!(o.read("link").await.unwrap(), b"data");
    let f = o.w.vfs.stat(&o.at("fifo"), false).await.unwrap();
    assert_eq!(f.kind, EntryKind::Fifo);
}

/// A damaged target must not lead somewhere else.
#[tokio::test]
async fn a_damaged_link_target_is_left_out() {
    let mut bytes = rar4(&[Block4::link("link", "target"), Block4::file("tarset", b"x")]);
    let at = bytes.windows(6).position(|w| w == b"target").unwrap();
    bytes[at + 3] = b's';
    let o = open(&bytes).await;
    assert_eq!(o.tab.hidden_members(), 1);
    let e = o.w.vfs.stat(&o.at("link"), false).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);
}

#[tokio::test]
async fn what_cannot_be_read_yet_says_why() {
    let mut key = numbers(&[0, 0]);
    key.push(15);
    key.extend([1; 32]);
    let mut hash = numbers(&[0]);
    hash.extend([9; 32]);
    // Without its CRC-32: the file's flags are its first byte.
    let mut blake = Block5::packed("blake", 0, 4, b"data").record(2, &hash);
    blake.fields[0] &= !0x04;
    let crc_at = 1 + 1 + 3 + 4;
    blake.fields.drain(crc_at..crc_at + 4);
    let o = open(&rar5(&[
        Block5::packed("packed", PACKED, 100, b"??"),
        Block5::packed("packed-empty", PACKED, 0, b""),
        Block5::packed("newer", PACKED | 2, 100, b"??"),
        Block5::packed("large", PACKED | 14 << 10, 100, b"??"),
        Block5::file("secret", &[0; 16]).record(1, &key),
        blake,
        Block5::file("fine", b"x"),
    ]))
    .await;
    assert!(o.why_not("packed").await.contains("compressed"));
    assert!(o.why_not("newer").await.contains("version of RAR"));
    assert!(o.why_not("large").await.contains("1 GiB"));
    assert!(o.why_not("secret").await.contains("encrypted"));
    assert!(o.why_not("blake").await.contains("BLAKE2"));
    assert_eq!(o.read("packed-empty").await.unwrap(), b"");
    assert_eq!(o.read("fine").await.unwrap(), b"x");
    let t = o.w.vfs.content_traits(&o.at("secret"));
    assert!(t.confidential && t.checked_at_end);
    assert!(!o.w.vfs.content_traits(&o.at("fine")).confidential);

    let mut locked = b"Rar!\x1a\x07\x00".to_vec();
    Block4::main(0x80).write(&mut locked);
    locked.extend([0x55; 50]);
    assert!(refusal(&locked).await.contains("names are encrypted"));

    // A part, by the archive's own word or by a member's.
    let mut part = b"Rar!\x1a\x07\x01\x00".to_vec();
    Block5::main(1).write(&mut part);
    Block5::file("a", b"x").write(&mut part);
    assert!(refusal(&part).await.contains("split archive"));
    let mut half = Block5::file("a", b"x");
    half.flags = 0x10;
    assert!(refusal(&rar5(&[half])).await.contains("split archive"));
}

// ------------------------------------------------------------- hostile

#[tokio::test]
async fn hostile_names_and_links_are_left_out() {
    let names = [
        "../up",
        "/abs",
        "a/../../b",
        "C:/x",
        "a\\..\\..\\b",
        "nul\0",
    ];
    let mut five: Vec<_> = names.iter().map(|n| Block5::file(n, b"x")).collect();
    let mut four: Vec<_> = names.iter().map(|n| Block4::file(n, b"x")).collect();
    // Links to nothing, to a later member, of no known kind.
    five.extend([
        Block5::link("hard", 4, "ok"),
        Block5::link("up", 4, "../up/there"),
        Block5::link("odd", 77, "ok"),
        Block5::link("empty", 1, ""),
        Block5::link("out", 1, "../../etc/passwd"),
        Block5::file("ok", b"first"),
        Block5::file("ok", b"later"),
    ]);
    four.extend([
        // A target that is too long, and one that is packed.
        Block4::link("long", &"t".repeat(5000)),
        {
            let mut b = Block4::link("packed", "target");
            b.fields[18] = 0x33;
            b
        },
        Block4::link("out", "/../../etc/passwd"),
        Block4::file("ok", b"first"),
        Block4::file("ok", b"later"),
    ]);
    // Six names, the links, and the member that a later one replaces.
    for (bytes, hidden) in [(rar5(&five), 6 + 4 + 1), (rar4(&four), 6 + 2 + 1)] {
        let o = open(&bytes).await;
        assert_eq!(o.tab.hidden_members(), hidden);
        assert_eq!(o.read("ok").await.unwrap(), b"later");
        let e = o.w.vfs.open_read(&o.at("out")).await.err().unwrap();
        assert_eq!(e.kind(), ErrorKind::NotFound, "leads nowhere");
    }
}

#[tokio::test]
async fn a_member_of_unknown_size() {
    let unknown = |mut b: Block5| {
        b.fields[0] |= 0x08;
        b
    };
    let o = open(&rar5(&[
        unknown(Block5::file("stored", b"data")),
        unknown(Block5::packed("packed", PACKED, 0, b"??")),
    ]))
    .await;
    assert_eq!(o.read("stored").await.unwrap(), b"data");
    assert_eq!(o.tab.hidden_members(), 1);
}

#[tokio::test]
async fn bombs_are_refused_by_what_they_declare() {
    let bomb = Block5::packed("bomb", PACKED, 1 << 38, &[0; 1000]);
    assert!(refusal(&rar5(&[bomb])).await.contains("archive_max_ratio"));
    // The same file a hundred thousand times over.
    let mut links = vec![Block5::file("f", &vec![0; 1 << 20])];
    links.extend((0..100_000).map(|i| Block5::link(&format!("l{i}"), 4, "f")));
    assert!(refusal(&rar5(&links)).await.contains("raise archive_max_"));
}

#[tokio::test]
async fn a_replaced_container_is_noticed() {
    let o = open(&rar5(&[Block5::file("a", b"data")])).await;
    let other = rar5(&[Block5::file("a", b"other data")]);
    o.w.remote.put("/t.rar", &other);
    let e = o.w.vfs.open_read(&o.at("a")).await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
}

/// Not in the registry until packed members can be read.
#[test]
fn nobody_is_offered_rar_yet() {
    let bytes = rar5(&[Block5::file("a", b"x")]);
    assert_eq!(Formats::builtin().detect(&bytes, Some("a.rar")), None);
    let with = Formats::builtin().with(RarFormat);
    assert_eq!(with.detect(&bytes, Some("a")), Some("rar"));
    assert_eq!(with.detect(b"", Some("A.RAR")), Some("rar"));
}
