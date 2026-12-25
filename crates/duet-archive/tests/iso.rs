// SPDX-License-Identifier: MIT
//! T-6.1.6: disc images: the read-only conformance suite, images made by
//! genisoimage and xorriso (skipped, with a message, where they are not
//! installed), and hostile ones.

mod common;
mod iso_util;
mod tar_util;

use std::path::Path;
use std::process::Command;

use common::*;
use duet_archive::index::{MAX_LINK_HOPS, ROOT};
use duet_archive::iso::IsoFormat;
use duet_archive::{ArchiveFormat, ArchiveLimits, Formats, Probe};
use duet_types::{EntryKind, ErrorKind, UnixPathBuf, VPath};
use duet_vfs::mount::CancelToken;
use duet_vfs::{FileSystem, ListOpts, TypedProvider};
use futures_util::StreamExt;
use iso_util::*;
use tar_util::pattern;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

mod rock_local {
    duet_vfs::read_only_conformance!(super::IsoBackend::Local);
}
mod rock_spilled {
    duet_vfs::read_only_conformance!(super::IsoBackend::MemSpilled);
}
mod rock_in_ar {
    duet_vfs::read_only_conformance!(super::IsoBackend::Nested);
}

// ------------------------------------------------------------ helpers

/// Every path of the index, directories with a `/`, links with a target.
fn paths(index: &Index) -> Vec<String> {
    fn walk(index: &Index, id: u32, at: &str, out: &mut Vec<String>) {
        for (name, child) in index.children(id).unwrap() {
            let path = format!("{at}{name}");
            match index.kind(child) {
                EntryKind::Directory => {
                    out.push(format!("{path}/"));
                    walk(index, child, &format!("{path}/"), out);
                }
                EntryKind::Symlink => {
                    let target = index.metadata(child).symlink_target.unwrap();
                    out.push(format!("{path} -> {target}"));
                }
                _ => out.push(path),
            }
        }
    }
    let mut out = Vec::new();
    walk(index, ROOT, "", &mut out);
    out
}

async fn parse(bytes: &[u8]) -> std::sync::Arc<Index> {
    parse_with(bytes, ArchiveLimits::DEFAULT)
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

async fn fatal(bytes: &[u8], needle: &str) {
    let e = parse_with(bytes, ArchiveLimits::DEFAULT)
        .await
        .map(|i| paths(&i))
        .expect_err("should be refused");
    assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
    assert!(e.to_string().contains(needle), "{e}");
    assert!(e.to_string().contains("disc image"), "{e}");
}

fn rejected(index: &Index) -> Vec<String> {
    let all = index.rejected().iter();
    all.map(|r| format!("{}: {}", r.name, r.reason)).collect()
}

/// `bytes` in the world's `MemFs`, opened.
async fn open(bytes: &[u8]) -> (Keep, VPath) {
    let w = World::plain();
    w.remote.put("/t.iso", bytes);
    let root = nested("iso", vp("sftp://host/t.iso"));
    (keep(w, &root).await, root)
}

fn below(root: &VPath, path: &str) -> VPath {
    path.split('/')
        .fold(root.clone(), |p, c| p.join(c).unwrap())
}

async fn read(fs: &dyn FileSystem, p: &VPath) -> Vec<u8> {
    let mut r = fs.open_read(p).await.unwrap_or_else(|e| panic!("{e}"));
    let mut v = Vec::new();
    r.read_to_end(&mut v).await.unwrap();
    v
}

// ------------------------------------------------------------ well-formed

#[tokio::test]
async fn rock_ridge_names_modes_times_and_links() {
    let long = "n".repeat(255);
    let img = iso(
        Names::Rock,
        &[
            N::file("Mixed Case.txt", "a"),
            N::file(&long, "b"),
            N::link("up", "../x/./y"),
            N::link("abs", "/dir/in"),
            N::dir("dir", vec![N::file("in", "c")]),
            N::file("dated", "").field(b"TF", &[0x0a, 100, 1, 2, 3, 4, 5, 0, 1, 1, 1, 1, 1, 1, 1]),
            N::file("fifo", "").field(b"PX", &px(0o010_600)),
        ],
    );
    let i = parse(&img).await;
    let want = [
        "Mixed Case.txt".to_owned(),
        "abs -> /dir/in".into(),
        "dated".into(),
        "dir/".into(),
        "dir/in".into(),
        "fifo".into(),
        long,
        "up -> ../x/./y".into(),
    ];
    assert_eq!(paths(&i), want);
    assert_eq!(i.rejected_total(), 0);
    let meta = |p: &str| {
        let id = i.lookup(&UnixPathBuf::new(&format!("/{p}")).unwrap(), false);
        i.metadata(id.unwrap())
    };
    let m = meta("Mixed Case.txt");
    assert_eq!((m.mode, m.uid, m.size), (Some(0o644), Some(1000), 1));
    assert_eq!(m.modified.unwrap().secs, 1_700_000_000, "in its time zone");
    // The modification time comes first when there is no creation time.
    assert_eq!(meta("dated").modified.unwrap().secs, 946_782_245);
    assert_eq!(meta("fifo").kind, EntryKind::Fifo);
}

#[tokio::test]
async fn joliet_is_taken_when_there_is_no_rock_ridge() {
    let i = parse(&iso(
        Names::Joliet,
        &[
            N::file("Übung \u{1f600}.txt;1", "a"),
            N::dir("d", vec![N::file("no extension.;1", "b")]),
        ],
    ))
    .await;
    assert_eq!(paths(&i), ["d/", "d/no extension", "Übung \u{1f600}.txt"]);
}

#[tokio::test]
async fn plain_names_lose_their_version() {
    let nodes = ["A.TXT;1", "README.;1", "B;12", "C;X", "D"].map(|n| N::file(n, ""));
    let i = parse(&iso(Names::Plain, &nodes)).await;
    assert_eq!(paths(&i), ["A.TXT", "B", "C;X", "D", "README"]);
}

#[tokio::test]
async fn a_file_in_pieces_reads_and_seeks_as_one() {
    // Every piece but the last fills its blocks.
    let data = pattern(5 * SECTOR + 100, 3);
    let pieces = [0..2, 2..3, 3..6].map(|r: std::ops::Range<usize>| {
        data[r.start * SECTOR..(r.end * SECTOR).min(data.len())].to_vec()
    });
    let img = iso(
        Names::Rock,
        &[
            N::new("big", What::Pieces(pieces.to_vec())),
            N::file("after", "x"),
        ],
    );
    let (k, root) = open(&img).await;
    let p = root.join("big").unwrap();
    assert_eq!(
        k.world.vfs.stat(&p, false).await.unwrap().size,
        data.len() as u64
    );
    assert!(read(&*k.world.vfs, &p).await == data);
    let mut r = k.world.vfs.open_read(&p).await.unwrap();
    for at in [3 * SECTOR - 5, 10, 5 * SECTOR + 90, 2 * SECTOR, 0] {
        r.seek(std::io::SeekFrom::Start(at as u64)).await.unwrap();
        let mut got = [0u8; 10];
        r.read_exact(&mut got).await.unwrap();
        assert_eq!(got, data[at..at + 10], "at {at}");
    }
    r.seek(std::io::SeekFrom::End(0)).await.unwrap();
    assert_eq!(r.read(&mut [0; 4]).await.unwrap(), 0);
}

/// Rock Ridge keeps a directory that is too deep elsewhere: it is shown
/// where it belongs, and not twice.
#[tokio::test]
async fn moved_directories_are_shown_where_they_belong() {
    let nodes = |child: u32| {
        [
            N::dir(
                "rr_moved",
                vec![
                    N::dir("deep", vec![N::file("f", "x")]).field(b"RE", &[]),
                    N::dir("lost", vec![N::file("g", "y")]).field(b"RE", &[]),
                ],
            ),
            N::file("here", "").field(b"CL", &both(child)),
        ]
    };
    // Where `deep` is: its file comes first, right after the descriptors.
    let img = iso(Names::Rock, &nodes(20));
    let i = parse(&img).await;
    assert_eq!(
        paths(&i),
        [
            "here/",
            "here/f",
            "rr_moved/",
            "rr_moved/lost/",
            "rr_moved/lost/g"
        ]
    );
    fatal(
        &iso(Names::Rock, &nodes(19)),
        "a directory was expected here",
    )
    .await;
    fatal(&iso(Names::Rock, &nodes(1 << 30)), "the image ends here").await;
}

#[test]
fn detection() {
    let f = Formats::builtin();
    let n = f.probe_len();
    let img = iso(Names::Plain, &[]);
    assert_eq!(f.detect(&img[..n], Some("x.bin")), Some("iso"));
    assert_eq!(f.detect(b"", Some("X.ISO")), Some("iso"));
    assert_eq!(f.detect(&[0; 40_000], Some("x.img")), None);
    assert_eq!(IsoFormat.probe(&img[..n], None), Probe::Magic);
    assert_eq!(IsoFormat.probe(&img[..100], None), Probe::No);
}

// ------------------------------------------------------------ real images

/// A tree with what images are made of: mixed case, Unicode, links, a
/// directory nine levels down.
fn source_tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let deep = "1/2/3/4/5/6/7/8/9/deep file.txt";
    let files = [
        ("Some File.txt", pattern(5000, 1)),
        ("empty", Vec::new()),
        ("docs/Übergröße.md", pattern(100_000, 2)),
        (deep, b"deep".to_vec()),
    ];
    for (name, data) in &files {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }
    for i in 0..200 {
        let p = dir.join(format!("docs/file number {i}"));
        std::fs::write(p, format!("{i}")).unwrap();
    }
    std::os::unix::fs::symlink("docs/Übergröße.md", dir.join("link")).unwrap();
    files.map(|(n, d)| (n.to_owned(), d)).to_vec()
}

async fn check_real_image(program: &str, args: &[&str], rock: bool) {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    let files = source_tree(&tree);
    let img = dir.path().join("t.iso");
    let out = Command::new(program)
        .args(args)
        .arg("-o")
        .args([&img, &tree])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let (k, root) = open(&std::fs::read(&img).unwrap()).await;
    let fs = &*k.world.vfs;
    for (name, data) in files {
        let got = read(fs, &below(&root, &name)).await;
        assert!(got == data, "{program} {args:?}: {name}");
    }
    let mut listed = 0;
    let docs = root.join("docs").unwrap();
    let mut s = fs.read_dir(&docs, ListOpts::full());
    while let Some(c) = s.next().await {
        listed += c.unwrap().len();
    }
    assert_eq!(listed, 201);
    assert_eq!(k.lease.hidden_members(), 0, "{program} {args:?}");
    if rock {
        let link = fs.stat(&root.join("link").unwrap(), false).await.unwrap();
        assert_eq!(link.symlink_target.as_deref(), Some("docs/Übergröße.md"));
    }
}

#[tokio::test]
async fn images_made_by_genisoimage() {
    if !have_tool("genisoimage") {
        return;
    }
    for args in [
        &["-R", "-quiet"][..],
        &["-r", "-J", "-quiet"],
        &["-J", "-D", "-quiet", "-input-charset", "utf-8"],
    ] {
        check_real_image("genisoimage", args, args[0] != "-J").await;
    }
}

/// Long names and links in many folders, one or none per folder at worst:
/// what is read for them is not taken for a hostile image's.
#[tokio::test]
async fn an_image_of_long_names_is_not_refused() {
    if !have_tool("genisoimage") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    let target = format!("{}/end", "a folder/".repeat(66));
    let mut entries = 0;
    for f in 0..3000 {
        let folder = tree.join(format!("{f:04} {}", "n".repeat(200)));
        std::fs::create_dir_all(&folder).unwrap();
        entries += 1;
        for l in 0..[0, 1, 2, 9][f % 4] {
            let link = folder.join(format!("{l} {}", "l".repeat(230)));
            std::os::unix::fs::symlink(&target, link).unwrap();
            entries += 1;
        }
    }
    let img = dir.path().join("t.iso");
    let mut run = Command::new("genisoimage");
    let out = run
        .args(["-R", "-quiet", "-o"])
        .args([&img, &tree])
        .output();
    assert!(out.as_ref().unwrap().status.success(), "{out:?}");
    let limits = ArchiveLimits {
        max_members: entries + 1,
        ..ArchiveLimits::DEFAULT
    };
    let i = parse_with(&std::fs::read(&img).unwrap(), limits).await;
    let i = i.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!((i.member_count(), i.rejected_total()), (entries, 0));
}

#[tokio::test]
async fn images_made_by_xorriso() {
    if !have_tool("xorriso") {
        return;
    }
    check_real_image("xorriso", &["-as", "mkisofs", "-R", "-quiet"], true).await;
    check_real_image("xorriso", &["-as", "mkisofs", "-J", "-R"], true).await;
}

// ------------------------------------------------------------ hostile

#[tokio::test]
async fn loops_of_directories_end() {
    // The root is after the one file (block 19): block 20.
    let root = 20;
    let i = parse(&iso(
        Names::Rock,
        &[N::file("f", "x"), N::raw("again", root, 2048, 2)],
    ))
    .await;
    assert_eq!(paths(&i), ["f"]);
    assert!(
        rejected(&i)[0].starts_with("again: its folder"),
        "{:?}",
        rejected(&i)
    );

    // A hundred doors into one directory with a hundred doors to itself.
    let doors = |to| (0..100).map(move |i| N::raw(&format!("d{i}"), to, 4096 * 5, 2));
    let mut nodes: Vec<N> = vec![N::dir("a", doors(19).collect())];
    nodes.extend(doors(19));
    let i = parse(&iso(Names::Plain, &nodes)).await;
    assert_eq!(i.rejected_total(), 200);
    assert_eq!(paths(&i), ["a/"]);
}

#[tokio::test]
async fn overlapping_directories_do_not_add_up() {
    // Each is a block further on and reaches the same end; all is empty.
    let mut img = iso(Names::Plain, &[]);
    let end = img.len() / SECTOR;
    let empty = 1200;
    let (at, count) = (end + 200, 1000);
    let nodes: Vec<N> = (0..count)
        .map(|i| {
            N::raw(
                &format!("d{i}"),
                (at + i) as u32,
                ((empty - i) * SECTOR) as u32,
                2,
            )
        })
        .collect();
    img = iso(Names::Plain, &nodes);
    img.resize((at + empty) * SECTOR, 0);
    let limits = ArchiveLimits {
        max_members: 100_000,
        ..ArchiveLimits::DEFAULT
    };
    let e = parse_with(&img, limits).await.unwrap_err();
    assert!(e.message().contains("they overlap"), "{e}");
}

#[tokio::test]
async fn sizes_past_the_end_are_refused() {
    for names in [Names::Plain, Names::Rock] {
        fatal(&iso(names, &[N::raw("f", 19, 1 << 30, 0)]), "reaches past").await;
        fatal(
            &iso(names, &[N::raw("f", u32::MAX, u32::MAX, 0)]),
            "reaches past",
        )
        .await;
        fatal(
            &iso(names, &[N::file("f", [0; 9]), N::raw("d", 19, 1 << 28, 2)]),
            "the image ends here",
        )
        .await;
        fatal(
            &iso(names, &[N::raw("d", u32::MAX, 2048, 2)]),
            "the image ends here",
        )
        .await;
    }
    let img = iso(Names::Rock, &[N::file("f", pattern(9000, 1))]);
    for cut in (PRIMARY..img.len()).step_by(700) {
        let e = parse_with(&img[..cut], ArchiveLimits::DEFAULT).await;
        assert_eq!(e.unwrap_err().kind(), ErrorKind::Fatal, "cut at {cut}");
    }
}

#[tokio::test]
async fn a_root_past_the_last_block_is_refused() {
    let mut img = iso(Names::Plain, &[]);
    let root = 16 * SECTOR + 156;
    img[root + 1] = 1;
    img[root + 2..root + 6].fill(0xff);
    fatal(&img, "a block number is too large").await;
}

#[tokio::test]
async fn hostile_names_are_left_out() {
    let nodes: Vec<N> = [
        "..",
        ".",
        "a/b",
        "../../etc/passwd",
        "/abs",
        "nul\0",
        "C:x",
        "good",
    ]
    .iter()
    .map(|n| N::file(n, ""))
    .collect();
    let i = parse(&iso(Names::Rock, &nodes)).await;
    assert_eq!(paths(&i), ["good"]);
    assert_eq!(i.rejected_total(), 7);

    // A directory that is left out is not looked into.
    let i = parse(&iso(
        Names::Rock,
        &[
            N::dir("..", vec![N::file("x", "")]),
            N::dir("a/..", vec![N::file("y", "")]),
            N::file("twice", "1"),
            N::file("twice", "22"),
            N::link("evil", "/etc"),
            N::dir("evil", vec![N::file("passwd", "")]),
        ],
    ))
    .await;
    assert_eq!(paths(&i), ["evil/", "evil/passwd", "twice"]);
    assert_eq!(i.rejected_total(), 4);
    // `d/.` is not `d`.
    let dot = |n| N::dir(n, vec![N::file("inside", "")]);
    let i = parse(&iso(Names::Rock, &[N::dir("d", vec![dot(".")])])).await;
    assert_eq!((paths(&i), i.rejected_total()), (vec!["d/".to_owned()], 1));

    // Joliet: half a surrogate pair, and a slash.
    let mut img = iso(Names::Joliet, &[N::file("ab", ""), N::file("cd", "")]);
    for (from, to) in [(*b"\0a\0b", [0xd8, 0, 0, b'b']), (*b"\0c\0d", *b"\0c\0/")] {
        let at = img.windows(4).position(|w| w == from).unwrap();
        img[at..at + 4].copy_from_slice(&to);
    }
    let i = parse(&img).await;
    assert_eq!((paths(&i).len(), i.rejected_total()), (0, 2));
}

#[tokio::test]
async fn a_directory_too_deep_ends_the_descent() {
    let mut n = N::file("f", "");
    for _ in 0..300 {
        n = N::dir("d", vec![n]);
    }
    let i = parse(&iso(Names::Rock, &[n])).await;
    assert_eq!(paths(&i).len(), 256);
    assert_eq!(i.rejected_total(), 1);
}

#[tokio::test]
async fn continuation_areas_that_lead_in_circles_are_refused() {
    // The area is block 19: the first written.
    let circle = N {
        fields: ce(19, 0, 300),
        ..N::file(&"n".repeat(180), "")
    };
    fatal(&iso(Names::Rock, &[circle]), "lead on and on").await;
    let huge = N {
        fields: ce(19, 0, u32::MAX),
        ..N::file("a", "")
    };
    fatal(&iso(Names::Rock, &[huge]), "too large").await;
    let far = N {
        fields: ce(u32::MAX, 0, 10),
        ..N::file("a", "")
    };
    fatal(&iso(Names::Rock, &[far]), "the image ends here").await;
}

/// An image whose `files` records each go through `hops` continuation areas
/// of `len` bytes, each `apart` bytes after the last.
fn chains(files: usize, hops: u32, apart: u32, len: u32) -> Vec<u8> {
    let start = 19 + files as u32;
    let first = N {
        fields: ce(start, 0, len),
        ..N::file("f", "x")
    };
    let mut nodes = vec![first; files];
    let mut areas = vec![0; (hops * apart + len) as usize];
    for hop in 1..hops {
        let to = hop * apart;
        let next = ce(start + to / 2048, to % 2048, len);
        let at = (to - apart) as usize;
        areas[at..at + next.len()].copy_from_slice(&next);
    }
    nodes.push(N::file("areas", areas));
    iso(Names::Rock, &nodes)
}

/// Continuation areas count like directories.
#[tokio::test]
async fn long_chains_of_continuation_areas_are_refused() {
    for (apart, len) in [
        // Little ones far apart: a sector is read for each, every time.
        (80 << 10, 100),
        // Large ones in one sector: read once, gone through every time (as
        // far as the zeros after the first field, which end an area).
        (32, 1000),
    ] {
        let e = parse_with(&chains(200, 30, apart, len), ArchiveLimits::DEFAULT).await;
        let e = e.map(|_| ()).unwrap_err();
        assert!(e.message().contains("they overlap"), "{e}");
    }
    // A few such files are nothing to refuse an image for.
    let i = parse(&chains(20, 30, 80 << 10, 100)).await;
    assert_eq!(paths(&i), ["areas", "f"]);
}

#[tokio::test]
async fn malformed_records_are_refused_or_end_the_area() {
    for (at, value, needle) in [
        (0, 33, "too short"),
        (32, 250, "longer than its directory record"),
    ] {
        let n = N::file("f", "x").patch(at, value);
        fatal(&iso(Names::Plain, &[n]), needle).await;
    }
    let mut nodes = vec![N::file("f", ""); 58];
    nodes[57] = N::file("f", "").patch(0, 100);
    fatal(&iso(Names::Plain, &nodes), "crosses a sector").await;
    // A file whose last part never comes, or is another file's.
    let more = |name| N::raw(name, 19, 10, 0x80);
    fatal(&iso(Names::Plain, &[more("f")]), "last part is missing").await;
    fatal(
        &iso(Names::Plain, &[more("f"), N::file("g", "")]),
        "last part is missing",
    )
    .await;
    // Fields longer than the area, or empty.
    for bytes in [
        &b"NM\xff\x01"[..],
        b"NM\0\x01\0",
        b"NM\x04\x01",
        b"SL\x05\x01\0",
    ] {
        let n = N {
            fields: bytes.to_vec(),
            ..N::file("f", "x")
        };
        let i = parse(&iso(Names::Rock, &[n])).await;
        assert!(paths(&i).len() <= 1);
    }
    let mut img = iso(Names::Plain, &[]);
    img[PRIMARY + 128] = 1;
    fatal(&img, "block size").await;
}

#[tokio::test]
async fn what_cannot_be_read_is_listed_and_refused() {
    let mut zf = b"pz\x04\x0f".to_vec();
    zf.extend(both(7777));
    let img = iso(
        Names::Rock,
        &[
            N::file("zisofs", pattern(3000, 1)).field(b"ZF", &zf),
            N::file("interleaved", "x").patch(26, 1),
        ],
    );
    let (k, root) = open(&img).await;
    for (name, size, why) in [
        ("zisofs", 7777, "compressed"),
        ("interleaved", 1, "interleaved"),
    ] {
        let p = root.join(name).unwrap();
        assert_eq!(k.world.vfs.stat(&p, false).await.unwrap().size, size);
        let e = k.world.vfs.open_read(&p).await.err().unwrap();
        assert!(e.to_string().contains(why), "{e}");
    }
    // The size a zisofs file claims is held against what is stored.
    let mut zf = b"pz\x04\x0f".to_vec();
    zf.extend(both(u32::MAX));
    let bomb = N::file("bomb", "x").field(b"ZF", &zf);
    let mut img = iso(Names::Rock, &[bomb]);
    // Not of the whole image: that is large enough.
    img.resize(8 << 20, 0);
    fatal(&img, "bomb").await;
}

#[tokio::test]
async fn bombs_of_shared_data_are_refused() {
    let one = pattern(1 << 20, 1);
    let mut nodes = vec![N::file("f", &one)];
    nodes.extend((0..1000).map(|i| N::raw(&format!("g{i}"), 19, 1 << 20, 0)));
    let img = iso(Names::Plain, &nodes);
    // A gigabyte of one megabyte: hard links do that.
    let i = parse(&img).await;
    assert_eq!(paths(&i).len(), 1001);
    let limits = ArchiveLimits {
        max_total_size: 1 << 29,
        ..ArchiveLimits::DEFAULT
    };
    let e = parse_with(&img, limits).await.unwrap_err();
    assert!(e.message().contains("unpacks to more"), "{e}");
    let limits = ArchiveLimits {
        max_ratio: 100,
        ..ArchiveLimits::DEFAULT
    };
    let e = parse_with(&img, limits).await.unwrap_err();
    assert!(e.message().contains("bomb"), "{e}");
    let limits = ArchiveLimits {
        max_members: 900,
        ..ArchiveLimits::DEFAULT
    };
    let e = parse_with(&img, limits).await.unwrap_err();
    assert!(e.message().contains("900 entries"), "{e}");
}

#[tokio::test]
async fn long_chains_of_links_are_a_loop() {
    let n = MAX_LINK_HOPS + 5;
    let nodes: Vec<N> = (0..n)
        .map(|i| N::link(&format!("l{i}"), &format!("l{}", (i + 1) % n)))
        .collect();
    let (k, root) = open(&iso(Names::Rock, &nodes)).await;
    let e = k.world.vfs.stat(&root.join("l0").unwrap(), true).await;
    assert_eq!(e.unwrap_err().kind(), ErrorKind::Fatal);
}

#[tokio::test]
async fn images_without_iso_9660_say_what_they_are() {
    let descriptor = |i: usize, id: &[u8; 5], img: &mut Vec<u8>| {
        let at = (16 + i) * SECTOR;
        img[at..at + SECTOR].fill(0);
        img[at + 1..at + 6].copy_from_slice(id);
    };
    // UDF alone.
    let mut img = vec![0u8; 40 * SECTOR];
    for (i, id) in [b"BEA01", b"NSR03", b"TEA01"].into_iter().enumerate() {
        descriptor(i, id, &mut img);
    }
    let udf = "in a UDF file system, which Duet can\u{2019}t read";
    fatal(&img, udf).await;
    let f = Formats::builtin();
    assert_eq!(f.detect(&img[..f.probe_len()], None), Some("iso"));
    // UDF beside an ISO 9660 tree that only says so, or is empty.
    for (nodes, refused) in [
        (vec![], true),
        (
            vec![N::file(
                "README.TXT;1",
                "This disc contains a UDF file system",
            )],
            true,
        ),
        (vec![N::file("SETUP.EXE;1", "MZ")], false),
        (vec![N::file("README.TXT;1", "x"), N::file("B", "x")], false),
    ] {
        let mut img = iso(Names::Plain, &nodes);
        // The writer leaves room for one more after the terminator.
        descriptor(2, b"NSR02", &mut img);
        if refused {
            fatal(&img, udf).await;
        } else {
            assert_eq!(paths(&*parse(&img).await).len(), nodes.len());
        }
    }
    // Without the UDF, an empty disc is an empty disc.
    assert!(paths(&*parse(&iso(Names::Plain, &[])).await).is_empty());

    let mut raw = vec![0u8; 40 * SECTOR];
    raw[..12].copy_from_slice(b"\0\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\0");
    fatal(&raw, "2352-byte sectors").await;
    fatal(b"", "no ISO 9660").await;
    fatal(&[7; 100_000], "no ISO 9660").await;
}

#[tokio::test]
async fn a_cancelled_open_stops() {
    let mem = duet_vfs::memfs::MemFs::new();
    mem.put("/t.iso", &iso(Names::Rock, &[N::file("f", "")]));
    let mut src = source(mem, "/t.iso", "iso");
    src.options.cancel = CancelToken::new();
    src.options.cancel.cancel();
    let p = duet_archive::ArchiveProvider::new(IsoFormat, ArchiveLimits::DEFAULT);
    let e = TypedProvider::open_index(&p, &src).await;
    assert_eq!(e.map(|_| ()).unwrap_err().kind(), ErrorKind::Retryable);
}

/// Every byte of the descriptors, directories and Rock Ridge fields, set to
/// a few values: refused or listed, no panic, nothing outside.
#[tokio::test]
async fn any_byte_changed() {
    let long = "x".repeat(200);
    let img = iso(
        Names::Rock,
        &[
            N::link("l", "a/../b"),
            N::dir("d", vec![N::file(&long, "")]),
            N::new("p", What::Pieces(vec![vec![1; SECTOR], vec![2; 9]])),
        ],
    );
    let limits = ArchiveLimits {
        max_members: 1000,
        ..ArchiveLimits::DEFAULT
    };
    for at in PRIMARY..img.len() {
        if img[at] == 0 && at % 16 != 0 {
            continue;
        }
        for value in [0, 1, 0x7f, 0xff, img[at] ^ 0x80] {
            let mut bad = img.clone();
            bad[at] = value;
            if let Ok(i) = parse_with(&bad, limits).await {
                for p in paths(&i) {
                    let name = p.split(" -> ").next().unwrap();
                    assert!(!name.split('/').any(|c| c == ".."), "{p}");
                }
            }
        }
    }
}

#[tokio::test]
async fn cancelling_stops_in_the_middle_of_a_directory() {
    let files: Vec<N> = (0..5000).map(|i| N::file(&format!("f{i}"), "")).collect();
    let bytes = iso(Names::Rock, &files);
    let mem = duet_vfs::memfs::MemFs::new();
    mem.put("/t.iso", &bytes);
    let mut src = source(mem.clone(), "/t.iso", "iso");
    src.fs = std::sync::Arc::new(CancelAfter {
        inner: mem,
        token: src.options.cancel.clone(),
        after: bytes.len() as u64 / 3,
    });
    let p = duet_archive::ArchiveProvider::new(IsoFormat, ArchiveLimits::DEFAULT);
    let e = TypedProvider::open_index(&p, &src).await;
    assert_eq!(e.map(|_| ()).unwrap_err().kind(), ErrorKind::Retryable);
}
