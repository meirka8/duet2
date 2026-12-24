// SPDX-License-Identifier: MIT
//! T-6.1.3 (read): the zip format end to end -- archives from real tools
//! (Info-ZIP, 7-Zip; `tests/fixtures/zip/`), names in every encoding, zip64,
//! prepended data, encryption, member streams -- its hostile inputs, and
//! the read-only conformance suite against zip archives mounted through
//! the router: on the local disk, in `MemFs`, spilled from a `MemFs` that
//! cannot seek, and zip inside zip (both member methods).

mod common;
mod zip_support;

use std::sync::Arc;

use common::*;
use duet_archive::zip::{Encryption, ZipFormat, ZipLocator};
use duet_archive::{ArchiveIndex, ArchiveLimits, ArchiveProvider, Formats, RejectReason};
use duet_types::{Caps, EntryKind, ErrorKind, UnixPathBuf, VPath};
use duet_vfs::memfs::MemFs;
use duet_vfs::{FileSystem, ListOpts, TypedProvider};
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use zip_support::*;

// ------------------------------------------------------------ conformance

mod zip_local {
    duet_vfs::read_only_conformance!(super::ZipBackend::Local);
}

mod zip_in_memfs {
    duet_vfs::read_only_conformance!(super::ZipBackend::Mem);
}

mod zip_spilled {
    duet_vfs::read_only_conformance!(super::ZipBackend::MemSpilled);
}

mod zip_in_deflated_zip {
    duet_vfs::read_only_conformance!(super::ZipBackend::NestedInDeflated);
}

mod zip_in_stored_zip {
    duet_vfs::read_only_conformance!(super::ZipBackend::NestedInStored);
}

// ------------------------------------------------------------ helpers

type Index = ArchiveIndex<ZipLocator>;

async fn parse_with(bytes: &[u8], limits: ArchiveLimits) -> duet_types::Result<Arc<Index>> {
    let mem = MemFs::new();
    mem.put("/t.zip", bytes);
    let src = source(mem, "/t.zip", "zip");
    TypedProvider::open_index(&ArchiveProvider::new(ZipFormat, limits), &src).await
}

async fn parse(bytes: &[u8]) -> duet_types::Result<Arc<Index>> {
    parse_with(bytes, ArchiveLimits::DEFAULT).await
}

async fn fatal(bytes: &[u8], needle: &str) {
    let err = parse(bytes).await.expect_err("should be refused");
    assert_eq!(err.kind(), ErrorKind::Fatal, "{err}");
    assert!(err.to_string().contains(needle), "{needle:?} not in: {err}");
    assert!(err.to_string().contains("zip archive"), "{err}");
}

fn root_names(index: &Index) -> Vec<String> {
    let mut v: Vec<String> = index
        .children(duet_archive::index::ROOT)
        .unwrap()
        .map(|(n, _)| n.to_string())
        .collect();
    v.sort();
    v
}

fn rejected(index: &Index) -> Vec<RejectReason> {
    index.rejected().iter().map(|r| r.reason.clone()).collect()
}

/// `bytes` at `sftp://host/a/<name>`, as a `zip:` mount root.
fn put(w: &World, name: &str, bytes: &[u8]) -> VPath {
    w.remote.put(&format!("/a/{name}"), bytes);
    nested("zip", vp(&format!("sftp://host/a/{name}")))
}

fn fixture(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/zip")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

async fn try_read(fs: &dyn FileSystem, p: &VPath) -> duet_types::Result<Vec<u8>> {
    let mut r = fs.open_read(p).await?;
    let mut v = Vec::new();
    r.read_to_end(&mut v)
        .await
        .map_err(|e| Box::new(duet_types::VfsError::from_io(e)))?;
    Ok(v)
}

async fn read(fs: &dyn FileSystem, p: &VPath) -> Vec<u8> {
    try_read(fs, p)
        .await
        .unwrap_or_else(|e| panic!("reading {p}: {e}"))
}

async fn list(fs: &dyn FileSystem, p: &VPath) -> Vec<String> {
    let mut s = fs.read_dir(p, ListOpts::full());
    let mut v = Vec::new();
    while let Some(c) = s.next().await {
        v.extend(c.unwrap().into_iter().map(|e| e.name));
    }
    v.sort();
    v
}

fn at(root: &VPath, rel: &str) -> VPath {
    let mut p = root.clone();
    for c in rel.split('/') {
        p = p.join(c).unwrap();
    }
    p
}

fn big_text() -> Vec<u8> {
    b"compressible line\n".repeat(2000)
}

// ------------------------------------------------------------ real tools

#[tokio::test]
async fn info_zip_archives_list_and_read() {
    for f in ["infozip.zip", "infozip_x.zip"] {
        let w = World::plain();
        let root = put(&w, f, &fixture(f));
        assert_eq!(
            list(&*w.vfs, &root).await,
            vec!["café-日本.txt", "dir", "empty", "hello.txt", "link"],
            "{f}"
        );
        assert_eq!(
            list(&*w.vfs, &at(&root, "dir")).await,
            vec!["big.txt", "sub", "up"]
        );
        assert_eq!(read(&*w.vfs, &at(&root, "hello.txt")).await, b"hello zip\n");
        assert_eq!(read(&*w.vfs, &at(&root, "dir/big.txt")).await, big_text());
        assert_eq!(
            read(&*w.vfs, &at(&root, "café-日本.txt")).await,
            "é".as_bytes()
        );
        // Links: relative targets, resolved inside the archive.
        let link = w.vfs.stat(&at(&root, "link"), false).await.unwrap();
        assert_eq!(link.kind, EntryKind::Symlink);
        assert_eq!(link.symlink_target.as_deref(), Some("dir/big.txt"));
        assert_eq!(read(&*w.vfs, &at(&root, "link")).await, big_text());
        assert_eq!(read(&*w.vfs, &at(&root, "dir/up")).await, b"hello zip\n");
        let empty = w.vfs.stat(&at(&root, "empty"), false).await.unwrap();
        assert_eq!(empty.kind, EntryKind::Directory);
        assert_eq!(empty.mode, Some(0o755));
        let hello = w.vfs.stat(&at(&root, "hello.txt"), false).await.unwrap();
        assert_eq!(hello.mode, Some(0o644));
        if f == "infozip_x.zip" {
            // The extended timestamp (UTC) and Info-ZIP's UID/GID.
            assert_eq!(hello.modified.unwrap().secs, 1_623_760_496);
            assert_eq!(hello.uid, Some(1000));
            assert_eq!(hello.gid, Some(1000));
        }
    }
}

#[tokio::test]
async fn seven_zip_deflate64_reads() {
    let w = World::plain();
    let root = put(&w, "d64.zip", &fixture("deflate64.zip"));
    assert_eq!(read(&*w.vfs, &at(&root, "dir/big.txt")).await, big_text());
    assert_eq!(read(&*w.vfs, &at(&root, "hello.txt")).await, b"hello zip\n");
    // NTFS times (7-Zip writes 0x000A).
    let m = w.vfs.stat(&at(&root, "hello.txt"), false).await.unwrap();
    assert!(m.modified.is_some());
}

#[tokio::test]
async fn forced_zip64_and_self_extracting_archives_read() {
    for f in ["zip64.zip", "sfx.zip", "sfx_adjusted.zip"] {
        let w = World::plain();
        let root = put(&w, f, &fixture(f));
        assert_eq!(
            read(&*w.vfs, &at(&root, "hello.txt")).await,
            b"hello zip\n",
            "{f}"
        );
        assert_eq!(
            read(&*w.vfs, &at(&root, "dir/big.txt")).await,
            big_text(),
            "{f}"
        );
    }
}

#[tokio::test]
async fn encrypted_members_are_listed_and_need_a_password() {
    for (f, enc) in [
        ("aes.zip", Encryption::Aes { strength: Some(3) }),
        ("zipcrypto.zip", Encryption::Traditional),
    ] {
        let idx = parse(&fixture(f)).await.unwrap();
        let id = idx
            .lookup(&UnixPathBuf::new("/hello.txt").unwrap(), true)
            .unwrap();
        let loc = idx.file(id).unwrap().data;
        assert_eq!(loc.encryption, Some(enc), "{f}");
        assert!(loc.is_encrypted());
        assert_eq!(idx.file(id).unwrap().size, 10, "listed with its real size");

        let w = World::plain();
        let root = put(&w, f, &fixture(f));
        let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
        assert_eq!(list(&*w.vfs, &root).await, vec!["dir", "hello.txt"]);
        let p = at(&root, "dir/big.txt");
        assert_eq!(
            w.vfs.caps_for(&p),
            Caps::CHEAP_STAT | Caps::RANDOM_READ,
            "what its stream can do once opened"
        );
        let err = w.vfs.open_read(&p).await.err().expect("needs a password");
        assert_eq!(err.kind(), ErrorKind::NeedsPassword, "{err}");
        assert_eq!(err.path(), Some(&p), "the error names the member");
        assert!(err.to_string().contains("encryption"), "{err}");
    }
}

#[tokio::test]
async fn deflate64_reads_through_small_buffers_and_seeks() {
    let w = World::plain();
    let root = put(&w, "d64.zip", &fixture("deflate64.zip"));
    let p = at(&root, "dir/big.txt");
    let want = big_text();
    // 7-byte reads: the decoder's internal window drains across calls.
    let mut r = w.vfs.open_read(&p).await.unwrap();
    let mut got = Vec::new();
    let mut b = [0u8; 7];
    loop {
        let n = r.read(&mut b).await.unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&b[..n]);
    }
    assert_eq!(got, want);
    // Seeks forward, backward, to the end.
    let mut r = w.vfs.open_read(&p).await.unwrap();
    r.seek(std::io::SeekFrom::Start(30_000)).await.unwrap();
    let mut b = [0u8; 9];
    r.read_exact(&mut b).await.unwrap();
    assert_eq!(b, want[30_000..30_009]);
    r.seek(std::io::SeekFrom::Start(5)).await.unwrap();
    r.read_exact(&mut b).await.unwrap();
    assert_eq!(b, want[5..14]);
    r.seek(std::io::SeekFrom::End(-4)).await.unwrap();
    let mut rest = Vec::new();
    r.read_to_end(&mut rest).await.unwrap();
    assert_eq!(rest, want[want.len() - 4..]);
}

#[tokio::test]
async fn unsupported_methods_are_listed_and_refused_clearly() {
    let w = World::plain();
    let root = put(&w, "b.zip", &fixture("bzip2.zip"));
    let p = at(&root, "dir/big.txt");
    assert_eq!(w.vfs.stat(&p, false).await.unwrap().size, 36_000);
    let err = w.vfs.open_read(&p).await.err().unwrap();
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert!(err.to_string().contains("bzip2 is not supported"), "{err}");
}

// ------------------------------------------------------------ names

#[tokio::test]
async fn names_decode_in_the_plans_order() {
    let idx = parse(&zip(&[
        // CP437 without the flag.
        M::file(b"caf\x82.txt", b"1"),
        // UTF-8 with the flag.
        M::file("flag-ü.txt", b"2").utf8(),
        // UTF-8 without the flag (the heuristic).
        M::file("noflag-日本.txt", b"3"),
        // A Unicode Path field beats the CP437 header name.
        M::file(b"\x8e.txt", b"4").with(|m| m.cd_extra = unicode_path(b"\x8e.txt", "Ä-up.txt")),
        // A stale Unicode Path field (CRC of another name) is ignored.
        M::file(b"\x99.txt", b"5").with(|m| m.cd_extra = unicode_path(b"other", "stale.txt")),
        // The flag with bytes that are not UTF-8 falls back to CP437.
        M::file(b"bad\x81.txt", b"6").utf8(),
    ]))
    .await
    .unwrap();
    assert_eq!(
        root_names(&idx),
        vec![
            "badü.txt",
            "café.txt",
            "flag-ü.txt",
            "noflag-日本.txt",
            "Ä-up.txt",
            "Ö.txt"
        ]
    );
    assert_eq!(idx.rejected_total(), 0);
}

#[tokio::test]
async fn backslashes_separate_and_dos_attributes_make_directories() {
    let idx = parse(&zip(&[
        M::file(b"win\\dir\\f.txt", b"x").dos(),
        M::file(b"dosdir", b"")
            .dos()
            .with(|m| m.external_attr = 0x10),
    ]))
    .await
    .unwrap();
    assert_eq!(root_names(&idx), vec!["dosdir", "win"]);
    let id = idx
        .lookup(&UnixPathBuf::new("/win/dir/f.txt").unwrap(), true)
        .unwrap();
    assert_eq!(idx.kind(id), EntryKind::File);
    let d = idx
        .lookup(&UnixPathBuf::new("/dosdir").unwrap(), true)
        .unwrap();
    assert_eq!(idx.kind(d), EntryKind::Directory);
    assert_eq!(idx.metadata(id).mode, None, "MS-DOS has no Unix mode");
}

#[tokio::test]
async fn zip_slip_names_are_rejected() {
    let bad: &[&[u8]] = &[
        b"../evil.txt",
        b"a/../../evil.txt",
        b"/etc/passwd",
        b"C:\\Windows\\evil.txt",
        b"C:/evil.txt",
        b"c:evil.txt",
        b"a\\..\\..\\evil.txt",
        b"..\\evil.txt",
        b"\\\\server\\share\\evil.txt",
        b"\\evil.txt",
        b".. \\evil.txt",
        b"...\\evil.txt",
        b"ok\0/../../evil.txt",
    ];
    let mut members: Vec<M> = bad.iter().map(|n| M::file(*n, b"evil")).collect();
    members.push(M::file("good.txt", b"fine"));
    let idx = parse(&zip(&members)).await.unwrap();
    assert_eq!(root_names(&idx), vec!["good.txt"]);
    assert_eq!(idx.rejected_total(), bad.len() as u64);
    for r in rejected(&idx) {
        assert!(
            matches!(
                r,
                RejectReason::Traversal
                    | RejectReason::Absolute
                    | RejectReason::DrivePrefix
                    | RejectReason::Nul
            ),
            "{r:?}"
        );
    }
}

#[tokio::test]
async fn a_member_for_the_root_folder_is_not_left_out() {
    let idx = parse(&zip(&[
        M::file(b"./", b""),
        M::file(b".\\", b"").dos(),
        M::file(b"./a", b"a"),
    ]))
    .await
    .unwrap();
    assert_eq!(root_names(&idx), vec!["a"]);
    assert_eq!(idx.rejected_total(), 0);
    let bad = [
        M::file(b".", b"x"),
        M::file(b"../", b""),
        M::file(b"/", b""),
    ];
    let idx = parse(&zip(&bad)).await.unwrap();
    assert_eq!(idx.rejected_total(), 3);
}

#[tokio::test]
async fn duplicates_keep_the_last_and_case_collisions_are_reported() {
    let w = World::plain();
    let bytes = zip(&[
        M::file("dup", b"first"),
        M::file("dup", b"second").deflated(),
        M::file("README", b"a"),
        M::file("readme", b"b"),
    ]);
    let idx = parse(&bytes).await.unwrap();
    assert_eq!(rejected(&idx), vec![RejectReason::Shadowed]);
    assert_eq!(idx.case_collisions(10).len(), 1);
    let root = put(&w, "d.zip", &bytes);
    assert_eq!(read(&*w.vfs, &at(&root, "dup")).await, b"second");
}

#[tokio::test]
async fn symlinks_stay_inside_and_bad_targets_are_refused() {
    let w = World::plain();
    let long = "x/".repeat(3000);
    let bytes = zip(&[
        M::file("t.txt", b"T"),
        M::symlink("abs", "/t.txt"),
        M::symlink("out", "../../../../etc/passwd"),
        M::symlink("rooted-out", "/etc/passwd"),
        M::symlink("deflated", "t.txt").deflated(),
        M::symlink("long", &long),
        M::symlink("empty", ""),
        M::symlink("badcrc", "t.txt").with(|m| m.crc = Some(1)),
        // A link then a member below it: the directory wins.
        M::symlink("etc", "/etc"),
        M::file("etc/passwd", b"inside"),
    ]);
    let idx = parse(&bytes).await.unwrap();
    let reasons = rejected(&idx);
    assert_eq!(
        reasons
            .iter()
            .filter(|r| **r == RejectReason::BadLinkTarget)
            .count(),
        3,
        "{reasons:?}"
    );
    let root = put(&w, "l.zip", &bytes);
    assert_eq!(read(&*w.vfs, &at(&root, "abs")).await, b"T");
    assert_eq!(read(&*w.vfs, &at(&root, "deflated")).await, b"T");
    let err = w.vfs.open_read(&at(&root, "out")).await.err().unwrap();
    assert_eq!(err.kind(), ErrorKind::NotFound, "{err}");
    // An absolute target names the archive's root, never the host's.
    assert_eq!(read(&*w.vfs, &at(&root, "rooted-out")).await, b"inside");
    assert_eq!(read(&*w.vfs, &at(&root, "etc/passwd")).await, b"inside");
    let etc = w.vfs.stat(&at(&root, "etc"), false).await.unwrap();
    assert_eq!(etc.kind, EntryKind::Directory);
}

#[tokio::test]
async fn special_files_are_listed_never_read() {
    let w = World::plain();
    let bytes = zip(&[M::file("fifo", b"").with(|m| m.external_attr = 0o010_644 << 16)]);
    let root = put(&w, "s.zip", &bytes);
    let m = w.vfs.stat(&at(&root, "fifo"), false).await.unwrap();
    assert_eq!(m.kind, EntryKind::Fifo);
    assert!(w.vfs.open_read(&at(&root, "fifo")).await.is_err());
}

#[tokio::test]
async fn setuid_bits_are_dropped() {
    let idx = parse(&zip(&[
        M::file("su", b"x").with(|m| m.external_attr = 0o104_755 << 16)
    ]))
    .await
    .unwrap();
    let id = idx.lookup(&UnixPathBuf::new("/su").unwrap(), true).unwrap();
    assert_eq!(idx.metadata(id).mode, Some(0o755));
}

// ------------------------------------------------------------ structure

#[tokio::test]
async fn an_empty_archive_is_an_empty_directory() {
    let w = World::plain();
    let root = put(&w, "e.zip", &zip(&[]));
    assert!(list(&*w.vfs, &root).await.is_empty());
}

#[tokio::test]
async fn comments_trailing_data_and_prefixes_are_tolerated() {
    let members = [M::file("a", b"A"), M::file("b", b"BB").deflated()];
    for o in [
        Opts {
            comment: b"a comment with PK\x05\x06 inside".to_vec(),
            ..Opts::default()
        },
        Opts {
            prefix: vec![0x4d; 1000],
            ..Opts::default()
        },
        Opts {
            prefix: vec![0x4d; 1000],
            adjust: true,
            ..Opts::default()
        },
        Opts {
            prefix: vec![7; 33],
            zip64: true,
            ..Opts::default()
        },
        Opts {
            trailing: b"junk".to_vec(),
            ..Opts::default()
        },
    ] {
        let w = World::plain();
        let root = put(&w, "p.zip", &zip_with(&members, &o));
        assert_eq!(read(&*w.vfs, &at(&root, "a")).await, b"A", "{o:?}");
        assert_eq!(read(&*w.vfs, &at(&root, "b")).await, b"BB", "{o:?}");
    }
}

#[tokio::test]
async fn data_descriptors_read() {
    let w = World::plain();
    let root = put(
        &w,
        "dd.zip",
        &zip(&[
            M::file("a", big_text())
                .deflated()
                .with(|m| m.descriptor = true),
            M::file("b", b"bee").with(|m| m.descriptor = true),
        ]),
    );
    assert_eq!(read(&*w.vfs, &at(&root, "a")).await, big_text());
    assert_eq!(read(&*w.vfs, &at(&root, "b")).await, b"bee");
}

#[tokio::test]
async fn a_16_bit_member_count_that_wrapped_is_accepted() {
    // 65 537 members with the classic count written mod 65 536 (old
    // writers without zip64).
    let members: Vec<M> = (0..65_537).map(|i| M::file(format!("f{i}"), b"")).collect();
    let bytes = zip_with(
        &members,
        &Opts {
            entries: Some(1),
            ..Opts::default()
        },
    );
    let idx = parse(&bytes).await.unwrap();
    assert_eq!(idx.member_count(), 65_537);
}

#[tokio::test]
async fn a_16_bit_member_count_capped_at_its_maximum_is_accepted() {
    let members: Vec<M> = (0..65_536).map(|i| M::file(format!("f{i}"), b"")).collect();
    let bytes = zip_with(
        &members,
        &Opts {
            entries: Some(0xFFFF),
            ..Opts::default()
        },
    );
    let idx = parse(&bytes).await.unwrap();
    assert_eq!(idx.member_count(), 65_536);
}

#[tokio::test]
async fn a_mode_without_type_bits_leaves_the_dos_attribute_in_charge() {
    let idx = parse(&zip(&[
        M::file("pdir", b"").with(|m| m.external_attr = (0o755 << 16) | 0x10),
        M::file("pdir2/x", b""),
    ]))
    .await
    .unwrap();
    let d = idx
        .lookup(&UnixPathBuf::new("/pdir").unwrap(), true)
        .unwrap();
    assert_eq!(idx.kind(d), EntryKind::Directory);
}

#[tokio::test]
async fn member_caps_follow_the_method() {
    let w = World::plain();
    let root = put(
        &w,
        "c.zip",
        &zip(&[
            M::file("s", b"stored"),
            M::file("d", b"deflated").deflated(),
        ]),
    );
    let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
    assert_eq!(w.vfs.caps_for(&root), Caps::RANDOM_READ | Caps::CHEAP_STAT);
    assert_eq!(
        w.vfs.caps_for(&at(&root, "s")),
        Caps::RANDOM_READ | Caps::CHEAP_SEEK | Caps::CHEAP_STAT
    );
    assert_eq!(
        w.vfs.caps_for(&at(&root, "d")),
        Caps::RANDOM_READ | Caps::CHEAP_STAT
    );
    let a = w.vfs.read_locality(&at(&root, "s")).unwrap();
    let b = w.vfs.read_locality(&at(&root, "d")).unwrap();
    assert!(a < b);
}

#[tokio::test]
async fn deflated_members_seek_by_re_decompressing() {
    let w = World::plain();
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
    let root = put(&w, "s.zip", &zip(&[M::file("d", &data).deflated()]));
    let mut r = w.vfs.open_read(&at(&root, "d")).await.unwrap();
    r.seek(std::io::SeekFrom::Start(250_000)).await.unwrap();
    let mut b = [0u8; 8];
    r.read_exact(&mut b).await.unwrap();
    assert_eq!(b, data[250_000..250_008]);
    r.seek(std::io::SeekFrom::Start(10)).await.unwrap();
    r.read_exact(&mut b).await.unwrap();
    assert_eq!(b, data[10..18]);
}

#[tokio::test]
async fn probing_finds_zip_by_magic_and_extension() {
    let f = Formats::builtin();
    assert_eq!(f.detect(b"PK\x03\x04rest", None), Some("zip"));
    assert_eq!(f.detect(&zip(&[]), None), Some("zip"));
    assert_eq!(f.detect(b"MZ\x90\x00", Some("setup.zip")), Some("zip"));
    assert_eq!(
        f.detect(b"!<arch>\n", Some("x.zip")),
        Some("ar"),
        "magic wins"
    );
    let w = World::plain();
    w.remote.put("/x.bin", &zip(&[M::file("a", b"")]));
    assert_eq!(
        f.detect_at(&*w.vfs, &vp("sftp://host/x.bin"))
            .await
            .unwrap(),
        Some("zip")
    );
}

#[tokio::test]
async fn a_cancelled_open_is_retryable() {
    let mem = MemFs::new();
    mem.put("/t.zip", &zip(&[M::file("a", b"")]));
    let src = source(mem, "/t.zip", "zip");
    src.options.cancel.cancel();
    let err = TypedProvider::open_index(
        &ArchiveProvider::new(ZipFormat, ArchiveLimits::DEFAULT),
        &src,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(err.kind(), ErrorKind::Retryable, "{err}");
}

#[tokio::test]
async fn a_hundred_thousand_members_list() {
    // Correctness at the AC's scale; the time is measured by
    // `benches/zip_list.rs` (release).
    let members: Vec<M> = (0..100_000)
        .map(|i| M::file(format!("d{}/file-{i:06}.txt", i % 100), b""))
        .collect();
    let w = World::plain();
    let root = put(&w, "big.zip", &zip(&members));
    assert_eq!(list(&*w.vfs, &root).await.len(), 100);
    assert_eq!(list(&*w.vfs, &at(&root, "d7")).await.len(), 1000);
}

// ------------------------------------------------------------ hostile

#[tokio::test]
async fn not_a_zip_and_truncated_end_records_are_refused() {
    fatal(b"", "too short").await;
    fatal(&[0u8; 100], "no end-of-central-directory").await;
    let good = zip(&[M::file("a", b"hello")]);
    fatal(&good[..good.len() - 1], "no end-of-central-directory").await;
}

#[tokio::test]
async fn a_central_directory_outside_the_archive_is_refused() {
    let m = [M::file("a", b"x")];
    for o in [
        Opts {
            cd_offset: Some(1 << 30),
            ..Opts::default()
        },
        Opts {
            cd_size: Some(1 << 30),
            ..Opts::default()
        },
    ] {
        fatal(&zip_with(&m, &o), "outside the archive").await;
    }
    // Neither where the end record says nor right before it.
    let mut bad = zip(&m);
    let cd = bad.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    bad[cd] = b'X';
    fatal(&bad, "no central directory where").await;
}

#[tokio::test]
async fn huge_member_counts_are_refused_before_parsing() {
    let m = [M::file("a", b"x")];
    fatal(
        &zip_with(
            &m,
            &Opts {
                entries: Some(60_000),
                ..Opts::default()
            },
        ),
        "room for at most 1",
    )
    .await;
    fatal(
        &zip_with(
            &m,
            &Opts {
                entries: Some(1 << 40),
                zip64: true,
                ..Opts::default()
            },
        ),
        "max_members",
    )
    .await;
}

#[tokio::test]
async fn member_count_disagreements_are_refused() {
    let m = [M::file("a", b"x"), M::file("b", b"y")];
    let mut bytes = zip_with(
        &m,
        &Opts {
            entries: Some(1),
            zip64: true,
            ..Opts::default()
        },
    );
    fatal(&bytes, "more than the 1 members").await;
    // The classic count saying fewer, not by a 65 536 wrap.
    bytes = zip_with(
        &m,
        &Opts {
            entries: Some(1),
            ..Opts::default()
        },
    );
    fatal(&bytes, "holds 2 members, the end record says 1").await;
}

#[tokio::test]
async fn split_archives_are_refused() {
    fatal(
        &zip_with(
            &[M::file("a", b"x")],
            &Opts {
                disk: Some(1),
                ..Opts::default()
            },
        ),
        "split or spanned",
    )
    .await;
}

#[tokio::test]
async fn overlapping_members_are_refused() {
    // Fifield's overlapping-file bomb: many entries, one stream.
    let payload = deflate(&vec![0u8; 1 << 20]);
    let mut members = vec![M::file("k0", vec![0u8; 1 << 20]).deflated()];
    for i in 1..10 {
        members.push(
            M::file(format!("k{i}"), vec![0u8; 1 << 20])
                .deflated()
                .with(|m| {
                    m.offset = Some(0);
                    m.payload = Some(payload.clone());
                }),
        );
    }
    fatal(&zip(&members), "overlap").await;
}

#[tokio::test]
async fn declared_ratio_bombs_are_refused() {
    fatal(
        &zip(&[M::file("bomb", b"x")
            .deflated()
            .with(|m| m.usize = Some(u64::from(u32::MAX) - 1))]),
        "max_ratio",
    )
    .await;
}

#[tokio::test]
async fn streams_that_lie_about_their_size_or_crc_fail() {
    let w = World::plain();
    let data = big_text();
    let root = put(
        &w,
        "lie.zip",
        &zip(&[
            // Inflates past what it declares.
            M::file("long", &data)
                .deflated()
                .with(|m| m.usize = Some(1000)),
            // Declares more than it inflates to.
            M::file("short", &data)
                .deflated()
                .with(|m| m.usize = Some(data.len() as u64 + 10)),
            M::file("crc", &data).deflated().with(|m| {
                m.crc = Some(7);
                m.local_crc = Some(7);
            }),
            M::file("storedcrc", b"abc").with(|m| {
                m.crc = Some(7);
                m.local_crc = Some(7);
            }),
            M::file("storedsize", b"abc").with(|m| m.usize = Some(2)),
        ]),
    );
    let msg = |e: duet_types::Result<Vec<u8>>| e.expect_err("must fail").to_string();
    assert!(msg(try_read(&*w.vfs, &at(&root, "long")).await).contains("expands past"));
    assert!(msg(try_read(&*w.vfs, &at(&root, "short")).await).contains("ends before"));
    assert!(msg(try_read(&*w.vfs, &at(&root, "crc")).await).contains("CRC-32"));
    assert!(msg(try_read(&*w.vfs, &at(&root, "storedcrc")).await).contains("CRC-32"));
    assert!(msg(try_read(&*w.vfs, &at(&root, "storedsize")).await).contains("sizes disagree"));
}

#[tokio::test]
async fn local_headers_must_agree_with_the_directory() {
    let w = World::plain();
    let root = put(
        &w,
        "lh.zip",
        &zip(&[
            M::file("name", b"x").with(|m| m.local_name = Some(b"nAme".to_vec())),
            M::file("method", b"x").with(|m| m.local_method = Some(8)),
            M::file("crc", b"x").with(|m| m.local_crc = Some(1)),
            M::file("ok", b"fine"),
        ]),
    );
    for (p, what) in [
        ("name", "name"),
        ("method", "compression method"),
        ("crc", "CRC-32"),
    ] {
        let err = w.vfs.open_read(&at(&root, p)).await.err().unwrap();
        assert_eq!(err.kind(), ErrorKind::Fatal, "{err}");
        assert!(
            err.to_string()
                .contains(&format!("local header's {what} disagrees")),
            "{err}"
        );
    }
    assert_eq!(read(&*w.vfs, &at(&root, "ok")).await, b"fine");
}

/// Sets the local header at `at`'s extra-field length to `len` (no bytes
/// added: the data start moves forward).
fn patch_local_extra_len(bytes: &mut [u8], at: usize, len: u16) {
    assert_eq!(&bytes[at..at + 4], b"PK\x03\x04");
    bytes[at + 28..at + 30].copy_from_slice(&len.to_le_bytes());
}

#[tokio::test]
async fn a_local_extra_field_cannot_move_data_into_the_next_member() {
    // `a`'s local header claims a 35-byte extra field: its data would be
    // `b`'s (and the CRC is `b`'s, so a CRC check alone would pass).
    let w = World::plain();
    let crc_b = crc32fast::hash(b"BBBB");
    let mut bytes = zip(&[
        M::file("a", b"AAAA").with(|m| {
            m.crc = Some(crc_b);
            m.local_crc = Some(crc_b);
        }),
        M::file("b", b"BBBB"),
    ]);
    // a: header 0, data 31..35; b: header 35, data 66..70.
    patch_local_extra_len(&mut bytes, 0, 35);
    let root = put(&w, "x.zip", &bytes);
    let err = try_read(&*w.vfs, &at(&root, "a")).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Fatal, "{err}");
    assert!(err.to_string().contains("into the next member"), "{err}");
    assert_eq!(read(&*w.vfs, &at(&root, "b")).await, b"BBBB");
}

#[tokio::test]
async fn a_local_extra_field_cannot_move_data_into_the_directory() {
    let w = World::plain();
    let crc = crc32fast::hash(b"PK\x01\x02");
    let mut bytes = zip(&[M::file("a", b"XXXX").with(|m| {
        m.crc = Some(crc);
        m.local_crc = Some(crc);
    })]);
    // Data 31..35, the directory at 35.
    patch_local_extra_len(&mut bytes, 0, 4);
    let root = put(&w, "x.zip", &bytes);
    let err = try_read(&*w.vfs, &at(&root, "a")).await.unwrap_err();
    assert!(err.to_string().contains("central directory"), "{err}");
}

#[tokio::test]
async fn a_link_whose_local_header_reaches_the_next_member_refuses_the_archive() {
    let crc_b = crc32fast::hash(b"t.txt");
    let mut bytes = zip(&[
        M::symlink("l", "zzzzz").with(|m| {
            m.crc = Some(crc_b);
            m.local_crc = Some(crc_b);
        }),
        M::file("t.txt", b"t.txt"),
    ]);
    // l: header 0, data 31..36; t.txt: header 36, data 71..76. An extra
    // field of 40 makes the link's data t.txt's (CRC included).
    patch_local_extra_len(&mut bytes, 0, 40);
    fatal(&bytes, "link member's data reaches into the next member").await;
}

#[tokio::test]
async fn members_pointing_outside_their_area_are_refused() {
    fatal(
        &zip(&[M::file("a", b"x").with(|m| m.offset = Some(1 << 30))]),
        "lies outside the area",
    )
    .await;
    fatal(
        &zip(&[M::file("a", b"x").with(|m| m.csize = Some(1 << 31))]),
        "lies outside the area",
    )
    .await;
}

#[tokio::test]
async fn zip64_fields_that_overflow_or_are_missing_are_refused() {
    let mut z = Vec::new();
    z.extend(u64::MAX.to_le_bytes());
    // An offset of u64::MAX in the zip64 field, with a prefix to add.
    let m = M::file("a", b"x").with(|m| {
        m.offset = Some(u32::MAX as u64);
        m.cd_extra = extra(1, &z);
    });
    let bytes = zip_with(
        &[m],
        &Opts {
            prefix: vec![1; 10],
            ..Opts::default()
        },
    );
    fatal(&bytes, "overflows").await;
    // 0xFFFFFFFF sizes without a zip64 field.
    fatal(
        &zip(&[M::file("a", b"x").with(|m| m.usize = Some(u32::MAX as u64))]),
        "needs a zip64 extra field",
    )
    .await;
    // A zip64 field too short for what it must hold.
    fatal(
        &zip(&[M::file("a", b"x").with(|m| {
            m.offset = Some(u32::MAX as u64);
            m.cd_extra = extra(1, &[1, 2, 3]);
        })]),
        "too short",
    )
    .await;
}

#[tokio::test]
async fn extra_fields_that_overrun_are_refused() {
    let mut bad = extra(0x5455, &[1, 0, 0, 0, 0]);
    // Claim 200 bytes, have 5.
    bad[2] = 200;
    fatal(
        &zip(&[M::file("a", b"x").with(|m| m.cd_extra = bad)]),
        "runs past the end of the header",
    )
    .await;
}

#[tokio::test]
async fn bad_or_truncated_central_directories_are_refused() {
    let good = zip(&[M::file("a", b"x"), M::file("b", b"y")]);
    // Corrupt the second header's signature.
    let second = good
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"PK\x01\x02")
        .nth(1)
        .unwrap()
        .0;
    let mut bad = good.clone();
    bad[second] = b'X';
    fatal(&bad, "bad central directory header signature").await;
    // A header whose name runs past the directory.
    let mut bad = good.clone();
    bad[second + 28] = 0xff;
    fatal(&bad, "runs past the directory").await;
}

#[tokio::test]
async fn an_encrypted_central_directory_is_refused() {
    fatal(
        &zip(&[M::file("a", b"x").with(|m| m.flags |= 1 << 13)]),
        "central directory is encrypted",
    )
    .await;
}

#[tokio::test]
async fn limits_apply_to_zip_members() {
    let members: Vec<M> = (0..20).map(|i| M::file(format!("f{i}"), b"")).collect();
    let err = parse_with(
        &zip(&members),
        ArchiveLimits {
            max_members: 10,
            ..ArchiveLimits::DEFAULT
        },
    )
    .await
    .err()
    .unwrap();
    assert!(err.to_string().contains("max_members"), "{err}");
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig { cases: 256, ..Default::default() })]

    /// Truncating or flipping bytes of a valid archive never panics the
    /// parser or a member read; whatever opens reads to an end or an
    /// error.
    #[test]
    fn mangled_archives_never_panic(
        cut in 0usize..2048,
        flips in proptest::collection::vec((0usize..2048, proptest::prelude::any::<u8>()), 0..6),
        zip64 in proptest::bool::ANY,
    ) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let mut bytes = zip_with(
                &[
                    M::file("a.txt", b"alpha").deflated(),
                    M::dir("d"),
                    M::file("d/b", vec![9u8; 300]),
                    M::symlink("l", "a.txt"),
                    M::file(b"caf\x82", b"c").with(|m| m.cd_extra = unicode_path(b"caf\x82", "café")),
                ],
                &Opts { zip64, ..Opts::default() },
            );
            let len = bytes.len();
            for (i, b) in &flips {
                bytes[i % len] = *b;
            }
            bytes.truncate(len - cut.min(len));
            if let Ok(idx) = parse(&bytes).await {
                let w = World::plain();
                let root = put(&w, "m.zip", &bytes);
                let _ = idx;
                for p in ["a.txt", "d/b", "l", "café"] {
                    let _ = try_read(&*w.vfs, &at(&root, p)).await;
                }
            }
        });
    }

    /// A central directory of random headers (valid signatures, random
    /// fields and extra fields) never panics or over-allocates.
    #[test]
    fn random_central_directories_never_panic(
        headers in proptest::collection::vec(
            (proptest::collection::vec(proptest::prelude::any::<u8>(), 42),
             proptest::collection::vec(proptest::prelude::any::<u8>(), 0..64)),
            1..8),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let mut cd = Vec::new();
            for (fixed, tail) in &headers {
                cd.extend_from_slice(b"PK\x01\x02");
                cd.extend_from_slice(fixed);
                cd.extend_from_slice(tail);
            }
            let mut bytes = vec![0u8; 64];
            let off = bytes.len() as u32;
            bytes.extend_from_slice(&cd);
            bytes.extend_from_slice(b"PK\x05\x06\0\0\0\0");
            let n = headers.len() as u16;
            bytes.extend_from_slice(&n.to_le_bytes());
            bytes.extend_from_slice(&n.to_le_bytes());
            bytes.extend_from_slice(&(cd.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&off.to_le_bytes());
            bytes.extend_from_slice(&0u16.to_le_bytes());
            let _ = parse(&bytes).await;
        });
    }
}

/// T-6.1.4 review (container identity): a mounted zip rewritten in place
/// at the same size (one byte flipped at 3/4, inside the member data) must
/// not read as wrong bytes: every member read checks the container is
/// still the indexed file. The mtime is moved on by 2 s, as the kernel's
/// coarse timestamp clock could otherwise leave it unchanged within one
/// test.
#[tokio::test]
async fn a_zip_changed_after_mounting_fails_retryable_not_wrong_bytes() {
    use std::os::unix::fs::FileExt;
    let stored: Vec<u8> = (0..60_000u32).map(|i| (i % 251) as u8).collect();
    let deflated: Vec<u8> = (0..60_000u32).map(|i| (i * 7 % 253) as u8).collect();
    let w = World::plain();
    let file = w.dir.path().join("t.zip");
    std::fs::write(
        &file,
        zip(&[
            M::file("stored.bin", &stored),
            M::file("deflated.bin", &deflated).deflated(),
        ]),
    )
    .unwrap();
    let container = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
    let root = nested("zip", container);
    let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
    // A read before the change, so both member kinds were opened once.
    for (name, want) in [("stored.bin", &stored), ("deflated.bin", &deflated)] {
        let mut r = w.vfs.open_read(&root.join(name).unwrap()).await.unwrap();
        let mut v = Vec::new();
        r.read_to_end(&mut v).await.unwrap();
        assert!(&v == want, "{name}");
    }
    let f = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
    let len = f.metadata().unwrap().len();
    let at = len * 3 / 4;
    let mut b = [0u8; 1];
    std::fs::File::open(&file)
        .unwrap()
        .read_exact_at(&mut b, at)
        .unwrap();
    f.write_all_at(&[b[0] ^ 0x5a], at).unwrap();
    let m = f.metadata().unwrap().modified().unwrap();
    f.set_modified(m + std::time::Duration::from_secs(2))
        .unwrap();
    assert_eq!(std::fs::metadata(&file).unwrap().len(), len, "same size");
    for name in ["stored.bin", "deflated.bin"] {
        let err = w
            .vfs
            .open_read(&root.join(name).unwrap())
            .await
            .err()
            .unwrap_or_else(|| panic!("{name}: read the changed archive"));
        assert_eq!(err.kind(), ErrorKind::Retryable, "{name}: {err}");
        assert!(
            err.to_string()
                .contains("the archive changed since it was opened"),
            "{name}: {err}"
        );
    }
}
