// SPDX-License-Identifier: MIT
//! T-6.1.4: the tar family end to end -- every codec, the seek index,
//! concurrent and in-order reads of solid streams, sparse and linked
//! members, hostile inputs -- and the read-only conformance suite against
//! each codec mounted through the router (local disk, `MemFs`, spilled,
//! tar-in-tar).

mod common;
mod tar_util;
mod zip_crypto_support;
mod zip_support;

use std::sync::{Arc, Mutex};

use common::*;
use duet_archive::tar::{Codec, SeekShared, TarData, TarFormat, seek_index_of};
use duet_archive::{ArchiveIndex, ArchiveLimits, ArchiveProvider, Formats, RejectReason};
use duet_types::{EntryKind, ErrorKind, UnixPathBuf, VPath};
use duet_vfs::memfs::MemFs;
use duet_vfs::{FileSystem, ListOpts, TypedProvider};
use futures_util::StreamExt;
use tar_util::*;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use zip_crypto_support::{Live, LiveFs};

// ------------------------------------------------------------ conformance

macro_rules! conformance {
    ($($m:ident => $b:expr;)*) => {$(
        mod $m {
            #[allow(unused_imports)]
            use super::*;
            duet_vfs::read_only_conformance!($b);
        }
    )*};
}

conformance! {
    plain_local => TarBackend(Comp::Plain, Place::Local);
    plain_mem => TarBackend(Comp::Plain, Place::Mem);
    plain_spilled => TarBackend(Comp::Plain, Place::MemSpilled);
    plain_in_tar => TarBackend(Comp::Plain, Place::Nested);
    gz_local => TarBackend(Comp::Gz, Place::Local);
    gz_mem => TarBackend(Comp::Gz, Place::Mem);
    gz_spilled => TarBackend(Comp::Gz, Place::MemSpilled);
    gz_in_tar => TarBackend(Comp::Gz, Place::Nested);
    gz_members_local => TarBackend(Comp::GzMembers(3000), Place::Local);
    bz2_local => TarBackend(Comp::Bz2, Place::Local);
    bz2_mem => TarBackend(Comp::Bz2, Place::Mem);
    bz2_spilled => TarBackend(Comp::Bz2, Place::MemSpilled);
    bz2_in_tar => TarBackend(Comp::Bz2, Place::Nested);
    bz2_streams_local => TarBackend(Comp::Bz2Streams(3000), Place::Local);
    xz_local => TarBackend(Comp::Xz, Place::Local);
    xz_mem => TarBackend(Comp::Xz, Place::Mem);
    xz_spilled => TarBackend(Comp::Xz, Place::MemSpilled);
    xz_in_tar => TarBackend(Comp::Xz, Place::Nested);
    xz_blocks_local => TarBackend(Comp::XzBlocks(256 * 1024), Place::Local);
    zst_local => TarBackend(Comp::Zst, Place::Local);
    zst_mem => TarBackend(Comp::Zst, Place::Mem);
    zst_spilled => TarBackend(Comp::Zst, Place::MemSpilled);
    zst_in_tar => TarBackend(Comp::Zst, Place::Nested);
    zst_frames_local => TarBackend(Comp::ZstFrames(3000), Place::Local);
}

// ------------------------------------------------------------ helpers

type Index = ArchiveIndex<TarData>;

fn provider(limits: ArchiveLimits) -> ArchiveProvider<TarFormat> {
    ArchiveProvider::new(TarFormat::default(), limits)
}

async fn parse_with(bytes: &[u8], limits: ArchiveLimits) -> duet_types::Result<Arc<Index>> {
    let mem = MemFs::new();
    mem.put("/t.tar", bytes);
    let src = source(mem, "/t.tar", "tar");
    TypedProvider::open_index(&provider(limits), &src).await
}

async fn parse(bytes: &[u8]) -> duet_types::Result<Arc<Index>> {
    parse_with(bytes, ArchiveLimits::DEFAULT).await
}

async fn fatal(bytes: &[u8], needle: &str) {
    let err = parse(bytes).await.expect_err("should be refused");
    assert_eq!(err.kind(), ErrorKind::Fatal, "{err}");
    assert!(err.to_string().contains(needle), "{err}");
    assert!(err.to_string().contains("tar archive"), "{err}");
}

/// A mounted archive opened straight from the provider (so tests can
/// reach the seek index), plus the root to read under.
struct Direct {
    fs: Arc<dyn FileSystem>,
    index: Arc<Index>,
    root: VPath,
}

impl Direct {
    fn seek(&self) -> Arc<SeekShared> {
        seek_index_of(&self.index).expect("a file member")
    }

    fn path(&self, rel: &str) -> VPath {
        let mut p = self.root.clone();
        for c in rel.split('/') {
            p = p.join(c).unwrap();
        }
        p
    }

    async fn read(&self, rel: &str) -> Vec<u8> {
        let mut r = self
            .fs
            .open_read(&self.path(rel))
            .await
            .unwrap_or_else(|e| panic!("{rel}: {e}"));
        let mut v = Vec::new();
        r.read_to_end(&mut v).await.unwrap();
        v
    }
}

async fn direct_with(bytes: &[u8], limits: ArchiveLimits) -> Direct {
    let mem = MemFs::new();
    mem.put("/t.tar", bytes);
    let src = source(mem, "/t.tar", "tar");
    let p = provider(limits);
    let index = TypedProvider::open_index(&p, &src).await.unwrap();
    let root = VPath::new(src.id.clone(), UnixPathBuf::root());
    let fs = TypedProvider::instantiate(&p, src, index.clone()).unwrap();
    Direct { fs, index, root }
}

async fn direct(bytes: &[u8]) -> Direct {
    direct_with(bytes, ArchiveLimits::DEFAULT).await
}

fn names(index: &Index) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(index: &Index, id: u32, prefix: &str, out: &mut Vec<String>) {
        if let Some(children) = index.children(id) {
            for (n, c) in children {
                let p = format!("{prefix}{n}");
                out.push(p.clone());
                walk(index, c, &format!("{p}/"), out);
            }
        }
    }
    walk(index, duet_archive::index::ROOT, "", &mut out);
    out
}

async fn read(fs: &dyn FileSystem, p: &VPath) -> Vec<u8> {
    let mut r = fs.open_read(p).await.unwrap();
    let mut v = Vec::new();
    r.read_to_end(&mut v).await.unwrap();
    v
}

/// A tar of `n` members of `size` bytes each (`m0000`, `m0001`, ...).
fn many(n: usize, size: usize) -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    let mut w = TarW::new();
    let mut members = Vec::new();
    for i in 0..n {
        let name = format!("m{i:04}");
        let data = pattern(size, i as u64);
        w.file(&name, &data);
        members.push((name, data));
    }
    (w.finish(), members)
}

// ------------------------------------------------------------ well-formed

/// Every member kind, through every codec.
fn kitchen_sink() -> Vec<u8> {
    let long = "d/".to_string() + &"n".repeat(150);
    let mut w = TarW::new();
    w.dir("d/")
        .file("d/a.txt", b"alpha")
        .file("empty", b"")
        .file("big.bin", &pattern(300_000, 7))
        .symlink("d/link", "a.txt")
        .symlink("abs", "/d/a.txt")
        .hardlink("hard", "d/a.txt")
        .entry(b"fifo", b'6', b"", b"")
        .entry(b"chr", b'3', b"", b"")
        .entry(b"blk", b'4', b"", b"")
        // A PAX long name (via `entry`) and a GNU one.
        .file(&long, b"pax long")
        .gnu_long(b'L', format!("g/{}", "q".repeat(200)).as_bytes())
        .file("ignored-short-name", b"gnu long")
        .file("unicode/\u{dc}ber \u{65e5}\u{672c}.txt", b"unicode");
    w.finish()
}

#[tokio::test]
async fn every_codec_lists_and_reads_every_member_kind() {
    let tar = kitchen_sink();
    for &c in ALL {
        let d = direct(&compress(c, &tar)).await;
        let n = names(&d.index);
        for want in [
            "d", "d/a.txt", "d/link", "abs", "hard", "fifo", "big.bin", "empty",
        ] {
            assert!(
                n.iter().any(|x| x == want),
                "{c:?}: {want} missing from {n:?}"
            );
        }
        assert_eq!(d.read("d/a.txt").await, b"alpha", "{c:?}");
        assert_eq!(d.read("hard").await, b"alpha", "{c:?}");
        assert_eq!(d.read("d/link").await, b"alpha", "{c:?}");
        assert_eq!(d.read("abs").await, b"alpha", "{c:?}");
        assert_eq!(d.read("empty").await, b"", "{c:?}");
        assert_eq!(d.read("big.bin").await, pattern(300_000, 7), "{c:?}");
        assert_eq!(
            d.read(&format!("d/{}", "n".repeat(150))).await,
            b"pax long",
            "{c:?}"
        );
        assert_eq!(
            d.read(&format!("g/{}", "q".repeat(200))).await,
            b"gnu long",
            "{c:?}"
        );
        assert_eq!(
            d.read("unicode/\u{dc}ber \u{65e5}\u{672c}.txt").await,
            b"unicode"
        );
        let kind = |p: &str| {
            let id = d
                .index
                .lookup(&UnixPathBuf::new(p).unwrap(), false)
                .unwrap();
            d.index.kind(id)
        };
        assert_eq!(kind("/fifo"), EntryKind::Fifo);
        assert_eq!(kind("/chr"), EntryKind::CharDevice);
        assert_eq!(kind("/blk"), EntryKind::BlockDevice);
        assert_eq!(kind("/d/link"), EntryKind::Symlink);
        assert_eq!(kind("/hard"), EntryKind::File);
        let err = d.fs.open_read(&d.path("fifo")).await.err().unwrap();
        assert_eq!(err.kind(), ErrorKind::Fatal);
        let idx = d.seek().index().unwrap().codec;
        let want = match c {
            Comp::Plain => Codec::Plain,
            Comp::Gz | Comp::GzMembers(_) => Codec::Gzip,
            Comp::Bz2 | Comp::Bz2Streams(_) => Codec::Bzip2,
            Comp::Xz | Comp::XzBlocks(_) => Codec::Xz,
            Comp::Zst | Comp::ZstFrames(_) => Codec::Zstd,
        };
        assert_eq!(idx, want);
    }
}

/// Archives from an independent writer (the `tar` crate, GNU and ustar
/// headers, long names) read back identically.
#[tokio::test]
async fn archives_from_the_tar_crate_read_back() {
    for gnu in [true, false] {
        let mut b = tar::Builder::new(Vec::new());
        let mut want = Vec::new();
        for i in 0..50 {
            let name = if i % 7 == 0 {
                format!("deep/{}/f{i}", "x".repeat(120))
            } else {
                format!("dir{}/f{i}.dat", i % 5)
            };
            let data = pattern(i * 97 + 1, i as u64);
            let mut h = if gnu {
                tar::Header::new_gnu()
            } else {
                tar::Header::new_ustar()
            };
            h.set_size(data.len() as u64);
            h.set_mode(0o640);
            h.set_mtime(1_600_000_000 + i as u64);
            h.set_entry_type(tar::EntryType::Regular);
            if !gnu && name.len() > 100 {
                // ustar cannot hold it; the crate refuses.
                continue;
            }
            b.append_data(&mut h, &name, &data[..]).unwrap();
            want.push((name, data));
        }
        let tar = b.into_inner().unwrap();
        for c in [Comp::Plain, Comp::Gz, Comp::Zst] {
            let d = direct(&compress(c, &tar)).await;
            for (name, data) in &want {
                assert_eq!(&d.read(name).await, data, "{gnu} {c:?} {name}");
            }
            let st = d.fs.stat(&d.path("dir1/f1.dat"), false).await.unwrap();
            assert_eq!(st.mode, Some(0o640));
            assert_eq!(st.modified.unwrap().secs, 1_600_000_001);
        }
    }
}

#[tokio::test]
async fn pax_records_override_header_fields() {
    let mut w = TarW::new();
    w.pax(&[
        ("path", b"real/name.txt"),
        ("mtime", b"1234567890.5"),
        ("uid", b"4242"),
    ]);
    w.file("short", b"content");
    let d = direct(&w.finish()).await;
    assert_eq!(names(&d.index), vec!["real", "real/name.txt"]);
    let st = d.fs.stat(&d.path("real/name.txt"), false).await.unwrap();
    assert_eq!(st.modified.unwrap().secs, 1_234_567_890);
    assert_eq!(st.modified.unwrap().nanos, 500_000_000);
    assert_eq!(st.uid, Some(4242));
}

#[tokio::test]
async fn a_pax_size_overrides_the_header_size() {
    // A file whose real size is in the PAX record (as for > 8 GiB files);
    // the header says 0.
    let data = pattern(5000, 1);
    let mut w = TarW::new();
    w.pax(&[("size", b"5000")]);
    w.raw(&block(b"f", 0, b'0', b""));
    w.data(&data);
    w.file("next", b"n");
    let d = direct(&w.finish()).await;
    assert_eq!(d.read("f").await, data);
    assert_eq!(d.read("next").await, b"n");
}

#[tokio::test]
async fn global_pax_headers_apply_times_but_never_names() {
    let mut w = TarW::new();
    let g = pax_record("mtime", b"99")
        .into_iter()
        .chain(pax_record("path", b"evil"))
        .collect::<Vec<u8>>();
    w.raw(&block(b"pax_global_header", g.len() as u64, b'g', b""));
    w.data(&g);
    w.file("a", b"1");
    w.file("b", b"2");
    let d = direct(&w.finish()).await;
    assert_eq!(names(&d.index), vec!["a", "b"]);
    let st = d.fs.stat(&d.path("b"), false).await.unwrap();
    assert_eq!(st.modified.unwrap().secs, 99);
}

#[tokio::test]
async fn a_later_member_of_the_same_path_wins() {
    let mut w = TarW::new();
    w.file("a", b"first").file("./a", b"second");
    let d = direct(&w.finish()).await;
    assert_eq!(d.read("a").await, b"second");
    assert_eq!(d.index.rejected()[0].reason, RejectReason::Shadowed);
}

#[tokio::test]
async fn hard_links_need_an_earlier_file() {
    let mut w = TarW::new();
    w.hardlink("early", "f")
        .file("f", b"data")
        .dir("d/")
        .hardlink("to-dir", "d")
        .hardlink("to-missing", "nope")
        .hardlink("ok", "./f")
        .hardlink("chain", "ok");
    let d = direct(&w.finish()).await;
    assert_eq!(d.read("ok").await, b"data");
    assert_eq!(d.read("chain").await, b"data");
    let rejected: Vec<&str> = d.index.rejected().iter().map(|r| r.name.as_str()).collect();
    assert_eq!(rejected, vec!["early", "to-dir", "to-missing"]);
    assert!(
        d.index
            .rejected()
            .iter()
            .all(|r| r.reason == RejectReason::BadLinkTarget)
    );
}

#[tokio::test]
async fn an_archive_without_an_end_marker_is_tolerated() {
    let mut w = TarW::new();
    w.file("a", b"1");
    let mut bytes = w.out.clone();
    let d = direct(&bytes).await;
    assert_eq!(d.read("a").await, b"1");
    // An empty archive: one zero block, or nothing at all.
    bytes.clear();
    assert!(parse(&bytes).await.unwrap().node_count() == 1);
    assert!(parse(&[0u8; 512]).await.unwrap().node_count() == 1);
}

#[tokio::test]
async fn trailing_data_after_the_compressed_stream_is_ignored_for_gzip() {
    let mut w = TarW::new();
    w.file("a", b"1");
    let mut bytes = gz(&w.finish());
    bytes.extend_from_slice(&[0u8; 1000]);
    let d = direct(&bytes).await;
    assert_eq!(d.read("a").await, b"1");
}

#[tokio::test]
async fn xz_checks_and_filters() {
    let (tar, members) = many(20, 20_000);
    use lzma_rust2::{CheckType, FilterType, XzOptions};
    let mut variants = Vec::new();
    for check in [
        CheckType::None,
        CheckType::Crc32,
        CheckType::Crc64,
        CheckType::Sha256,
    ] {
        let mut o = XzOptions::with_preset(0);
        o.set_check_sum_type(check);
        variants.push(o);
    }
    let mut o = XzOptions::with_preset(0);
    o.prepend_pre_filter(FilterType::BcjX86, 0);
    variants.push(o);
    let mut o = XzOptions::with_preset(0);
    o.prepend_pre_filter(FilterType::Delta, 4);
    variants.push(o);
    for o in variants {
        let d = direct(&xz_with(&tar, o)).await;
        for (n, data) in &members {
            assert_eq!(&d.read(n).await, data);
        }
    }
}

#[tokio::test]
async fn caps_are_honest_per_codec() {
    let (tar, _) = many(2, 10);
    for &c in ALL {
        let d = direct(&compress(c, &tar)).await;
        let caps = d.fs.caps_for(&d.path("m0000"));
        assert!(caps.contains(duet_types::Caps::RANDOM_READ), "{c:?}");
        assert_eq!(
            caps.contains(duet_types::Caps::CHEAP_SEEK),
            c == Comp::Plain,
            "{c:?}: {caps:?}"
        );
        // Never a write capability.
        assert!(!caps.intersects(
            duet_types::Caps::RANDOM_WRITE | duet_types::Caps::RENAME | duet_types::Caps::SYMLINK
        ));
    }
}

#[tokio::test]
async fn probing_finds_each_codec() {
    let mut w = TarW::new();
    w.file("a", &pattern(1000, 3));
    let tar = w.finish();
    let f = Formats::builtin();
    let head = |b: &[u8]| b[..b.len().min(f.probe_len())].to_vec();
    for c in [Comp::Plain, Comp::Gz, Comp::Xz, Comp::Zst] {
        let bytes = compress(c, &tar);
        assert_eq!(f.detect(&head(&bytes), None), Some("tar"), "{c:?} by magic");
    }
    // bzip2 needs a whole block before any output: by extension only.
    let b = bz2(&tar);
    assert_eq!(f.detect(&head(&b), None), None);
    assert_eq!(f.detect(&head(&b), Some("x.tar.bz2")), Some("tar"));
    assert_eq!(f.detect(&head(&b), Some("x.tbz2")), Some("tar"));
    // A gzip that is not a tar is not claimed without the extension.
    let not_tar = gz(b"just some text, not a tar archive at all");
    assert_eq!(f.detect(&head(&not_tar), Some("notes.txt.gz")), None);
    assert_eq!(f.detect(&head(&not_tar), Some("x.tgz")), Some("tar"));
    assert_eq!(f.detect(b"hello", Some("x.txt")), None);
    // An ar archive stays ar.
    assert_eq!(f.detect(b"!<arch>\n", None), Some("ar"));
}

#[tokio::test]
async fn read_locality_is_the_data_offset() {
    let (tar, _) = many(3, 1000);
    let w = World::plain();
    w.remote.put("/a/t.tar.zst", &zst(&tar));
    let root = nested("tar", vp("sftp://host/a/t.tar.zst"));
    let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
    let l: Vec<u64> = ["m0000", "m0001", "m0002"]
        .iter()
        .map(|n| w.vfs.read_locality(&root.join(n).unwrap()).unwrap())
        .collect();
    assert!(l[0] < l[1] && l[1] < l[2], "{l:?}");
}

#[tokio::test]
async fn compressed_tar_inside_a_compressed_tar() {
    let mut inner = TarW::new();
    inner.file("deep.txt", b"bottom");
    let inner = xz(&inner.finish(), None);
    let mut outer = TarW::new();
    outer.file("pad", b"p").file("inner.tar.xz", &inner);
    let w = World::plain();
    w.remote.put("/a/outer.tar.gz", &gz(&outer.finish()));
    let outer_root = nested("tar", vp("sftp://host/a/outer.tar.gz"));
    let inner_root = nested("tar", outer_root.join("inner.tar.xz").unwrap());
    assert_eq!(
        read(&*w.vfs, &inner_root.join("deep.txt").unwrap()).await,
        b"bottom"
    );
}

#[tokio::test]
async fn a_cancelled_open_is_retryable() {
    let mem = MemFs::new();
    let (tar, _) = many(3, 10);
    mem.put("/t.tar", &zst(&tar));
    let src = source(mem, "/t.tar", "tar");
    src.options.cancel.cancel();
    let err = TypedProvider::open_index(&provider(ArchiveLimits::DEFAULT), &src)
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind(), ErrorKind::Retryable);
}

#[tokio::test]
async fn listing_through_the_router() {
    let w = World::plain();
    w.remote.put("/a/k.tar.bz2", &bz2(&kitchen_sink()));
    let root = nested("tar", vp("sftp://host/a/k.tar.bz2"));
    let mut s = w
        .vfs
        .read_dir(&root.join("d").unwrap(), ListOpts::default());
    let mut got = Vec::new();
    while let Some(chunk) = s.next().await {
        got.extend(chunk.unwrap().into_iter().map(|e| e.name.to_string()));
    }
    got.sort();
    assert!(
        got.iter().any(|n| n == "a.txt") && got.iter().any(|n| n == "link"),
        "{got:?}"
    );
}

// ------------------------------------------------------------ sparse

/// The logical contents of a sparse file: zeros with `chunks` of data.
fn sparse_contents(real: usize, chunks: &[(usize, &[u8])]) -> Vec<u8> {
    let mut v = vec![0u8; real];
    for (off, d) in chunks {
        v[*off..off + d.len()].copy_from_slice(d);
    }
    v
}

#[tokio::test]
async fn old_gnu_sparse_members_read_with_their_holes() {
    // Six chunks: four in the header, two in an extension block.
    let pieces: Vec<(usize, Vec<u8>)> = (0..6)
        .map(|i| (i * 10_000 + 100, pattern(700 + i * 3, i as u64)))
        .collect();
    let real = 70_000usize;
    let stored: Vec<u8> = pieces.iter().flat_map(|(_, d)| d.clone()).collect();
    let mut b = block(b"sparse.img", stored.len() as u64, b'S', b"");
    b[257..265].copy_from_slice(b"ustar  \0");
    let field = |v: u64| format!("{v:011o}\0").into_bytes();
    for (i, (off, d)) in pieces.iter().take(4).enumerate() {
        let at = 386 + i * 24;
        b[at..at + 12].copy_from_slice(&field(*off as u64));
        b[at + 12..at + 24].copy_from_slice(&field(d.len() as u64));
    }
    b[482] = 1;
    b[483..495].copy_from_slice(&field(real as u64));
    seal(&mut b);
    let mut ext = [0u8; 512];
    for (i, (off, d)) in pieces.iter().skip(4).enumerate() {
        let at = i * 24;
        ext[at..at + 12].copy_from_slice(&field(*off as u64));
        ext[at + 12..at + 24].copy_from_slice(&field(d.len() as u64));
    }
    let mut w = TarW::new();
    w.raw(&b).raw(&ext).data(&stored).file("after", b"tail");
    let tar = w.finish();
    let want = sparse_contents(
        real,
        &pieces
            .iter()
            .map(|(o, d)| (*o, d.as_slice()))
            .collect::<Vec<_>>(),
    );
    for c in [Comp::Plain, Comp::Zst] {
        let d = direct(&compress(c, &tar)).await;
        assert_eq!(d.read("sparse.img").await, want, "{c:?}");
        assert_eq!(d.read("after").await, b"tail");
        // Seeking into a hole and into data.
        let mut r = d.fs.open_read(&d.path("sparse.img")).await.unwrap();
        r.seek(std::io::SeekFrom::Start(20_050)).await.unwrap();
        let mut buf = [0u8; 100];
        r.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf[..], &want[20_050..20_150]);
        assert_eq!(
            d.fs.stat(&d.path("sparse.img"), false).await.unwrap().size,
            real as u64
        );
    }
}

#[tokio::test]
async fn pax_sparse_formats_read_with_their_holes() {
    let a = pattern(1000, 1);
    let bb = pattern(2000, 2);
    let real = 50_000u64;
    let want = sparse_contents(real as usize, &[(4096, &a), (30_000, &bb)]);
    let stored: Vec<u8> = a.iter().chain(bb.iter()).copied().collect();
    let variants: Vec<Vec<u8>> = vec![
        // 0.0: repeated offset/numbytes.
        {
            let mut w = TarW::new();
            w.pax(&[
                ("GNU.sparse.size", b"50000"),
                ("GNU.sparse.offset", b"4096"),
                ("GNU.sparse.numbytes", b"1000"),
                ("GNU.sparse.offset", b"30000"),
                ("GNU.sparse.numbytes", b"2000"),
                ("GNU.sparse.name", b"img"),
            ]);
            w.file("GNUSparseFile.0/img", &stored);
            w.finish()
        },
        // 0.1: one map.
        {
            let mut w = TarW::new();
            w.pax(&[
                ("GNU.sparse.size", b"50000"),
                ("GNU.sparse.map", b"4096,1000,30000,2000"),
                ("GNU.sparse.name", b"img"),
            ]);
            w.file("GNUSparseFile.0/img", &stored);
            w.finish()
        },
        // 1.0: the map at the start of the data.
        {
            let mut map = b"2\n4096\n1000\n30000\n2000\n".to_vec();
            map.resize(512, 0);
            let mut data = map;
            data.extend_from_slice(&stored);
            let mut w = TarW::new();
            w.pax(&[
                ("GNU.sparse.major", b"1"),
                ("GNU.sparse.minor", b"0"),
                ("GNU.sparse.realsize", b"50000"),
                ("GNU.sparse.name", b"img"),
            ]);
            w.file("GNUSparseFile.0/img", &data);
            w.file("after", b"tail");
            w.finish()
        },
    ];
    for (i, tar) in variants.iter().enumerate() {
        for c in [Comp::Plain, Comp::Gz] {
            let d = direct(&compress(c, tar)).await;
            assert!(names(&d.index).iter().any(|n| n == "img"), "variant {i}");
            assert_eq!(d.read("img").await, want, "variant {i} {c:?}");
        }
    }
}

#[tokio::test]
async fn malformed_sparse_maps_are_refused() {
    for map in [&b"30000,2000,4096,1000"[..], b"0,99999999", b"1,2,3"] {
        let mut w = TarW::new();
        w.pax(&[
            ("GNU.sparse.size", b"50000"),
            ("GNU.sparse.map", map),
            ("GNU.sparse.name", b"img"),
        ]);
        w.file("x", &[0u8; 3000]);
        let err = parse(&w.finish()).await.expect_err("refused");
        assert_eq!(err.kind(), ErrorKind::Fatal, "{err}");
    }
    // A 1.0 map whose count is huge, or runs past the member.
    for map in [&b"999999999\n"[..], b"3\n1\n1\n"] {
        let mut data = map.to_vec();
        data.resize(512, 0);
        let mut w = TarW::new();
        w.pax(&[
            ("GNU.sparse.major", b"1"),
            ("GNU.sparse.minor", b"0"),
            ("GNU.sparse.realsize", b"50000"),
        ]);
        w.file("x", &data);
        let err = parse(&w.finish()).await.expect_err("refused");
        assert_eq!(err.kind(), ErrorKind::Fatal, "{err}");
    }
}

#[tokio::test]
async fn a_sparse_file_of_holes_counts_as_expansion() {
    // A terabyte of holes with one byte of data: past the ratio limit.
    let mut w = TarW::new();
    w.pax(&[
        ("GNU.sparse.size", b"1099511627776"),
        ("GNU.sparse.map", b"0,1"),
        ("GNU.sparse.name", b"bomb"),
    ]);
    w.file("x", b"!");
    let err = parse(&w.finish()).await.expect_err("refused");
    assert!(
        err.to_string()
            .contains("raise archive_max_ratio under [vfs]"),
        "{err}"
    );
}

// ------------------------------------------------------------ solid streams

/// The task.md requirement for the first solid format: two members read
/// at once each return their own bytes, whatever the interleaving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_reads_of_a_solid_stream_never_mix_members() {
    let (tar, members) = many(40, 70_000);
    for c in [Comp::Gz, Comp::Bz2, Comp::Xz, Comp::Zst, Comp::Plain] {
        let d = Arc::new(direct(&compress(c, &tar)).await);
        // Two streams, interleaved read by read, in opposite orders.
        let mut ra = d.fs.open_read(&d.path("m0003")).await.unwrap();
        let mut rb = d.fs.open_read(&d.path("m0004")).await.unwrap();
        let (mut ga, mut gb) = (Vec::new(), Vec::new());
        let mut buf = [0u8; 3001];
        loop {
            let na = ra.read(&mut buf).await.unwrap();
            ga.extend_from_slice(&buf[..na]);
            let nb = rb.read(&mut buf).await.unwrap();
            gb.extend_from_slice(&buf[..nb]);
            if na == 0 && nb == 0 {
                break;
            }
        }
        assert!(
            ga == members[3].1,
            "{c:?}: m0003 got another member's bytes"
        );
        assert!(
            gb == members[4].1,
            "{c:?}: m0004 got another member's bytes"
        );
        // Many tasks at once, each reading members in a different order,
        // with backward seeks.
        let members = Arc::new(members.clone());
        let mut tasks = Vec::new();
        for t in 0..8usize {
            let d = d.clone();
            let members = members.clone();
            tasks.push(tokio::spawn(async move {
                for k in 0..members.len() {
                    let i = (k * 7 + t * 5) % members.len();
                    let (name, data) = &members[i];
                    let mut r = d.fs.open_read(&d.path(name)).await.unwrap();
                    let mut got = Vec::new();
                    r.read_to_end(&mut got).await.unwrap();
                    assert!(&got == data, "{name} mixed up");
                    r.seek(std::io::SeekFrom::Start(100)).await.unwrap();
                    let mut ten = [0u8; 10];
                    r.read_exact(&mut ten).await.unwrap();
                    assert_eq!(&ten, &data[100..110]);
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
    }
}

/// Reading every member in `read_locality` order decompresses the stream
/// about once: decoders are reused, not restarted per member.
#[tokio::test]
async fn reading_in_locality_order_is_linear() {
    let (tar, members) = many(300, 20_000);
    for c in [Comp::Gz, Comp::Bz2, Comp::Xz, Comp::Zst] {
        let d = direct(&compress(c, &tar)).await;
        let mut order: Vec<(u64, &str)> = members
            .iter()
            .map(|(n, _)| (d.fs.read_locality(&d.path(n)).unwrap(), n.as_str()))
            .collect();
        order.sort();
        for (_, n) in &order {
            let _ = d.read(n).await;
        }
        let seek = d.seek();
        let total = seek.index().unwrap().total_out;
        assert!(
            seek.decoded_bytes() <= total,
            "{c:?}: decoded {} of a {total}-byte stream",
            seek.decoded_bytes()
        );
        assert!(
            seek.decoders_opened() <= 2,
            "{c:?}: {} decoders",
            seek.decoders_opened()
        );
    }
}

/// After indexing, reading a member near the end of a multi-frame (or
/// multi-block, multi-member, zran-indexed) stream starts from a nearby
/// checkpoint, not from the start.
#[tokio::test]
async fn random_access_after_indexing_does_not_decompress_from_the_start() {
    // ~24 MiB in 12 members of 2 MiB.
    let (tar, members) = many(12, 2 << 20);
    let total = tar.len() as u64;
    for c in [
        Comp::Gz,
        Comp::GzMembers(4 << 20),
        Comp::Bz2Streams(1 << 20),
        Comp::XzBlocks(1 << 20),
        Comp::ZstFrames(1 << 20),
    ] {
        let d = direct(&compress(c, &tar)).await;
        let seek = d.seek();
        let points = seek.index().unwrap().points.len();
        assert!(points > 4, "{c:?}: only {points} checkpoints");
        let (name, data) = members.last().unwrap();
        assert_eq!(&d.read(name).await, data);
        let decoded = seek.decoded_bytes();
        // The member itself plus at most a few MiB to reach it.
        assert!(
            decoded < data.len() as u64 + (6 << 20),
            "{c:?}: decoded {decoded} bytes of {total} for a member near the end"
        );
        // A second read of an early member also starts near it.
        let before = seek.decoded_bytes();
        assert_eq!(&d.read(&members[1].0).await, &members[1].1);
        assert!(
            seek.decoded_bytes() - before < (2 << 20) + (6 << 20),
            "{c:?}"
        );
    }
}

/// A single-frame stream (the documented deviation): forward reads still
/// reuse the decoder; a backward jump starts again from the beginning.
#[tokio::test]
async fn single_frame_streams_restart_only_on_backward_jumps() {
    let (tar, members) = many(8, 1 << 20);
    let d = direct(&zst(&tar)).await;
    let seek = d.seek();
    assert_eq!(seek.index().unwrap().points.len(), 1);
    let last = members.last().unwrap();
    assert_eq!(&d.read(&last.0).await, &last.1);
    let after_last = seek.decoded_bytes();
    assert!(after_last >= (7 << 20), "had to decode up to the member");
    assert_eq!(&d.read(&members[0].0).await, &members[0].1);
    assert_eq!(seek.decoders_opened(), 2, "a backward jump opens a decoder");
}

// ------------------------------------------------------------ hostile

#[tokio::test]
async fn checksum_mismatches_are_refused() {
    let mut w = TarW::new();
    let mut b = block(b"a", 1, b'0', b"");
    b[0] = b'b';
    w.raw(&b).data(b"x");
    fatal(&w.finish(), "checksum").await;
}

#[tokio::test]
async fn garbage_and_truncated_headers_are_refused() {
    fatal(&[7u8; 512], "checksum").await;
    let mut w = TarW::new();
    w.file("a", b"1");
    let mut bytes = w.finish();
    bytes.truncate(1024 + 100);
    bytes[1024..].fill(1);
    fatal(&bytes, "inside a header").await;
}

#[tokio::test]
async fn sizes_past_the_container_are_refused_before_reading() {
    let mut w = TarW::new();
    w.raw(&block(b"a", 1 << 32, b'0', b"")).data(b"short");
    fatal(&w.finish(), "remain").await;
    // Base-256 sizes near u64::MAX: no overflow.
    let mut b = block(b"a", 0, b'0', b"");
    b[124] = 0x80;
    b[125..136].fill(0xff);
    seal(&mut b);
    let mut w = TarW::new();
    w.raw(&b);
    let err = parse(&w.finish()).await.expect_err("refused");
    assert_eq!(err.kind(), ErrorKind::Fatal);
}

#[tokio::test]
async fn compressed_streams_ending_inside_a_member_are_refused() {
    let mut w = TarW::new();
    w.raw(&block(b"a", 1 << 30, b'0', b""))
        .data(&pattern(4096, 1));
    for c in [Comp::Gz, Comp::Bz2, Comp::Xz, Comp::Zst] {
        let err = parse(&compress(c, &w.out)).await.expect_err("refused");
        assert_eq!(err.kind(), ErrorKind::Fatal, "{c:?}: {err}");
        assert!(
            err.to_string().contains("ends inside a member"),
            "{c:?}: {err}"
        );
    }
}

#[tokio::test]
async fn truncated_and_corrupt_compressed_streams_are_refused() {
    let (tar, _) = many(5, 50_000);
    for c in [Comp::Gz, Comp::Bz2, Comp::Xz, Comp::Zst] {
        let bytes = compress(c, &tar);
        let cut = &bytes[..bytes.len() / 2];
        let err = parse(cut).await.expect_err("truncated");
        assert_eq!(err.kind(), ErrorKind::Fatal, "{c:?}: {err}");
        let mut bad = bytes.clone();
        let i = bad.len() * 2 / 3;
        bad[i] ^= 0x55;
        bad[i + 1] ^= 0xaa;
        let err = parse(&bad).await.expect_err("corrupt");
        assert_eq!(err.kind(), ErrorKind::Fatal, "{c:?}: {err}");
    }
}

#[tokio::test]
async fn pax_abuse_is_refused() {
    // A record length past the header.
    let mut w = TarW::new();
    let data = b"999999 path=x\n";
    w.raw(&block(b"p", data.len() as u64, b'x', b"")).data(data);
    w.file("a", b"1");
    fatal(&w.finish(), "PAX").await;
    // A header too large to read into memory.
    let mut w = TarW::new();
    w.raw(&block(b"p", 64 << 20, b'x', b""));
    w.out.resize(w.out.len() + (64 << 20), b'x');
    fatal(&w.finish(), "PAX header").await;
    // An endless run of extension headers.
    let mut w = TarW::new();
    for _ in 0..20 {
        w.pax(&[("path", b"x")]);
    }
    w.file("a", b"1");
    fatal(&w.finish(), "extension headers in a row").await;
    // An extension header and then the end.
    let mut w = TarW::new();
    w.pax(&[("path", b"x")]);
    fatal(&w.finish(), "extension header").await;
}

#[tokio::test]
async fn huge_gnu_long_names_are_not_read() {
    let mut w = TarW::new();
    w.gnu_long(b'L', &vec![b'n'; 200_000]);
    w.file("x", b"1");
    w.file("ok", b"2");
    let idx = parse(&w.finish()).await.unwrap();
    assert_eq!(names(&idx), vec!["ok"]);
    assert!(matches!(
        idx.rejected()[0].reason,
        RejectReason::PathTooLongAtLeast { .. }
    ));
}

#[tokio::test]
async fn multi_volume_continuations_are_refused() {
    let mut w = TarW::new();
    w.raw(&block(b"part", 1, b'M', b"")).data(b"x");
    fatal(&w.finish(), "multi-volume").await;
}

#[tokio::test]
async fn traversal_and_absolute_names_are_left_out() {
    let mut w = TarW::new();
    for n in ["../evil", "/etc/passwd", "a/../../b", "C:\\x", "ok"] {
        w.file(n, b"x");
    }
    w.symlink("up", "../../../etc/passwd");
    let d = direct(&w.finish()).await;
    assert_eq!(names(&d.index), vec!["ok", "up"]);
    assert_eq!(d.index.rejected_total(), 4);
    let err = d.fs.open_read(&d.path("up")).await.err().unwrap();
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

/// `tar -c .` starts with a member for the folder itself.
#[tokio::test]
async fn a_tar_made_from_a_dot_has_nothing_left_out() {
    let mut w = TarW::new();
    w.dir("./")
        .file("./a", b"a")
        .dir("./d/")
        .file("./d/b", b"b");
    let tar = w.finish();
    for &c in ALL {
        let d = direct(&compress(c, &tar)).await;
        assert_eq!(names(&d.index), vec!["a", "d", "d/b"], "{c:?}");
        assert_eq!(d.index.rejected_total(), 0, "{c:?}");
    }
    let mut w = TarW::new();
    w.file(".", b"x").symlink("./", "a").dir("../").dir("./../");
    assert_eq!(direct(&w.finish()).await.index.rejected_total(), 4);
}

#[tokio::test]
async fn setuid_bits_are_dropped() {
    let mut b = block(b"suid", 1, b'0', b"");
    b[100..107].copy_from_slice(b"0004755");
    seal(&mut b);
    let mut w = TarW::new();
    w.raw(&b).data(b"x");
    let d = direct(&w.finish()).await;
    assert_eq!(
        d.fs.stat(&d.path("suid"), false).await.unwrap().mode,
        Some(0o755)
    );
}

#[tokio::test]
async fn decompression_bombs_are_refused_while_indexing() {
    // 32 MiB of zeros in one member; floor lowered so the test is quick.
    let limits = ArchiveLimits {
        ratio_floor: 1 << 20,
        max_ratio: 100,
        ..ArchiveLimits::DEFAULT
    };
    let mut w = TarW::new();
    w.file("zeros", &vec![0u8; 32 << 20]);
    let tar = w.finish();
    for c in [Comp::Gz, Comp::Bz2, Comp::Xz, Comp::Zst] {
        let err = parse_with(&compress(c, &tar), limits)
            .await
            .expect_err("refused");
        assert!(
            err.to_string()
                .contains("raise archive_max_ratio under [vfs]"),
            "{c:?}: {err}"
        );
    }
    // A compressed stream of nothing but headers' worth of zeros after an
    // end marker is also counted (the drain after the end).
    let mut w = TarW::new();
    w.file("a", b"1");
    let mut tar = w.finish();
    tar.resize(tar.len() + (32 << 20), 0);
    let err = parse_with(&zst(&tar), limits).await.expect_err("refused");
    assert!(
        err.to_string()
            .contains("raise archive_max_ratio under [vfs]"),
        "{err}"
    );
}

#[tokio::test]
async fn member_count_limits_apply() {
    let limits = ArchiveLimits {
        max_members: 10,
        ..ArchiveLimits::DEFAULT
    };
    let (tar, _) = many(20, 1);
    let err = parse_with(&gz(&tar), limits).await.expect_err("refused");
    assert!(
        err.to_string()
            .contains("raise archive_max_members under [vfs]"),
        "{err}"
    );
}

#[tokio::test]
async fn a_container_changed_under_a_live_mount_reads_as_an_error() {
    let (tar, members) = many(4, 100_000);
    let mem = MemFs::new();
    mem.put("/t.tar", &zst(&tar));
    let src = source(mem.clone(), "/t.tar", "tar");
    let p = provider(ArchiveLimits::DEFAULT);
    let index = TypedProvider::open_index(&p, &src).await.unwrap();
    let root = VPath::new(src.id.clone(), UnixPathBuf::root());
    let fs = TypedProvider::instantiate(&p, src, index).unwrap();
    mem.put("/t.tar", &zst(&tar[..tar.len() / 3]));
    let mut r = fs
        .open_read(&root.join(&members[3].0).unwrap())
        .await
        .unwrap();
    let mut v = Vec::new();
    assert!(r.read_to_end(&mut v).await.is_err());
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig { cases: 128, ..Default::default() })]

    /// Arbitrary bytes after a valid first member never panic: the open
    /// succeeds or is a clean error.
    #[test]
    fn arbitrary_tails_never_panic(tail in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..2000)) {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let mut w = TarW::new();
        w.file("first", b"1");
        let mut bytes = w.out.clone();
        bytes.extend_from_slice(&tail);
        if let Err(e) = rt.block_on(parse(&bytes)) {
            proptest::prop_assert!(matches!(e.kind(), ErrorKind::Fatal | ErrorKind::NotFound), "{e}");
        }
    }

    /// Valid compressed archives with bytes flipped: never a panic, and
    /// every member listed reads to its size or fails cleanly.
    #[test]
    fn mutated_compressed_archives_never_panic(
        codec in 0usize..5,
        flips in proptest::collection::vec((proptest::prelude::any::<usize>(), proptest::prelude::any::<u8>()), 1..6),
    ) {
        let c = [Comp::Plain, Comp::Gz, Comp::Bz2, Comp::Xz, Comp::ZstFrames(2000)][codec];
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let (tar, _) = many(4, 3000);
        let mut bytes = compress(c, &tar);
        for (at, v) in flips {
            let i = at % bytes.len();
            bytes[i] = v;
        }
        rt.block_on(async {
            let mem = MemFs::new();
            mem.put("/t.tar", &bytes);
            let src = source(mem, "/t.tar", "tar");
            let p = provider(ArchiveLimits::DEFAULT);
            if let Ok(index) = TypedProvider::open_index(&p, &src).await {
                let root = VPath::new(src.id.clone(), UnixPathBuf::root());
                let fs = TypedProvider::instantiate(&p, src, index.clone()).unwrap();
                for n in names(&index) {
                    let path = root.join(&n).unwrap();
                    if let Ok(mut r) = fs.open_read(&path).await {
                        let mut v = Vec::new();
                        if r.read_to_end(&mut v).await.is_ok() {
                            let size = fs.stat(&path, true).await.unwrap().size;
                            proptest::prop_assert_eq!(v.len() as u64, size);
                        }
                    }
                }
            }
            Ok(())
        })?;
    }
}

/// Indexing time of a 100k-member archive per codec. Run with
/// `cargo test --release -p duet-archive --test tar -- --ignored
/// measure_100k --nocapture`.
#[tokio::test]
#[ignore = "measurement, run by hand"]
async fn measure_100k_member_indexing() {
    let mut w = TarW::new();
    for i in 0..100_000 {
        w.file(&format!("d{}/f{i:06}.txt", i % 100), &pattern(100, i));
    }
    let tar = w.finish();
    for c in [Comp::Plain, Comp::Gz, Comp::Bz2, Comp::Xz, Comp::Zst] {
        let bytes = compress(c, &tar);
        let started = std::time::Instant::now();
        let idx = parse(&bytes).await.unwrap();
        eprintln!(
            "{c:?}: {} nodes from {} bytes ({} of tar) in {:?}",
            idx.node_count(),
            bytes.len(),
            tar.len(),
            started.elapsed()
        );
    }
}

// ------------------------------------------------------------ review round (B7)

use duet_archive::ArchiveFormat;
use duet_archive::tar::{SpillConfig, TarState};
use duet_vfs::mount::{MountSource, ScratchSpace};

/// A container rewritten in place, same size, one byte flipped at 3/4,
/// its mtime moved on by 2 s (the kernel's coarse timestamp clock could
/// otherwise leave it unchanged when the rewrite follows the indexing
/// within a few milliseconds, as it does in a test).
fn rewrite_in_place(path: &std::path::Path) {
    use std::os::unix::fs::FileExt;
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    let len = f.metadata().unwrap().len();
    let at = len * 3 / 4;
    let mut b = [0u8; 1];
    std::fs::File::open(path)
        .unwrap()
        .read_exact_at(&mut b, at)
        .unwrap();
    f.write_all_at(&[b[0] ^ 0x5a], at).unwrap();
    let m = f.metadata().unwrap().modified().unwrap();
    f.set_modified(m + std::time::Duration::from_secs(2))
        .unwrap();
}

/// What a member read gives after the container changed.
async fn read_result(fs: &dyn FileSystem, p: &VPath) -> Result<Vec<u8>, ErrorKind> {
    let mut r = fs.open_read(p).await.map_err(|e| e.kind())?;
    let mut v = Vec::new();
    match r.read_to_end(&mut v).await {
        Ok(_) => Ok(v),
        Err(e) => {
            assert!(e.to_string().contains("changed"), "{e}");
            Err(duet_types::VfsError::from_io(e).kind())
        }
    }
}

#[tokio::test]
async fn a_container_changed_after_mounting_fails_retryable_not_wrong_bytes() {
    let (tar, members) = many(8, 300_000);
    for c in [
        Comp::Plain,
        Comp::Gz,
        Comp::Bz2,
        Comp::Xz,
        Comp::ZstFrames(1 << 20),
    ] {
        let w = World::plain();
        let file = w.dir.path().join(format!("t.{}", ext(c)));
        std::fs::write(&file, compress(c, &tar)).unwrap();
        let container = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
        let root = nested("tar", container);
        let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
        // One read first, so a decoder sits in the pool.
        let first = root.join(&members[0].0).unwrap();
        assert_eq!(read_result(&*w.vfs, &first).await.unwrap(), members[0].1);
        rewrite_in_place(&file);
        for (name, _) in &members[5..] {
            let got = read_result(&*w.vfs, &root.join(name).unwrap()).await;
            assert_eq!(got, Err(ErrorKind::Retryable), "{c:?} {name}");
        }
        // The pooled decoder is not reused either.
        let got = read_result(&*w.vfs, &root.join(&members[1].0).unwrap()).await;
        assert_eq!(got, Err(ErrorKind::Retryable), "{c:?} after reuse");
    }
}

#[tokio::test]
async fn an_ar_container_changed_after_mounting_fails_retryable() {
    let w = World::plain();
    let file = w.dir.path().join("t.a");
    std::fs::write(&file, ar_gnu(&[(b"a", &[1u8; 1000]), (b"b", &[2u8; 1000])])).unwrap();
    let container = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
    let root = nested("ar", container);
    let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
    assert_eq!(
        read(&*w.vfs, &root.join("a").unwrap()).await,
        vec![1u8; 1000]
    );
    rewrite_in_place(&file);
    let err = w
        .vfs
        .open_read(&root.join("b").unwrap())
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind(), ErrorKind::Retryable, "{err}");
    assert!(err.to_string().contains("changed"), "{err}");
}

/// The format and a mount state used directly (to see the budget, the
/// pool and the spills).
struct Raw {
    fmt: TarFormat,
    src: MountSource,
    index: Arc<Index>,
    state: TarState,
    _tmp: Option<tempfile::TempDir>,
}

impl Raw {
    async fn new(bytes: &[u8], fmt: TarFormat, scratch: bool, limits: ArchiveLimits) -> Raw {
        let mem = MemFs::new();
        mem.put("/t.tar", bytes);
        Raw::of(source(mem, "/t.tar", "tar"), fmt, scratch, limits).await
    }

    async fn of(mut src: MountSource, fmt: TarFormat, scratch: bool, limits: ArchiveLimits) -> Raw {
        let tmp = scratch.then(|| tempfile::tempdir().unwrap());
        if let Some(t) = &tmp {
            src.options.scratch = Some(ScratchSpace::standalone(t.path().join("mounts"), None));
        }
        Raw::over(src, tmp, fmt, limits).await
    }

    async fn over(
        src: MountSource,
        tmp: Option<tempfile::TempDir>,
        fmt: TarFormat,
        limits: ArchiveLimits,
    ) -> Raw {
        let p = ArchiveProvider::new(fmt, limits);
        let index = TypedProvider::open_index(&p, &src).await.unwrap();
        let state = fmt.mount_state(&src, &index).unwrap();
        Raw {
            fmt,
            src,
            index,
            state,
            _tmp: tmp,
        }
    }

    fn seek(&self) -> Arc<SeekShared> {
        seek_index_of(&self.index).unwrap()
    }

    async fn open(&self, name: &str) -> Box<dyn duet_vfs::AsyncReadSeek> {
        let id = self
            .index
            .lookup(&UnixPathBuf::new(&format!("/{name}")).unwrap(), true)
            .unwrap();
        let member = self.index.file(id).unwrap();
        self.fmt
            .open_member(&self.src, &self.state, member)
            .await
            .unwrap()
    }

    async fn read(&self, name: &str) -> Vec<u8> {
        let mut r = self.open(name).await;
        let mut v = Vec::new();
        r.read_to_end(&mut v).await.unwrap();
        v
    }
}

/// An xz stream whose (single) block header claims a dictionary of
/// `2^n`-style property `prop` instead of the one it was written with.
fn xz_with_dict_prop(tar: &[u8], prop: u8) -> Vec<u8> {
    let mut x = xz(tar, None);
    // The block header follows the 12-byte stream header.
    let hlen = (usize::from(x[12]) + 1) * 4;
    let h = 12..12 + hlen;
    let pos = x[h.clone()]
        .windows(2)
        .position(|w| w == [0x21, 0x01])
        .expect("LZMA2 filter flags");
    x[12 + pos + 2] = prop;
    let mut crc = flate2::Crc::new();
    crc.update(&x[12..12 + hlen - 4]);
    x[12 + hlen - 4..12 + hlen].copy_from_slice(&crc.sum().to_le_bytes());
    x
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn decoder_memory_is_budgeted_per_mount() {
    let (tar, members) = many(12, 20_000);
    // 48 MiB dictionaries (property 25: 3 << 23), a 100 MiB budget: at
    // most two decoders at once.
    let bytes = xz_with_dict_prop(&tar, 25);
    let fmt = TarFormat {
        decoder_memory: 100 << 20,
        ..TarFormat::default()
    };
    let raw = Arc::new(Raw::new(&bytes, fmt, false, ArchiveLimits::DEFAULT).await);
    let mut tasks = Vec::new();
    for (i, (name, data)) in members.iter().enumerate().rev() {
        let raw = raw.clone();
        let (name, data) = (name.clone(), data.clone());
        tasks.push(tokio::spawn(async move {
            assert!(raw.read(&name).await == data, "{i}");
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let budget = raw.state.decoder_memory();
    assert!(
        budget.peak() <= 100 << 20,
        "peak {} MiB",
        budget.peak() >> 20
    );
    assert!(budget.peak() >= 48 << 20, "charged at all");
    // 48 MiB decoders may idle in the pool; their charges are reclaimed
    // when a read needs the memory.
    assert!(raw.state.idle_decoders() <= duet_archive::tar::POOL_SIZE);
}

#[tokio::test]
async fn large_dictionaries_are_not_pooled_and_huge_ones_refused() {
    let (tar, members) = many(2, 1000);
    // 96 MiB (property 29: 3 << 25): read, then dropped rather than kept.
    let raw = Raw::new(
        &xz_with_dict_prop(&tar, 29),
        TarFormat::default(),
        false,
        ArchiveLimits::DEFAULT,
    )
    .await;
    assert_eq!(raw.read(&members[1].0).await, members[1].1);
    assert_eq!(raw.state.idle_decoders(), 0);
    assert_eq!(raw.state.decoder_memory().used(), 0);
    // 128 MiB (property 30), the most there may be: its decoder needs a
    // little more than the dictionary.
    let raw = Raw::new(
        &xz_with_dict_prop(&tar, 30),
        TarFormat::default(),
        false,
        ArchiveLimits::DEFAULT,
    )
    .await;
    assert_eq!(raw.read(&members[1].0).await, members[1].1);
    // 256 MiB (property 32): over the per-block limit, refused at indexing.
    let err = parse(&xz_with_dict_prop(&tar, 32))
        .await
        .expect_err("refused");
    assert!(err.to_string().contains("dictionary"), "{err}");
}

#[tokio::test]
async fn junk_after_the_stream_does_not_widen_the_ratio_limit() {
    let limits = ArchiveLimits {
        ratio_floor: 1 << 20,
        max_ratio: 100,
        ..ArchiveLimits::DEFAULT
    };
    let mut w = TarW::new();
    w.file("zeros", &vec![0u8; 32 << 20]);
    let mut bytes = gz(&w.finish());
    // Enough junk that the file size alone would allow 32 MiB at 100:1.
    bytes.extend(std::iter::repeat_n(0xee, 400_000));
    let err = parse_with(&bytes, limits).await.expect_err("refused");
    assert!(
        err.to_string()
            .contains("raise archive_max_ratio under [vfs]"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_read_stops_decoding() {
    // 512 MiB of zeros in a single frame, the member at the end.
    let limits = ArchiveLimits {
        max_ratio: u64::MAX / 2,
        ..ArchiveLimits::DEFAULT
    };
    let mut w = TarW::new();
    w.file("pad", &vec![0u8; 512 << 20]);
    w.file("last", b"end");
    let tar = w.finish();
    let raw = Raw::new(&zst(&tar), TarFormat::default(), false, limits).await;
    let seek = raw.seek();
    let mut r = raw.open("last").await;
    let mut buf = [0u8; 3];
    // Starts the far read on the blocking pool, then abandons it.
    use futures_util::FutureExt;
    assert!(r.read(&mut buf).now_or_never().is_none());
    drop(r);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut last = seek.decoded_bytes();
    let mut still = 0;
    while still < 5 {
        assert!(
            std::time::Instant::now() < deadline,
            "decoding never stopped"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let now = seek.decoded_bytes();
        still = if now == last { still + 1 } else { 0 };
        last = now;
    }
    assert!(
        last < 400 << 20,
        "decoded {} MiB after the drop",
        last >> 20
    );
    assert_eq!(
        raw.state.idle_decoders(),
        0,
        "the abandoned decoder is dropped"
    );
}

/// Nor does one that is given any amount of data to make nothing of.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_read_stops_though_nothing_is_unpacked() {
    let mut w = TarW::new();
    w.file("last", b"end");
    let tar = w.finish();
    // Some 27 MiB of empty frames between the header and the data.
    let mut bytes = zst(&tar[..512]);
    bytes.extend(zstd::encode_all(&b""[..], 1).unwrap().repeat(3_000_000));
    bytes.extend(zst(&tar[512..]));
    let mem = MemFs::new();
    mem.put("/t.tar", &bytes);
    let live = Arc::new(Mutex::new(Live {
        bytes,
        fault: None,
        stall: None,
        given: 0,
    }));
    let mut src = source(mem.clone(), "/t.tar", "tar");
    src.fs = Arc::new(LiveFs {
        inner: mem,
        live: live.clone(),
    });
    let raw = Raw::of(src, TarFormat::default(), false, ArchiveLimits::DEFAULT).await;
    live.lock().unwrap().given = 0;
    let given = || live.lock().unwrap().given;
    let mut r = raw.open("last").await;
    // Every open reader of the container holds one.
    let resting = Arc::strong_count(&live);
    {
        let mut buf = [0u8; 3];
        let mut read = std::pin::pin!(r.read(&mut buf));
        while given() < 2 << 20 {
            let waits = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(read.as_mut().poll(cx).is_pending())
            });
            assert!(waits.await, "it was to take longer");
            tokio::task::yield_now().await;
        }
    }
    drop(r);
    let (at, begun) = (given(), std::time::Instant::now());
    let memory = raw.state.decoder_memory();
    while Arc::strong_count(&live) > resting || memory.used() > 0 {
        assert!(begun.elapsed() < std::time::Duration::from_secs(20));
        tokio::task::yield_now().await;
    }
    assert!(given() - at <= 1 << 20, "{} more bytes", given() - at);
}

#[tokio::test]
async fn only_the_decoder_asked_for_is_ended() {
    let (tar, members) = many(2, 1000);
    let raw = Raw::new(
        &xz(&tar, None),
        TarFormat::default(),
        false,
        ArchiveLimits::DEFAULT,
    )
    .await;
    raw.read(&members[0].0).await;
    let used = raw.state.decoder_memory().used();
    assert!(raw.state.idle_decoders() == 1 && used > 0);
    assert!(!raw.state.evict_one(&|_| false));
    assert_eq!(raw.state.idle_decoders(), 1);
    assert!(raw.state.evict_one(&|n| n == used));
    assert_eq!(raw.state.idle_decoders(), 0);
    assert_eq!(raw.state.decoder_memory().used(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pool_keeps_at_most_pool_size_idle_decoders() {
    let (tar, members) = many(8, 300_000);
    let raw = Raw::new(
        &compress(Comp::ZstFrames(100_000), &tar),
        TarFormat::default(),
        false,
        ArchiveLimits::DEFAULT,
    )
    .await;
    // Six streams at once, each with its own decoder.
    let mut streams = Vec::new();
    for (name, data) in members.iter().take(6) {
        let mut r = raw.open(name).await;
        let mut b = vec![0u8; 1000];
        r.read_exact(&mut b).await.unwrap();
        assert_eq!(&b[..], &data[..1000]);
        streams.push(r);
    }
    drop(streams);
    assert_eq!(raw.state.idle_decoders(), duet_archive::tar::POOL_SIZE);
    assert_eq!(raw.state.pool_evictions(), 2);
}

/// A solid (single-frame) stream with the spill cache: the tail ring
/// serves members near the end without decoding; a member before it is
/// decoded once and then re-read, and seeked backwards in, from its spill.
#[tokio::test]
async fn the_spill_cache_serves_solid_streams() {
    let (tar, members) = many(24, 2 << 20);
    let fmt = TarFormat {
        spill: SpillConfig {
            tail: 12 << 20,
            per_mount: 8 << 20,
            per_member: 4 << 20,
            ..SpillConfig::DEFAULT
        },
        ..TarFormat::default()
    };
    for c in [Comp::Zst, Comp::Xz, Comp::Bz2] {
        let raw = Raw::new(&compress(c, &tar), fmt, true, ArchiveLimits::DEFAULT).await;
        let seek = raw.seek();
        assert_eq!(seek.index().unwrap().points.len(), 1, "{c:?}");
        let (lo, hi) = seek.ring().expect("a tail ring").range();
        // (Less the rest of a block that was overwritten in part.)
        let least = (12 << 20) - (64 << 10);
        assert!((least..=12 << 20).contains(&(hi - lo)), "{c:?}");
        // The last members: from the ring, nothing decoded.
        for (name, data) in &members[20..] {
            assert!(&raw.read(name).await == data, "{c:?} {name}");
        }
        assert_eq!(seek.decoded_bytes(), 0, "{c:?}: the ring served them");
        // A member in the middle: a first, forward read spills nothing ...
        let (name, data) = &members[10];
        assert!(&raw.read(name).await == data);
        assert!(seek.decoded_bytes() > 20 << 20, "{c:?}");
        assert_eq!(
            raw.state.spill_files(),
            0,
            "{c:?}: a forward read spills nothing"
        );
        // ... the second read spills it as it decodes ...
        assert!(&raw.read(name).await == data);
        assert_eq!(raw.state.spill_files(), 1, "{c:?}");
        let after_spill = seek.decoded_bytes();
        // ... and later reads and backward seeks come from the spill.
        assert!(&raw.read(name).await == data);
        let mut r = raw.open(name).await;
        r.seek(std::io::SeekFrom::End(-100)).await.unwrap();
        let mut b = [0u8; 100];
        r.read_exact(&mut b).await.unwrap();
        r.seek(std::io::SeekFrom::Start(5)).await.unwrap();
        let mut a = [0u8; 10];
        r.read_exact(&mut a).await.unwrap();
        assert_eq!(&a, &data[5..15]);
        assert_eq!(
            seek.decoded_bytes(),
            after_spill,
            "{c:?}: spill served them"
        );
        // A backward seek within a first read spills the member too.
        let (name, data) = &members[12];
        let mut r = raw.open(name).await;
        let mut head = vec![0u8; 1 << 20];
        r.read_exact(&mut head).await.unwrap();
        r.seek(std::io::SeekFrom::Start(0)).await.unwrap();
        let mut all = Vec::new();
        r.read_to_end(&mut all).await.unwrap();
        assert!(&all == data, "{c:?}");
        assert_eq!(raw.state.spill_files(), 2, "{c:?}");
        assert!(raw.state.spilled_bytes() <= 8 << 20);
    }
}

/// A solid tar inside an encrypted archive: neither ring nor member spills,
/// the right bytes all the same, and small steps back share their passes.
#[tokio::test]
async fn nothing_confidential_is_spilled() {
    let (tar, members) = many(8, 3 << 20);
    for confidential in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let space = ScratchSpace::standalone(tmp.path().join("mounts"), None);
        let mem = MemFs::new();
        mem.put("/t.tar", &zst(&tar));
        let mut src = source(mem, "/t.tar", "tar");
        src.options.scratch = Some(space);
        src.confidential = confidential;
        let fmt = TarFormat {
            spill: SpillConfig {
                tail: 4 << 20,
                ..SpillConfig::DEFAULT
            },
            ..TarFormat::default()
        };
        let raw = Raw::over(src, Some(tmp), fmt, ArchiveLimits::DEFAULT).await;
        let seek = raw.seek();
        assert_eq!(seek.ring().is_none(), confidential);
        let (name, data) = &members[2];
        for _ in 0..2 {
            assert!(&raw.read(name).await == data);
        }
        assert_eq!(raw.state.spill_files(), usize::from(!confidential));
        if !confidential {
            continue;
        }
        let mut r = raw.open(name).await;
        let before = seek.decoded_bytes();
        let mut end = data.len();
        while end > 0 {
            let at = end.saturating_sub(100_003);
            let mut buf = vec![0u8; end - at];
            r.seek(std::io::SeekFrom::Start(at as u64)).await.unwrap();
            r.read_exact(&mut buf).await.unwrap();
            assert!(buf == data[at..end], "at {at}");
            end = at;
        }
        // The member ends some 9 MiB into the stream.
        let decoded = seek.decoded_bytes() - before;
        assert!(decoded <= 5 * (10 << 20), "decoded {decoded}");
        assert_eq!(raw.state.spill_files(), 0);
    }
}

#[tokio::test]
async fn no_ring_for_streams_with_checkpoints() {
    let (tar, _) = many(12, 2 << 20);
    for c in [Comp::Gz, Comp::ZstFrames(1 << 20), Comp::XzBlocks(1 << 20)] {
        let raw = Raw::new(
            &compress(c, &tar),
            TarFormat::default(),
            true,
            ArchiveLimits::DEFAULT,
        )
        .await;
        assert!(raw.seek().ring().is_none(), "{c:?}");
    }
}

#[tokio::test]
async fn sha256_xz_checks_are_verified() {
    use lzma_rust2::{CheckType, XzOptions};
    let (tar, _) = many(3, 5000);
    let mut o = XzOptions::with_preset(0);
    o.set_check_sum_type(CheckType::Sha256);
    let mut x = xz_with(&tar, o);
    // The block's check: the 32 bytes before the index (which starts
    // after the last block; find it as the footer's backward size says).
    let n = x.len();
    let backward = (u32::from_le_bytes([x[n - 8], x[n - 7], x[n - 6], x[n - 5]]) as usize + 1) * 4;
    let index_at = n - 12 - backward;
    x[index_at - 1] ^= 1;
    let err = parse(&x).await.expect_err("refused");
    assert!(err.to_string().contains("check"), "{err}");
}

/// Code review: a member spill whose write fails is dropped from the
/// stream; the read goes on from its decoder instead of decompressing
/// from the start of the stream for every chunk.
#[tokio::test]
async fn a_failing_member_spill_falls_back_to_the_decoder() {
    let (tar, members) = many(6, 4 << 20);
    let fmt = TarFormat {
        spill: SpillConfig {
            tail: 0,
            ..SpillConfig::DEFAULT
        },
        ..TarFormat::default()
    };
    let raw = Raw::new(&zst(&tar), fmt, true, ArchiveLimits::DEFAULT).await;
    let seek = raw.seek();
    let (name, data) = &members[3];
    assert!(&raw.read(name).await == data);
    // The second read would spill it; every spill write fails.
    raw.state.fail_spill_writes(true);
    let (opened, decoded) = (seek.decoders_opened(), seek.decoded_bytes());
    assert!(&raw.read(name).await == data);
    assert_eq!(
        seek.decoders_opened() - opened,
        1,
        "one decoder, not one per chunk"
    );
    let again = seek.decoded_bytes() - decoded;
    // From the start of the stream to the end of the member, once.
    assert!(again <= (4 * (4 << 20)) + (1 << 20), "decoded {again}");
}

/// The cache folder can be on a drive that says only at a close that it could not
/// keep what it took: nothing is read back from it then, and the file is right.
#[tokio::test]
async fn data_safety_what_the_cache_did_not_keep_is_read_from_the_archive() {
    let (tar, members) = many(12, 4 << 20);
    for (name, kept) in [("lost-EIO", false), ("fine", true)] {
        for tail in [0, 8 << 20] {
            let tmp = tempfile::tempdir().unwrap();
            let cache = tmp.path().join(duet_vfs::failpoint::LATE_ERRORS).join(name);
            let mem = MemFs::new();
            mem.put("/t.tar", &zst(&tar));
            let mut src = source(mem, "/t.tar", "tar");
            src.options.scratch = Some(ScratchSpace::standalone(cache.join("mounts"), None));
            let fmt = TarFormat {
                spill: SpillConfig {
                    tail,
                    ..SpillConfig::DEFAULT
                },
                ..TarFormat::default()
            };
            let raw = Raw::over(src, Some(tmp), fmt, ArchiveLimits::DEFAULT).await;
            let what = format!("{name} {tail}");
            assert_eq!(raw.seek().ring().is_some(), kept && tail > 0, "{what}");
            let (member, data) = &members[3];
            for _ in 0..3 {
                assert!(&raw.read(member).await == data, "{what}");
            }
            let before = raw.seek().decoded_bytes();
            assert!(&raw.read(member).await == data, "{what}");
            // (From the start of the archive, or not at all.)
            assert_eq!(raw.seek().decoded_bytes() > before, !kept, "{what}");
            let (last, data) = members.last().unwrap();
            assert!(&raw.read(last).await == data, "{what}");
        }
    }
}

/// What a drive does to the files without a name below `cache` that it took and did
/// not write: `how` gets each. How many there were.
fn spoil(cache: &std::path::Path, how: impl Fn(std::fs::File)) -> usize {
    let fds = std::fs::read_dir("/proc/self/fd").unwrap();
    let ours = fds.filter_map(|fd| {
        let fd = fd.unwrap().path();
        let to = std::fs::read_link(&fd).ok()?;
        let is_copy = to.starts_with(cache) && to.to_str()?.contains(".bin");
        is_copy.then(|| std::fs::File::options().write(true).open(fd).ok())?
    });
    ours.map(how).count()
}

/// Old content where the new was to be.
fn stale(file: std::fs::File) {
    use std::os::unix::fs::FileExt;
    let len = file.metadata().unwrap().len();
    file.write_all_at(&vec![b'x'; len as usize], 0).unwrap();
}

/// As if the drive were gone: every read fails.
fn gone(file: std::fs::File) {
    file.set_len(0).unwrap();
}

/// A drive can lose what it took and tell nobody who reads. Then the archive is read
/// again, now and by whoever comes later; also if the drive goes away.
#[tokio::test]
async fn data_safety_what_the_cache_lost_later_is_read_from_the_archive() {
    let (tar, members) = many(12, 4 << 20);
    for (how, spoiled) in [("stale", stale as fn(_)), ("gone", gone)] {
        for tail in [0, 8 << 20] {
            let what = format!("{how} {tail}");
            let tmp = tempfile::tempdir().unwrap();
            let cache = tmp.path().canonicalize().unwrap();
            let mem = MemFs::new();
            mem.put("/t.tar", &zst(&tar));
            let mut src = source(mem, "/t.tar", "tar");
            src.options.scratch = Some(ScratchSpace::standalone(cache.join("mounts"), None));
            let fmt = TarFormat {
                spill: SpillConfig {
                    tail,
                    ..SpillConfig::DEFAULT
                },
                ..TarFormat::default()
            };
            let raw = Raw::over(src, Some(tmp), fmt, ArchiveLimits::DEFAULT).await;
            // The one is in the ring, the other gets a file of its own.
            let (member, data) = match tail {
                0 => &members[3],
                _ => members.last().unwrap(),
            };
            for _ in 0..3 {
                assert!(&raw.read(member).await == data, "{what}");
            }
            let before = raw.seek().decoded_bytes();
            assert!(&raw.read(member).await == data, "{what}");
            assert_eq!(raw.seek().decoded_bytes(), before, "{what}: from the cache");
            assert_eq!(spoil(&cache, spoiled), 1, "{what}");
            for _ in 0..3 {
                assert!(&raw.read(member).await == data, "{what}");
            }
            assert!(raw.seek().decoded_bytes() > before, "{what}");
            if let Some(ring) = raw.seek().ring() {
                assert!(!ring.covers(ring.range().0, 1), "{what}: not tried again");
            }
        }
    }
}

/// The copy of an archive that is in another one is all there is to read: an error
/// then, and nothing that is not in the archive.
#[tokio::test]
async fn data_safety_what_the_cache_lost_of_a_nested_archive_is_an_error() {
    let (inner, members) = many(3, 1 << 20);
    let mut outer = TarW::new();
    outer.file("inner.tar", &inner);
    let outer = zst(&outer.finish());
    for (how, spoiled) in [("stale", stale as fn(_)), ("gone", gone)] {
        let w = World::plain();
        w.remote.put("/t.tar", &outer);
        let inside = nested("tar", vp("sftp://host/t.tar")).join("inner.tar");
        let root = nested("tar", inside.unwrap());
        let read = async |name: &str| {
            let mut file = w.vfs.open_read(&root.join(name).unwrap()).await.unwrap();
            let mut all = Vec::new();
            file.read_to_end(&mut all).await.map(|_| all)
        };
        for (name, data) in &members {
            assert!(&read(name).await.unwrap() == data, "{how}");
        }
        // (Else it is closed, and copied again.)
        let _open = w.vfs.open_read(&root.join("m0000").unwrap()).await.unwrap();
        let cache = w.dir.path().canonicalize().unwrap();
        assert!(spoil(&cache, spoiled) > 0, "{how}");
        for (name, _) in &members {
            let e = read(name).await.expect_err(how).to_string();
            assert!(how == "gone" || e.contains("cache folder"), "{e}");
        }
    }
}

/// Safety re-audit: copying out every member of a solid stream with many
/// small members creates no scratch files (or descriptors).
#[tokio::test]
async fn many_small_members_are_not_spilled() {
    fn fds() -> usize {
        std::fs::read_dir("/proc/self/fd").unwrap().count()
    }
    let mut w = TarW::new();
    for i in 0..20_000 {
        w.file(&format!("f{i:05}"), &pattern(100, i));
    }
    let raw = Raw::new(
        &zst(&w.finish()),
        TarFormat::default(),
        true,
        ArchiveLimits::DEFAULT,
    )
    .await;
    let before = fds();
    for round in 0..2 {
        for i in (0..20_000).step_by(7) {
            let v = raw.read(&format!("f{i:05}")).await;
            assert_eq!(v.len(), 100, "{round}");
        }
    }
    assert_eq!(raw.state.spill_files(), 0);
    assert!(
        fds() <= before + 16,
        "{} descriptors open, {before} before",
        fds()
    );
    // Members large enough to spill: at most `max_members` files.
    let (tar, members) = many(10, 2 << 20);
    let fmt = TarFormat {
        spill: SpillConfig {
            tail: 0,
            max_members: 3,
            ..SpillConfig::DEFAULT
        },
        ..TarFormat::default()
    };
    let raw = Raw::new(&zst(&tar), fmt, true, ArchiveLimits::DEFAULT).await;
    for _ in 0..2 {
        for (name, data) in &members {
            assert!(&raw.read(name).await == data);
        }
    }
    assert_eq!(raw.state.spill_files(), 3);
}
