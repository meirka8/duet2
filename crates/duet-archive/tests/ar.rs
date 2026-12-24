// SPDX-License-Identifier: MIT
//! T-6.1.2: the `ar` format end to end, its hostile inputs, and the
//! read-only conformance suite (`duet_vfs::conformance`) against `ar`
//! archives mounted through the router: on the local disk, in `MemFs`,
//! spilled from a `MemFs` that cannot seek, and nested inside another `ar`.

mod common;

use std::sync::Arc;

use common::*;
use duet_archive::ar::ArFormat;
use duet_archive::{ArchiveIndex, ArchiveLimits, ArchiveProvider, Formats, RejectReason};
use duet_types::{Caps, EntryKind, ErrorKind, UnixPathBuf};
use duet_vfs::memfs::MemFs;
use duet_vfs::{FileSystem, ListOpts, TypedProvider};
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

// ------------------------------------------------------------ conformance

mod ar_local {
    duet_vfs::read_only_conformance!(super::ArBackend::Local, no_symlinks);
}

mod ar_in_memfs {
    duet_vfs::read_only_conformance!(super::ArBackend::Mem, no_symlinks);
}

mod ar_spilled {
    duet_vfs::read_only_conformance!(super::ArBackend::MemSpilled, no_symlinks);
}

mod ar_in_ar {
    duet_vfs::read_only_conformance!(super::ArBackend::Nested, no_symlinks);
}

// ------------------------------------------------------------ helpers

type Index = ArchiveIndex<duet_archive::ar::ArLocator>;

async fn parse_with(bytes: &[u8], limits: ArchiveLimits) -> duet_types::Result<Arc<Index>> {
    let mem = MemFs::new();
    mem.put("/t.a", bytes);
    let src = source(mem, "/t.a", "ar");
    TypedProvider::open_index(&ArchiveProvider::new(ArFormat, limits), &src).await
}

async fn parse(bytes: &[u8]) -> duet_types::Result<Arc<Index>> {
    parse_with(bytes, ArchiveLimits::DEFAULT).await
}

async fn fatal(bytes: &[u8], needle: &str) {
    let err = parse(bytes).await.expect_err("should be refused");
    assert_eq!(err.kind(), ErrorKind::Fatal, "{err}");
    assert!(err.to_string().contains(needle), "{err}");
    assert!(err.to_string().contains("ar archive"), "{err}");
}

fn names(index: &Index) -> Vec<String> {
    let mut v: Vec<String> = index
        .children(duet_archive::index::ROOT)
        .unwrap()
        .map(|(n, _)| n.to_string())
        .collect();
    v.sort();
    v
}

async fn read(fs: &dyn FileSystem, p: &duet_types::VPath) -> Vec<u8> {
    let mut r = fs.open_read(p).await.unwrap();
    let mut v = Vec::new();
    r.read_to_end(&mut v).await.unwrap();
    v
}

fn magic_plus(rest: &[u8]) -> Vec<u8> {
    let mut v = b"!<arch>\n".to_vec();
    v.extend_from_slice(rest);
    v
}

// ------------------------------------------------------------ well-formed

#[tokio::test]
async fn gnu_and_bsd_archives_list_the_same_members() {
    let members: &[(&[u8], &[u8])] = &[
        (b"short.o", b"S"),
        (b"a-name-longer-than-sixteen.o", b"long"),
        (b"odd", b"123"),
        (b"empty", b""),
    ];
    for bytes in [ar_gnu(members), ar_bsd(members)] {
        let idx = parse(&bytes).await.unwrap();
        assert_eq!(
            names(&idx),
            vec!["a-name-longer-than-sixteen.o", "empty", "odd", "short.o"]
        );
        assert_eq!(idx.rejected_total(), 0);
        assert_eq!(idx.total_size(), 8);
    }
}

#[tokio::test]
async fn header_fields_become_metadata() {
    let w = World::plain();
    let root = w.remote_ar("t.a", &ar_gnu(&[(b"f", b"x")]));
    let meta = w.vfs.stat(&root.join("f").unwrap(), false).await.unwrap();
    assert_eq!(meta.kind, EntryKind::File);
    assert_eq!(meta.modified.unwrap().secs, 1_700_000_000);
    assert_eq!(meta.uid, Some(1000));
    assert_eq!(meta.mode, Some(0o644), "file-type bits dropped");
}

#[tokio::test]
async fn a_missing_final_pad_byte_is_tolerated() {
    let mut bytes = magic_plus(&header("odd/", "3"));
    bytes.extend_from_slice(b"abc");
    let idx = parse(&bytes).await.unwrap();
    assert_eq!(names(&idx), vec!["odd"]);
}

#[tokio::test]
async fn an_empty_archive_is_an_empty_directory() {
    let w = World::plain();
    let root = w.remote_ar("t.a", b"!<arch>\n");
    let mut s = w.vfs.read_dir(&root, ListOpts::full());
    let mut n = 0;
    while let Some(c) = s.next().await {
        n += c.unwrap().len();
    }
    assert_eq!(n, 0);
}

#[tokio::test]
async fn a_later_member_of_the_same_name_wins() {
    let w = World::plain();
    let root = w.remote_ar("t.a", &ar_gnu(&[(b"dup", b"first"), (b"dup", b"second")]));
    assert_eq!(read(&*w.vfs, &root.join("dup").unwrap()).await, b"second");
}

#[tokio::test]
async fn non_utf8_names_decode_as_cp437() {
    let idx = parse(&ar_bsd(&[(b"caf\x82.txt", b"x")])).await.unwrap();
    assert_eq!(names(&idx), vec!["café.txt"]);
}

#[tokio::test]
async fn caps_are_the_read_only_profile() {
    let w = World::plain();
    let root = w.remote_ar("t.a", &ar_gnu(&[(b"f", b"x")]));
    assert_eq!(w.vfs.caps_for(&root), Caps::empty(), "not open yet");
    let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
    assert_eq!(
        w.vfs.caps_for(&root),
        Caps::RANDOM_READ | Caps::CHEAP_SEEK | Caps::CHEAP_STAT
    );
    let err = w
        .vfs
        .open_write(&root.join("g").unwrap(), duet_vfs::WriteOpts::create_new())
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert!(err.to_string().contains("read-only"), "{err}");
}

#[tokio::test]
async fn read_locality_is_the_member_offset() {
    let w = World::plain();
    let root = w.remote_ar("t.a", &ar_bsd(&[(b"a", b"1"), (b"b", b"2")]));
    let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
    let a = w.vfs.read_locality(&root.join("a").unwrap()).unwrap();
    let b = w.vfs.read_locality(&root.join("b").unwrap()).unwrap();
    assert!(a < b);
}

#[tokio::test]
async fn reading_never_crosses_into_the_next_member() {
    let w = World::plain();
    let root = w.remote_ar("t.a", &ar_gnu(&[(b"a", b"AAA"), (b"b", b"BBBB")]));
    let mut r = w.vfs.open_read(&root.join("a").unwrap()).await.unwrap();
    let mut buf = [0u8; 64];
    let n = r.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"AAA");
    assert_eq!(r.read(&mut buf).await.unwrap(), 0);
    r.seek(std::io::SeekFrom::Start(2)).await.unwrap();
    let mut rest = Vec::new();
    r.read_to_end(&mut rest).await.unwrap();
    assert_eq!(rest, b"A");
}

#[tokio::test]
async fn probing_finds_ar_by_magic() {
    let w = World::plain();
    w.remote.put("/x.bin", &ar_gnu(&[(b"f", b"x")]));
    w.remote.put("/lib.a", b"not really");
    w.remote.put("/notes.txt", b"hello");
    let f = Formats::builtin();
    let at = |p: &str| vp(&format!("sftp://host{p}"));
    assert_eq!(
        f.detect_at(&*w.vfs, &at("/x.bin")).await.unwrap(),
        Some("ar")
    );
    assert_eq!(
        f.detect_at(&*w.vfs, &at("/lib.a")).await.unwrap(),
        Some("ar")
    );
    assert_eq!(f.detect_at(&*w.vfs, &at("/notes.txt")).await.unwrap(), None);
    // An extension-only match that is not an ar archive fails cleanly.
    let err = w
        .vfs
        .stat(&nested("ar", at("/lib.a")), false)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert!(err.to_string().contains("not an ar archive"), "{err}");
}

#[tokio::test]
async fn a_cancelled_open_is_retryable() {
    let mem = MemFs::new();
    mem.put("/t.a", &ar_gnu(&[(b"f", b"x")]));
    let src = source(mem, "/t.a", "ar");
    src.options.cancel.cancel();
    let err = TypedProvider::open_index(
        &ArchiveProvider::new(ArFormat, ArchiveLimits::DEFAULT),
        &src,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(err.kind(), ErrorKind::Retryable);
}

#[tokio::test]
async fn ar_in_ar_in_ar_reads_through_every_level() {
    let w = World::plain();
    let l3 = ar_gnu(&[(b"deep.txt", b"bottom")]);
    let l2 = ar_bsd(&[(b"pad", b"p"), (b"l3.a", &l3)]);
    let l1 = ar_gnu(&[(b"l2.a", &l2), (b"x", b"y")]);
    let root = w.remote_ar("l1.a", &l1);
    let l2_root = nested("ar", root.join("l2.a").unwrap());
    let l3_root = nested("ar", l2_root.join("l3.a").unwrap());
    let p = l3_root.join("deep.txt").unwrap();
    assert_eq!(read(&*w.vfs, &p).await, b"bottom");
    assert_eq!(p.mount().depth(), 3);
}

// ------------------------------------------------------------ hostile

#[tokio::test]
async fn not_ar_and_thin_archives_are_refused() {
    fatal(b"PK\x03\x04 not an ar file", "not an ar archive").await;
    fatal(b"!<ar", "too short").await;
    fatal(b"!<thin>\n", "thin ar archives").await;
}

#[tokio::test]
async fn truncated_headers_are_refused() {
    let full = ar_gnu(&[(b"f", b"x")]);
    // Cut inside the second header (after magic + symtab member).
    let cut = &full[..8 + 60 + 4 + 30];
    fatal(cut, "truncated member header").await;
}

#[tokio::test]
async fn huge_declared_sizes_are_refused_before_reading() {
    let bytes = magic_plus(&header("f/", "9999999999"));
    fatal(&bytes, "declares 9999999999 bytes").await;
    // One byte more than is there.
    let mut bytes = magic_plus(&header("f/", "4"));
    bytes.extend_from_slice(b"abc");
    fatal(&bytes, "declares 4 bytes but only 3 remain").await;
}

#[tokio::test]
async fn malformed_fields_are_refused() {
    fatal(&magic_plus(&header("f/", "12x")), "bad size field").await;
    fatal(&magic_plus(&header("f/", "-1")), "bad size field").await;
    fatal(&magic_plus(&header("f/", "")), "empty size field").await;
    fatal(
        &magic_plus(&header_full("f/", "0", "0", "0", "644", "0", b"XX")),
        "terminator",
    )
    .await;
    fatal(
        &magic_plus(&header_full("f/", "0", "0", "0", "9z", "0", b"`\n")),
        "bad mode field",
    )
    .await;
}

#[tokio::test]
async fn bad_long_name_references_are_refused() {
    fatal(&magic_plus(&header("/0", "0")), "without a long-name table").await;
    let mut bytes = magic_plus(&header("//", "4"));
    bytes.extend_from_slice(b"ab/\n");
    bytes.extend(header("/99", "0"));
    fatal(&bytes, "outside the table").await;
    let mut bytes = magic_plus(&header("//", "0"));
    bytes.extend(header("//", "0"));
    fatal(&bytes, "second long-name table").await;
}

#[tokio::test]
async fn an_oversized_name_table_is_refused() {
    let limits = ArchiveLimits {
        max_name_table: 16,
        ..ArchiveLimits::DEFAULT
    };
    let mut bytes = magic_plus(&header("//", "18"));
    bytes.extend_from_slice(&[b'a'; 18]);
    let err = parse_with(&bytes, limits).await.unwrap_err();
    assert!(err.to_string().contains("max_name_table"), "{err}");
}

#[tokio::test]
async fn bsd_name_lengths_are_bounded() {
    let mut bytes = magic_plus(&header("#1/10", "4"));
    bytes.extend_from_slice(b"abcd");
    fatal(&bytes, "BSD name longer than its member").await;
    let limits = ArchiveLimits {
        max_path_len: 8,
        ..ArchiveLimits::DEFAULT
    };
    let mut members = ar_bsd(&[(b"ok", b"1")]);
    members.extend(header("#1/9", "10"));
    members.extend_from_slice(b"123456789X");
    let idx = parse_with(&members, limits).await.unwrap();
    assert_eq!(names(&idx), vec!["ok"]);
    assert!(matches!(
        idx.rejected()[0].reason,
        RejectReason::PathTooLong { .. }
    ));
}

#[tokio::test]
async fn traversal_and_absolute_names_are_left_out() {
    let hostile: &[(&[u8], &[u8])] = &[
        (b"../../etc/passwd", b"evil"),
        (b"/etc/shadow", b"evil"),
        (b"a/../../b", b"evil"),
        (b"C:\\Windows\\x", b"evil"),
        (b"..\\..\\x", b"evil"),
        (b"a\0b", b"evil"),
        (b"good", b"fine"),
    ];
    for bytes in [ar_gnu(hostile), ar_bsd(hostile)] {
        let idx = parse(&bytes).await.unwrap();
        assert_eq!(names(&idx), vec!["good"]);
        assert_eq!(idx.rejected_total(), 6);
        let reasons: Vec<_> = idx.rejected().iter().map(|r| r.reason.clone()).collect();
        assert!(reasons.contains(&RejectReason::Traversal));
        assert!(reasons.contains(&RejectReason::Absolute));
        assert!(reasons.contains(&RejectReason::DrivePrefix));
        assert!(reasons.contains(&RejectReason::Nul));
    }
    // And through the router: nothing outside resolves.
    let w = World::plain();
    let root = w.remote_ar("t.a", &ar_gnu(hostile));
    for p in ["/../../etc/passwd", "/etc/shadow", "/../a.zip"] {
        let path = duet_types::VPath::new(root.mount().clone(), UnixPathBuf::new(p).unwrap());
        assert_eq!(
            w.vfs.stat(&path, false).await.unwrap_err().kind(),
            ErrorKind::NotFound,
            "{p}"
        );
    }
    assert!(w.remote.get("/etc/passwd").is_none());
}

#[tokio::test]
async fn member_count_bombs_are_refused() {
    let limits = ArchiveLimits {
        max_members: 1000,
        ..ArchiveLimits::DEFAULT
    };
    let names_owned: Vec<Vec<u8>> = (0..1001).map(|i| format!("m{i}").into_bytes()).collect();
    let members: Vec<(&[u8], &[u8])> = names_owned
        .iter()
        .map(|n| (n.as_slice(), &b""[..]))
        .collect();
    let err = parse_with(&ar_bsd(&members), limits).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert!(
        err.to_string().contains(
            "it has more than 1000 entries. To open it, raise archive_max_members \
             under [vfs] in settings.toml, then restart Duet."
        ),
        "{err}"
    );
    // A flood of skipped symbol tables counts too.
    let mut bytes = b"!<arch>\n".to_vec();
    for _ in 0..1001 {
        bytes.extend(header("/", "0"));
    }
    let err = parse_with(&bytes, limits).await.unwrap_err();
    assert!(
        err.to_string().contains(
            "it has more than 1000 entries. To open it, raise archive_max_members \
             under [vfs] in settings.toml, then restart Duet."
        ),
        "{err}"
    );
}

#[tokio::test]
async fn the_total_declared_size_is_capped() {
    let limits = ArchiveLimits {
        max_total_size: 5,
        ..ArchiveLimits::DEFAULT
    };
    let err = parse_with(&ar_gnu(&[(b"a", b"123"), (b"b", b"456")]), limits)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains(
            "it unpacks to more than 5 bytes. To open it, raise archive_max_total_size \
             under [vfs] in settings.toml, then restart Duet."
        ),
        "{err}"
    );
}

#[tokio::test]
async fn a_container_that_shrinks_after_parsing_reads_as_an_error() {
    let w = World::plain();
    let bytes = ar_gnu(&[(b"f", b"0123456789")]);
    let root = w.remote_ar("t.a", &bytes);
    w.vfs.stat(&root, false).await.unwrap();
    // Keep a tab on it so the mount (and its index) stays up.
    let _lease = w.table.mount(root.mount(), "tab").await.unwrap();
    w.remote.put("/a/t.a", &bytes[..bytes.len() - 5]);
    // The framework sees the container is no longer the indexed file
    // (T-6.1.4 review: container identity) before anything is read; a
    // container ending inside a member is still an error at read time
    // (`io::RangeReader`'s own tests).
    let err = w
        .vfs
        .open_read(&root.join("f").unwrap())
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind(), ErrorKind::Retryable, "{err}");
    assert!(err.to_string().contains("changed"), "{err}");
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig { cases: 256, ..Default::default() })]

    /// Arbitrary bytes after the magic never panic, hang or allocate what
    /// a header asks for: the open either succeeds or is a clean error.
    #[test]
    fn arbitrary_bytes_never_panic(tail in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..600)) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let bytes = magic_plus(&tail);
        let r = rt.block_on(parse(&bytes));
        if let Err(e) = r {
            proptest::prop_assert!(matches!(e.kind(), ErrorKind::Fatal | ErrorKind::NotFound), "{e}");
        }
    }

    /// A valid archive with bytes flipped: still never a panic, and every
    /// listed member reads to exactly its declared size or fails cleanly.
    #[test]
    fn mutated_archives_never_panic(flips in proptest::collection::vec((0usize..400, proptest::prelude::any::<u8>()), 1..8)) {
        let mut bytes = ar_gnu(&[
            (b"one", b"1"),
            (b"a-long-member-name.txt", b"long name"),
            (b"two", b"22"),
        ]);
        for (at, v) in flips {
            let i = at % bytes.len();
            bytes[i] = v;
        }
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            if let Ok(idx) = parse(&bytes).await {
                let total: u64 = idx.total_size();
                proptest::prop_assert!(total <= bytes.len() as u64);
            }
            Ok(())
        })?;
    }
}

#[tokio::test]
async fn a_parent_that_cannot_seek_is_spilled_and_keeps_the_profile() {
    let mem = MemFs::new().with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK);
    let w = World::new(mem, ArchiveLimits::DEFAULT);
    let root = w.remote_ar("t.a", &ar_gnu(&[(b"f", b"spilled")]));
    let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
    let live = w.table.live();
    assert!(
        live.iter().any(|m| &m.id == root.mount() && m.spilled),
        "{live:?}"
    );
    assert_eq!(
        w.vfs.caps_for(&root),
        Caps::RANDOM_READ | Caps::CHEAP_SEEK | Caps::CHEAP_STAT
    );
    assert_eq!(read(&*w.vfs, &root.join("f").unwrap()).await, b"spilled");
}

// ------------------------------------------------------------ review round

/// Members whose names are GNU long-name references into one shared
/// table: `entries` deep paths, each referenced at every component start,
/// so every member is a distinct deep path made of few table bytes.
fn shared_table_amplifier(entries: usize, depth: usize) -> Vec<u8> {
    let mut table = Vec::new();
    let mut offsets = Vec::new();
    for e in 0..entries {
        for d in 0..depth {
            offsets.push(table.len());
            table.extend_from_slice(format!("e{e:02}c{d:03}").as_bytes());
            table.push(b'/');
        }
        table.extend_from_slice(b"f/\n");
    }
    let mut bytes = magic_plus(&header("//", &table.len().to_string()));
    bytes.extend_from_slice(&table);
    if bytes.len() % 2 == 1 {
        bytes.push(b'\n');
    }
    for off in offsets {
        bytes.extend(header(&format!("/{off}"), "0"));
    }
    bytes
}

#[tokio::test]
async fn implicit_directories_from_a_shared_name_table_are_bounded() {
    // 4 entries x 200 references: ~80k nodes from an 80 KiB archive.
    let bytes = shared_table_amplifier(4, 200);
    assert!(bytes.len() < 100 * 1024);
    let idx = parse(&bytes).await.unwrap();
    assert!(idx.node_count() > 50_000, "{}", idx.node_count());
    assert!(idx.node_count() as u64 <= ArchiveLimits::DEFAULT.max_nodes);
    let limits = ArchiveLimits {
        max_nodes: 50_000,
        ..ArchiveLimits::DEFAULT
    };
    let err = parse_with(&bytes, limits).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert!(err.to_string().contains("max_nodes"), "{err}");
}

#[tokio::test]
async fn a_huge_long_name_referenced_many_times_is_refused_quickly() {
    let mut table = vec![b'a'; 16 * 1024 * 1024 - 2];
    table.extend_from_slice(b"/\n");
    let mut bytes = magic_plus(&header("//", &table.len().to_string()));
    bytes.extend_from_slice(&table);
    for _ in 0..10_000 {
        bytes.extend(header("/0", "0"));
    }
    let started = std::time::Instant::now();
    let idx = parse(&bytes).await.unwrap();
    let took = started.elapsed();
    assert_eq!(idx.rejected_total(), 10_000);
    assert!(matches!(
        idx.rejected()[0].reason,
        RejectReason::PathTooLongAtLeast { .. }
    ));
    assert!(idx.rejected()[0].name.len() <= 64);
    // Generous: the unbounded version took ~25 ms per member (250 s).
    assert!(took.as_secs() < 20, "took {took:?}");
}

#[tokio::test]
async fn only_the_exact_bsd_symbol_table_names_are_skipped() {
    let idx = parse(&ar_bsd(&[
        (b"__.SYMDEF SORTED", b"table"),
        (b"__.SYMDEF_64", b"table"),
        (b"__.SYMDEFINITELY.o", b"member"),
        (b"__.SYMDEF.txt", b"member"),
    ]))
    .await
    .unwrap();
    assert_eq!(names(&idx), vec!["__.SYMDEF.txt", "__.SYMDEFINITELY.o"]);
}

#[tokio::test]
async fn errors_name_the_container_the_user_opened_not_the_spill_copy() {
    let mem = MemFs::new().with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK);
    let w = World::new(mem, ArchiveLimits::DEFAULT);
    let root = w.remote_ar("t.a", &magic_plus(&header("f/", "999")));
    let err = w.vfs.stat(&root, false).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert_eq!(
        err.path().map(ToString::to_string),
        Some("sftp://host/a/t.a".to_string()),
        "{err}"
    );
}

/// A filesystem that cancels `token` once `after` bytes were read from it.
struct CancelAfter {
    inner: MemFs,
    token: duet_vfs::mount::CancelToken,
    after: u64,
}

struct CancellingReader {
    inner: Box<dyn duet_vfs::AsyncReadSeek>,
    token: duet_vfs::mount::CancelToken,
    left: u64,
}

impl tokio::io::AsyncRead for CancellingReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = (buf.filled().len() - before) as u64;
        self.left = self.left.saturating_sub(n);
        if self.left == 0 {
            self.token.cancel();
        }
        r
    }
}

impl tokio::io::AsyncSeek for CancellingReader {
    fn start_seek(mut self: std::pin::Pin<&mut Self>, p: std::io::SeekFrom) -> std::io::Result<()> {
        std::pin::Pin::new(&mut self.inner).start_seek(p)
    }

    fn poll_complete(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<u64>> {
        std::pin::Pin::new(&mut self.inner).poll_complete(cx)
    }
}

#[async_trait::async_trait]
impl FileSystem for CancelAfter {
    fn scheme(&self) -> &'static str {
        "sftp"
    }
    fn caps(&self) -> Caps {
        self.inner.caps()
    }
    fn read_dir(
        &self,
        p: &duet_types::VPath,
        o: ListOpts,
    ) -> futures_core::stream::BoxStream<'_, duet_types::Result<Vec<duet_vfs::DirEntry>>> {
        self.inner.read_dir(p, o)
    }
    async fn stat(
        &self,
        p: &duet_types::VPath,
        f: bool,
    ) -> duet_types::Result<duet_types::Metadata> {
        self.inner.stat(p, f).await
    }
    async fn volume_stats(
        &self,
        p: &duet_types::VPath,
    ) -> duet_types::Result<duet_vfs::VolumeStats> {
        self.inner.volume_stats(p).await
    }
    async fn open_read(
        &self,
        p: &duet_types::VPath,
    ) -> duet_types::Result<Box<dyn duet_vfs::AsyncReadSeek>> {
        Ok(Box::new(CancellingReader {
            inner: self.inner.open_read(p).await?,
            token: self.token.clone(),
            left: self.after,
        }))
    }
    async fn open_write(
        &self,
        p: &duet_types::VPath,
        o: duet_vfs::WriteOpts,
    ) -> duet_types::Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
        self.inner.open_write(p, o).await
    }
    async fn create_dir(
        &self,
        p: &duet_types::VPath,
        m: Option<duet_vfs::Mode>,
    ) -> duet_types::Result<()> {
        self.inner.create_dir(p, m).await
    }
    async fn remove(
        &self,
        p: &duet_types::VPath,
        k: duet_vfs::RemoveKind,
    ) -> duet_types::Result<()> {
        self.inner.remove(p, k).await
    }
    async fn rename(
        &self,
        a: &duet_types::VPath,
        b: &duet_types::VPath,
        f: duet_vfs::RenameFlags,
    ) -> duet_types::Result<()> {
        self.inner.rename(a, b, f).await
    }
    async fn link(&self, a: &duet_types::VPath, b: &duet_types::VPath) -> duet_types::Result<()> {
        self.inner.link(a, b).await
    }
    async fn symlink(&self, t: &str, p: &duet_types::VPath) -> duet_types::Result<()> {
        self.inner.symlink(t, p).await
    }
    async fn set_meta(
        &self,
        p: &duet_types::VPath,
        m: &duet_types::MetaPatch,
    ) -> duet_types::Result<()> {
        self.inner.set_meta(p, m).await
    }
    fn watch(
        &self,
        p: &duet_types::VPath,
    ) -> duet_types::Result<futures_core::stream::BoxStream<'_, duet_vfs::ChangeEvent>> {
        self.inner.watch(p)
    }
    async fn server_side_copy(
        &self,
        a: &duet_types::VPath,
        b: &duet_types::VPath,
        f: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> duet_types::Result<duet_vfs::CopyOutcome> {
        self.inner.server_side_copy(a, b, f).await
    }
}

#[tokio::test]
async fn cancelling_while_members_are_parsed_stops_the_parse() {
    let owned: Vec<Vec<u8>> = (0..2000).map(|i| format!("m{i}").into_bytes()).collect();
    let members: Vec<(&[u8], &[u8])> = owned.iter().map(|n| (n.as_slice(), &b"x"[..])).collect();
    let bytes = ar_gnu(&members);
    let mem = MemFs::new();
    mem.put("/t.a", &bytes);
    let mut src = source(mem.clone(), "/t.a", "ar");
    // Cancel after about a third of the headers were read.
    src.fs = Arc::new(CancelAfter {
        inner: mem,
        token: src.options.cancel.clone(),
        after: bytes.len() as u64 / 3,
    });
    let provider = ArchiveProvider::new(ArFormat, ArchiveLimits::DEFAULT);
    let err = TypedProvider::open_index(&provider, &src)
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind(), ErrorKind::Retryable, "{err}");
    assert!(src.options.cancel.is_cancelled());
}
