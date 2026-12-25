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

/// A world that knows RAR, which the registry does not yet, and no program
/// to unpack it (`rar_unpack.rs` does).
fn world(remote: MemFs, limits: ArchiveLimits) -> World {
    let format = RarFormat {
        programs: Vec::new(),
        ..RarFormat::default()
    };
    let w = World::new(remote, limits);
    w.table
        .register_provider(std::sync::Arc::new(ArchiveProvider::new(format, limits)))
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
    open_with(bytes, ArchiveLimits::DEFAULT).await
}

async fn open_with(bytes: &[u8], limits: ArchiveLimits) -> Result<Opened, Box<VfsError>> {
    let w = world(MemFs::new(), limits);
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
    let stored = |name| Block5::packed(name, 0, 4, b"data").no_crc();
    let o = open(&rar5(&[
        Block5::packed("packed", PACKED, 100, b"??"),
        Block5::packed("packed-empty", PACKED, 0, b""),
        Block5::packed("newer", PACKED | 2, 100, b"??"),
        Block5::packed("large", PACKED | 14 << 10, 100, b"??"),
        Block5::file("secret", &[0; 16]).record(1, &key),
        blake(stored("blake"), hex(OF_DATA)),
        blake(stored("wrong-blake"), [9; 32]),
        Block5::packed("no-sum", PACKED, 100, b"??").no_crc(),
        Block5::packed("no-sum-empty", PACKED, 0, b"").no_crc(),
        Block5::packed("no-sum-stored", 0, 4, b"data").no_crc(),
        Block5::file("fine", b"x"),
    ]))
    .await;
    assert!(o.why_not("packed").await.contains("compressed"));
    assert!(o.why_not("newer").await.contains("version of RAR"));
    assert!(o.why_not("large").await.contains("1 GiB"));
    assert!(o.why_not("secret").await.contains("encrypted"));
    assert_eq!(o.read("blake").await.unwrap(), b"data");
    let e = o.read("wrong-blake").await.unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
    assert!(e.to_string().contains("BLAKE2"), "{e}");
    assert!(o.why_not("no-sum").await.contains("no checksum"));
    assert_eq!(o.read("no-sum-stored").await.unwrap(), b"data");
    assert_eq!(o.read("no-sum-empty").await.unwrap(), b"");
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

/// "Nothing in it" is believed only of a member that has nothing.
#[tokio::test]
async fn an_empty_file_has_no_data_and_no_checksum_of_any() {
    let mut key = numbers(&[0, 0]);
    key.push(15);
    key.extend([1; 32]);
    let o = open(&rar5(&[
        Block5::packed("data", PACKED, 0, b"??"),
        Block5::packed("data-no-sum", PACKED, 0, b"??").no_crc(),
        Block5::packed("sum", PACKED, 0, b"").with_crc(1),
        Block5::packed("newer", PACKED | 2, 0, b"??"),
        Block5::packed("secret", 0, 0, b"")
            .with_crc(1)
            .record(1, &key),
        Block5::packed("secret-empty", 0, 0, b"").record(1, &key),
        Block5::packed("stored-sum", 0, 0, b"").with_crc(1),
        Block5::packed("stored", 0, 0, b""),
        Block5::link("same", 4, "sum"),
    ]))
    .await;
    assert_eq!(o.tab.hidden_members(), 0);
    assert!(o.why_not("data").await.contains("damaged"));
    assert!(o.why_not("data-no-sum").await.contains("no checksum"));
    assert!(o.why_not("sum").await.contains("damaged"));
    assert!(o.why_not("same").await.contains("damaged"));
    assert!(o.why_not("newer").await.contains("version of RAR"));
    assert!(o.why_not("secret").await.contains("encrypted"));
    let e = o.read("stored-sum").await.unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
    for name in ["secret-empty", "stored"] {
        assert_eq!(o.read(name).await.unwrap(), b"", "{name}");
    }
    // RAR 4, where a member always has a checksum.
    let mut b = Block4::entry(0, 0o100_600, b"data", &[], b"??", Some((2, 0)));
    b.fields[18] = 0x33;
    let o = open(&rar4(&[b])).await;
    assert!(o.why_not("data").await.contains("damaged"));
}

#[tokio::test]
async fn only_a_directory_is_named_like_one() {
    let mut slash = Block5::dir("dir/");
    slash.extra.clear();
    let five = rar5(&[
        Block5::file("file/", b"x"),
        Block5::file("empty/", b""),
        // The archive's root, were they directories.
        Block5::file("/", b""),
        Block5::file("./", b""),
        Block5::link("link/", 1, "ok"),
        Block5::file("ok", b"x"),
        Block5::link("same/", 4, "ok"),
        // Nor can it be meant by a later one.
        Block5::link("to-file", 4, "file"),
        slash,
    ]);
    let four = rar4(&[
        Block4::file("file\\", b"x"),
        Block4::file("empty/", b""),
        Block4::link("link/", "ok"),
        Block4::entry(0, 0o010_600, b"fifo/", &[], b"", None),
        Block4::file("ok", b"x"),
        Block4::dir("dir\\"),
    ]);
    for (bytes, hidden) in [(five, 7), (four, 4)] {
        let o = open(&bytes).await;
        assert_eq!(o.tab.hidden_members(), hidden);
        for name in ["file", "empty", "link", "same", "to-file", "fifo"] {
            let e = o.w.vfs.stat(&o.at(name), false).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::NotFound, "{name}");
        }
        let d = o.w.vfs.stat(&o.at("dir"), false).await.unwrap();
        assert_eq!(d.kind, EntryKind::Directory);
        assert_eq!(o.read("ok").await.unwrap(), b"x");
    }
}

#[tokio::test]
async fn a_hard_link_means_what_the_index_calls_so() {
    let o = open(&rar5(&[
        Block5::file("./d//a", b"data"),
        Block5::file("../up", b"outside"),
        Block5::link("one", 4, "d/a"),
        Block5::link("two", 5, "./d/./a"),
        Block5::link("d/./three", 4, "one"),
        Block5::link("four", 4, "d//three"),
        Block5::link("out", 4, "../up"),
    ]))
    .await;
    // The rejected name, and the link to it.
    assert_eq!(o.tab.hidden_members(), 2);
    for name in ["d/a", "one", "two", "d/three", "four"] {
        assert_eq!(o.read(name).await.unwrap(), b"data", "{name}");
    }
}

#[tokio::test]
async fn a_hard_link_that_says_it_is_something_else() {
    let sum = crc32fast::hash(b"data");
    let same = |name, size, sum| Block5::link_with(name, 4, "f", size, sum);
    let mut key = numbers(&[0, 2]);
    key.push(15);
    key.extend([1; 32]);
    let o = open(&rar5(&[
        Block5::file("f", b"data"),
        same("nothing", 0, 0),
        same("size", 4, 0),
        same("sum", 0, sum),
        same("both", 4, sum),
        same("other-size", 5, 0),
        same("other-sum", 0, sum ^ 1),
        same("size-of-other-sum", 4, sum ^ 1),
        // To one of those: it is not there.
        Block5::link("next", 4, "other-size"),
        // Checksums of encrypted ones may be keyed.
        Block5::file("secret", b"data").record(1, &key),
        Block5::link_with("secret-same", 4, "secret", 4, sum ^ 1),
        Block5::link_with("secret-other", 4, "secret", 5, 0),
    ]))
    .await;
    assert_eq!(o.tab.hidden_members(), 5);
    for name in ["nothing", "size", "sum", "both"] {
        assert_eq!(o.read(name).await.unwrap(), b"data", "{name}");
    }
    assert!(o.why_not("secret-same").await.contains("encrypted"));
    for name in ["other-size", "other-sum", "size-of-other-sum", "next"] {
        let e = o.w.vfs.stat(&o.at(name), false).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound, "{name}");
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
    // Together, though each is allowed.
    let half = |name| Block5::packed(name, PACKED, 1 << 29, &[0; 1 << 20]);
    let limits = ArchiveLimits {
        max_total_size: (1 << 30) - 1,
        ..ArchiveLimits::DEFAULT
    };
    assert!(open_with(&rar5(&[half("a")]), limits).await.is_ok());
    let e = open_with(&rar5(&[half("a"), half("b")]), limits).await;
    let e = e.err().expect("refused").to_string();
    assert!(e.contains("archive_max_total_size"), "{e}");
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
    let with = Formats::builtin().with(RarFormat::default());
    assert_eq!(with.detect(&bytes, Some("a")), Some("rar"));
    assert_eq!(with.detect(b"", Some("A.RAR")), Some("rar"));
}

/// With a record of its BLAKE2sp.
fn blake(b: Block5, sum: [u8; 32]) -> Block5 {
    let mut hash = numbers(&[0]);
    hash.extend(sum);
    b.record(2, &hash)
}

/// The BLAKE2sp of nothing and of `data`, by Python's `hashlib`.
const OF_NOTHING: &str = "dd0e891776933f43c7d032b08a917e25741f8aa9a12c12e1cac8801500f2ca4f";
const OF_DATA: &str = "fd3ba98f134ab71e08052c5c8804e4f6064e62bb1382daf89afca6a8a143f056";

fn hex(s: &str) -> [u8; 32] {
    std::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
}

#[tokio::test]
async fn an_empty_file_may_have_the_blake2_of_nothing() {
    let empty = |name| Block5::packed(name, PACKED, 0, b"");
    let o = open(&rar5(&[
        blake(empty("right").no_crc(), hex(OF_NOTHING)),
        blake(empty("both"), hex(OF_NOTHING)),
        blake(empty("wrong").no_crc(), [9; 32]),
        blake(empty("wrong-beside-crc"), [9; 32]),
    ]))
    .await;
    assert_eq!(o.read("right").await.unwrap(), b"");
    assert_eq!(o.read("both").await.unwrap(), b"");
    assert!(o.why_not("wrong").await.contains("damaged"));
    assert!(o.why_not("wrong-beside-crc").await.contains("damaged"));
}

#[tokio::test]
async fn a_hard_link_with_the_blake2_of_something_else() {
    let same = |name| Block5::link(name, 4, "f");
    let mut key = numbers(&[0, 2]);
    key.push(15);
    key.extend([1; 32]);
    let o = open(&rar5(&[
        blake(Block5::file("f", b"data"), hex(OF_DATA)),
        same("none"),
        blake(same("zero"), [0; 32]),
        blake(same("right"), hex(OF_DATA)),
        blake(same("wrong"), [9; 32]),
        // Of an encrypted one it may be keyed.
        blake(Block5::file("secret", b"data").record(1, &key), [8; 32]),
        blake(Block5::link("secret-same", 4, "secret"), [9; 32]),
    ]))
    .await;
    assert_eq!(o.tab.hidden_members(), 1);
    for name in ["none", "zero", "right"] {
        assert_eq!(o.read(name).await.unwrap(), b"data", "{name}");
    }
    let e = o.w.vfs.stat(&o.at("wrong"), false).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);
    assert!(o.why_not("secret-same").await.contains("encrypted"));
}

/// Folders and links have none that anybody would see.
#[tokio::test]
async fn data_that_would_be_dropped_is_not() {
    let with_data = |mut b: Block5| {
        b.data = b"more".to_vec();
        b.claims = Some(4);
        b
    };
    let o = open(&rar5(&[
        Block5::file("f", b"data"),
        with_data(Block5::dir("dir")),
        with_data(Block5::link("soft", 1, "f")),
        with_data(Block5::link("hard", 4, "f")),
        with_data(Block5::link("copy", 5, "f")),
    ]))
    .await;
    assert_eq!(o.tab.hidden_members(), 4);
    let mut dir = Block4::dir("dir");
    dir.fields[..4].copy_from_slice(&4u32.to_le_bytes());
    dir.data = b"more".to_vec();
    let fifo = Block4::entry(0, 0o010_600, b"fifo", &[], b"more", None);
    let o = open(&rar4(&[dir, fifo, Block4::link("link", "f")])).await;
    assert_eq!(o.tab.hidden_members(), 2);
    let l = o.w.vfs.stat(&o.at("link"), false).await.unwrap();
    assert_eq!(l.symlink_target.as_deref(), Some("f"));
}
