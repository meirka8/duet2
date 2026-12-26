// SPDX-License-Identifier: MIT
//! 7z reading (T-6.1.5): archives by 7-Zip itself, solid blocks read in one
//! pass, passwords, hostile headers, decoder memory and lifetime, and the
//! read-only conformance suite.

mod common;
mod sevenz_support;
mod tar_util;
mod zip_crypto_support;
mod zip_support;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::*;
use duet_archive::sevenz::{MAX_CODERS, MIN_CHARGE, SevenZFormat};
use duet_archive::zip::WrongPasswordOrDamaged;
use duet_archive::{ArchiveFormat, ArchiveLimits, Formats, RejectReason};
use duet_types::{Caps, EntryKind, ErrorKind, MountId, Timestamp, UnixPathBuf, VPath, VfsError};
use duet_vfs::FileSystem;
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{CancelToken, MountOptions, PasswordCache, Secret, SecretSource};
use sevenz_support::*;
use tar_util::pattern;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use zip_crypto_support::{Live, LiveFs};

macro_rules! conformance {
    ($($m:ident => $place:expr, $solid:expr;)*) => {$(
        mod $m {
            #[allow(unused_imports)]
            use super::*;
            duet_vfs::read_only_conformance!(SevenZBackend { place: $place, solid: $solid });
        }
    )*};
}

conformance! {
    solid_local => Place::Local, true;
    solid_mem => Place::Mem, true;
    solid_spilled => Place::MemSpilled, true;
    solid_in_7z => Place::Nested, true;
    blocks_local => Place::Local, false;
}

// ------------------------------------------------------------ helpers

/// Polls `f` once; whether it is not done.
async fn pending<F: Future>(mut f: std::pin::Pin<&mut F>) -> bool {
    std::future::poll_fn(|cx| std::task::Poll::Ready(f.as_mut().poll(cx).is_pending())).await
}

fn many(n: usize, size: usize) -> Vec<(String, Vec<u8>)> {
    (0..n)
        .map(|i| (format!("d/f{i:03}"), pattern(size, i as u64 + 1)))
        .collect()
}

fn solid(members: &[(String, Vec<u8>)]) -> Vec<u8> {
    let e = members.iter().map(|(n, d)| E::file(n, d.clone())).collect();
    sevenz(&[B::lzma2(e)])
}

/// What `tests/fixtures/sevenz` holds.
fn expected() -> [(&'static str, Vec<u8>); 4] {
    let mut text = Vec::new();
    for i in 0..2000 {
        text.extend(format!("line {i} of the first file\n").bytes());
    }
    let mut code = Vec::new();
    for i in 0..3000u32 {
        code.extend([0x55, 0x48, 0x89, 0xe5, 0xe8]);
        // The length after the five bytes above, plus what is left of it.
        let to = ((i % 7) * 4096).wrapping_sub(code.len() as u32 - 5 + 9);
        code.extend(to.to_le_bytes());
        code.extend([(i % 251) as u8, 0xc3]);
    }
    [
        ("a.txt", text),
        ("dir/code.bin", code),
        ("empty", Vec::new()),
        ("dir/żółć.txt", "zażółć gęślą jaźń\n".into()),
    ]
}

fn root() -> VPath {
    nested("sevenz", vp("sftp://host/t.7z"))
}

fn below(root: &VPath, path: &str) -> VPath {
    path.split('/')
        .fold(root.clone(), |p, name| p.join(name).unwrap())
}

fn put(bytes: &[u8]) -> World {
    let w = World::plain();
    w.remote.put("/t.7z", bytes);
    w
}

async fn read(fs: &dyn FileSystem, name: &str) -> std::io::Result<Vec<u8>> {
    let mut r = fs
        .open_read(&below(&root(), name))
        .await
        .map_err(std::io::Error::other)?;
    let mut v = Vec::new();
    r.read_to_end(&mut v).await?;
    Ok(v)
}

fn cache(password: &str) -> PasswordCache {
    let c = PasswordCache::new();
    let mount = root().mount().clone();
    c.set(&mount, Secret::from_slice(password.as_bytes()))
        .unwrap();
    c
}

// ------------------------------------------------- 7-Zip's archives

#[tokio::test]
async fn archives_by_7zip_open() {
    for name in ["solid", "nonsolid", "ppmd", "bcj2", "bzip2", "copy"] {
        let w = put(&fixture(&format!("{name}.7z")));
        let tab = w.table.mount(root().mount(), "tab").await.unwrap();
        assert_eq!(tab.hidden_members(), 0, "{name}");
        for (path, want) in expected() {
            assert!(read(&*w.vfs, path).await.unwrap() == want, "{name}: {path}");
        }
        let stat = |p: &'static str, follow| {
            let vfs = w.vfs.clone();
            async move { vfs.stat(&below(&root(), p), follow).await.unwrap() }
        };
        let a = stat("a.txt", false).await;
        assert_eq!(a.mode, Some(0o640));
        assert_eq!(a.modified, Some(Timestamp::new(1_700_000_000, 0)));
        assert_eq!(stat("dir/none", false).await.kind, EntryKind::Directory);
        assert_eq!(stat("empty", false).await.kind, EntryKind::File);
        let link = stat("link", false).await;
        assert_eq!(link.kind, EntryKind::Symlink);
        assert_eq!(link.symlink_target.as_deref(), Some("dir/code.bin"));
        assert_eq!(stat("link", true).await.size, 33_000, "{name}");
        let caps = w.vfs.caps_for(&below(&root(), "a.txt"));
        assert_eq!(caps.contains(Caps::CHEAP_SEEK), name == "copy", "{name}");
    }
}

#[tokio::test]
async fn a_method_without_decoder_lists_and_says_its_name() {
    let raw = Raw::new(&fixture("deflate.7z")).await;
    let e = raw.try_open("a.txt").await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::Fatal);
    assert!(e.message().to_lowercase().contains("deflate"), "{e}");
    // The link's target cannot be known.
    assert_eq!(raw.index.rejected_total(), 1);

    let mut b = B::copy(vec![E::file("x", "data")]);
    b.id = vec![4, 1, 9];
    let e = Raw::new(&sevenz(&[b.clone()])).await.try_open("x").await;
    assert!(e.err().unwrap().message().contains("Deflate64"));
    b.id = vec![0x7f, 0x0a];
    let e = Raw::new(&sevenz(&[b])).await.try_open("x").await;
    assert!(e.err().unwrap().message().contains("number 7f0a"));
}

#[tokio::test]
async fn detection() {
    let f = Formats::builtin();
    assert_eq!(f.detect(&fixture("solid.7z"), Some("x")), Some("sevenz"));
    assert_eq!(f.detect(b"", Some("X.7Z")), Some("sevenz"));
    assert_eq!(f.detect(b"7z", Some("x")), None);
}

// ------------------------------------------------- one pass per block

#[tokio::test]
async fn reading_a_solid_block_in_order_unpacks_it_once() {
    let members = many(200, 40_000);
    let total: u64 = members.iter().map(|(_, d)| d.len() as u64).sum();
    let raw = Raw::new(&solid(&members)).await;
    assert_eq!(raw.state.decoded_bytes(), 0, "listing unpacks nothing");
    for (name, data) in &members {
        assert!(&raw.read(name).await == data, "{name}");
    }
    assert_eq!(raw.state.decoded_bytes(), total);
    assert_eq!(raw.state.decoders_started(), 1);

    // Every tenth, and only the start of each: still one pass.
    let raw = Raw::new(&solid(&members)).await;
    for (name, data) in members.iter().step_by(10) {
        let mut buf = [0u8; 100];
        raw.open(name).await.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf[..], data[..100], "{name}");
    }
    assert!(raw.state.decoded_bytes() <= total);
    assert_eq!(raw.state.decoders_started(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_reads_of_a_block_get_their_own_bytes() {
    let members = Arc::new(many(48, 150_000));
    let total: u64 = members.iter().map(|(_, d)| d.len() as u64).sum();
    let raw = Arc::new(Raw::new(&solid(&members)).await);
    let next = Arc::new(AtomicU32::new(0));
    let tasks: Vec<_> = (0..4)
        .map(|_| {
            let (raw, members, next) = (raw.clone(), members.clone(), next.clone());
            tokio::spawn(async move {
                while let Some((name, data)) =
                    members.get(next.fetch_add(1, Ordering::Relaxed) as usize)
                {
                    assert!(&raw.read(name).await == data, "{name}");
                }
            })
        })
        .collect();
    for t in tasks {
        t.await.unwrap();
    }
    // Each reader's decoder may pass over the whole block, no more.
    let decoded = raw.state.decoded_bytes();
    assert!(decoded <= 4 * total, "{decoded} of {total}");
}

#[tokio::test]
async fn seeks_read_the_right_bytes_and_going_back_is_kept() {
    let members = many(6, 3 << 20);
    let raw = Raw::new(&solid(&members)).await;
    let (name, data) = &members[4];
    let mut r = raw.open(name).await;
    let mut at = |pos: usize| {
        let want = data[pos..(pos + 1000).min(data.len())].to_vec();
        (pos as u64, want)
    };
    let places = [2 << 20, 100, 3 << 19, (3 << 20) - 500, 0, 1 << 20].map(&mut at);
    for (pos, want) in &places {
        r.seek(std::io::SeekFrom::Start(*pos)).await.unwrap();
        let mut buf = vec![0; want.len()];
        r.read_exact(&mut buf).await.unwrap();
        assert!(&buf == want, "at {pos}");
    }
    drop(r);
    assert_eq!(raw.state.spill_files(), 1);
    // All of it is in the spill file now.
    let decoded = raw.state.decoded_bytes();
    assert!(&raw.read(name).await == data);
    assert_eq!(raw.state.decoded_bytes(), decoded);
}

/// The cache folder can be on a drive that says only at a close that it could not
/// keep what it took: nothing is read back from it then, and the file is right.
#[tokio::test]
async fn data_safety_what_the_cache_did_not_keep_is_read_from_the_archive() {
    let members = many(6, 3 << 20);
    for (name, kept) in [("lost-EIO", false), ("fine", true)] {
        let cache = format!("{}/{name}/mounts", duet_vfs::failpoint::LATE_ERRORS);
        let src = raw_source(&solid(&members), None);
        let raw = Raw::caching_in(src, SevenZFormat::default(), &cache).await;
        let (member, data) = &members[4];
        for _ in 0..3 {
            assert!(&raw.read(member).await == data, "{name}");
        }
        let decoded = raw.state.decoded_bytes();
        assert!(&raw.read(member).await == data, "{name}");
        assert_eq!(raw.state.decoded_bytes() > decoded, !kept, "{name}");
    }
}

#[tokio::test]
async fn stored_members_are_read_in_place_and_checked() {
    let data = pattern(500_000, 9);
    let mut bad = E::file("bad", pattern(5000, 3));
    bad.crc = Some(1);
    let raw = Raw::new(&sevenz(&[B::copy(vec![
        E::file("a", "first"),
        E::file("b", data.clone()),
        bad,
    ])]))
    .await;
    assert!(raw.read("b").await == data);
    let mut r = raw.open("b").await;
    r.seek(std::io::SeekFrom::Start(499_990)).await.unwrap();
    let mut tail = Vec::new();
    r.read_to_end(&mut tail).await.unwrap();
    assert_eq!(tail, data[499_990..]);
    assert!(raw.try_read("bad").await.is_err());
    assert_eq!(raw.state.decoders_started(), 0);
}

// ------------------------------------------------------------ damage

#[tokio::test]
async fn one_bad_checksum_does_not_lose_the_files_after_it() {
    let members = many(5, 300_000);
    let mut e: Vec<E> = members.iter().map(|(n, d)| E::file(n, d.clone())).collect();
    e[1].crc = Some(0xdead_beef);
    let raw = Raw::new(&sevenz(&[B::lzma2(e)])).await;
    let mut r = raw.open(&members[1].0).await;
    let mut got = Vec::new();
    let err = r.read_to_end(&mut got).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");
    assert!(got.len() < 300_000, "the last bytes are held back");
    // The same after seeking to the end, where nothing else was asked for.
    let mut r = raw.open(&members[1].0).await;
    r.seek(std::io::SeekFrom::End(-1)).await.unwrap();
    assert!(r.read_u8().await.is_err());
    let started = raw.state.decoders_started();
    for (i, (name, data)) in members.iter().enumerate() {
        let got = raw.try_read(name).await;
        assert_eq!(got.ok().as_ref() == Some(data), i != 1, "{i}");
    }
    assert_eq!(raw.state.decoders_started(), started + 1);
}

#[tokio::test]
async fn a_block_with_more_data_than_declared_is_damaged() {
    let mut b = B::lzma2(vec![E::file("a", "12345"), E::file("b", "6789")]);
    b.packed = lzma2(b"123456789 and more");
    let raw = Raw::new(&sevenz(&[b])).await;
    assert_eq!(raw.read("a").await, b"12345");
    let e = raw.try_read("b").await.unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
}

#[tokio::test]
async fn a_block_damaged_in_the_middle_is_not_unpacked_again_and_again() {
    let members = many(60, 100_000);
    let mut bytes = solid(&members);
    // Half of the packed stream.
    let at = bytes.len() / 2;
    bytes[at..at + 2000].fill(0xff);
    let raw = Raw::new(&bytes).await;
    let mut good = 0;
    for (name, data) in &members {
        match raw.try_read(name).await {
            Ok(d) => {
                assert!(&d == data, "{name}");
                good += 1;
            }
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}"),
        }
    }
    assert!((10..50).contains(&good), "{good}");
    assert!(raw.state.decoded_bytes() <= 6_000_000);
    // A read that starts after the damage costs nothing either.
    assert!(raw.state.decoders_started() <= 2);
}

#[tokio::test]
async fn damaged_and_truncated_archives_never_yield_wrong_bytes() {
    let want = expected();
    for name in ["solid.7z", "ppmd.7z", "bcj2.7z", "bzip2.7z", "copy.7z"] {
        let whole = fixture(name);
        let step = (whole.len() / 60).max(1);
        for at in (0..whole.len()).step_by(step) {
            let mut flipped = whole.clone();
            flipped[at] ^= 0x10;
            for bytes in [flipped, whole[..at].to_vec()] {
                let src = raw_source(&bytes, None);
                let Ok(index) = index(&src, ArchiveLimits::DEFAULT).await else {
                    continue;
                };
                let fmt = SevenZFormat::default();
                let state = fmt.mount_state(&src, &index).unwrap();
                for (path, data) in &want {
                    let p = UnixPathBuf::new(&format!("/{path}")).unwrap();
                    let Some(m) = index.lookup(&p, true).ok().and_then(|id| index.file(id)) else {
                        continue;
                    };
                    let Ok(mut r) = fmt.open_member(&src, &state, m).await else {
                        continue;
                    };
                    let mut v = Vec::new();
                    if r.read_to_end(&mut v).await.is_ok() {
                        assert!(&v == data, "{name}, byte {at}: {path}");
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------ hostile

#[tokio::test]
async fn hostile_names_are_left_out() {
    let names = ["../up", "/abs", "a/../../b", "C:/x", "a\\..\\..\\b", "ok"];
    let mut e: Vec<E> = names.iter().map(|n| E::file(n, "x")).collect();
    e.push(E::file("ok", "later"));
    e.push(E::link("out", "../../etc/passwd"));
    e.push(E::new("fifo", 0o010_644, ""));
    let mut anti = E::file("gone", "");
    anti.anti = true;
    e.push(anti);
    let raw = Raw::new(&sevenz(&[B::lzma2(e)])).await;
    let reasons: Vec<_> = raw.index.rejected().iter().map(|r| &r.reason).collect();
    assert_eq!(raw.index.rejected_total(), 7, "{reasons:?}");
    assert!(reasons.contains(&&RejectReason::Shadowed));
    assert!(reasons.contains(&&RejectReason::DeleteMarker));
    assert_eq!(raw.read("ok").await, b"later");
    let out = UnixPathBuf::new("/out").unwrap();
    assert!(raw.index.lookup(&out, true).is_err(), "leads nowhere");
    let fifo = UnixPathBuf::new("/fifo").unwrap();
    let id = raw.index.lookup(&fifo, false).unwrap();
    assert_eq!(raw.index.kind(id), EntryKind::Fifo);
}

#[tokio::test]
async fn hostile_headers_are_refused() {
    let ok = B::copy(vec![E::file("a", "12345"), E::file("b", "6789")]);

    // Sizes that do not add up, and data outside the file.
    let mut b = ok.clone();
    b.unpacked = Some(3);
    index_error(&sevenz(&[b])).await;
    let head = sevenz_support::header(std::slice::from_ref(&ok));
    let e = index_error(&container(b"12", &head)).await;
    assert!(e.message().contains("past its end"), "{e}");

    // A block that claims to grow a thousandfold and more.
    let mut b = B::lzma2(vec![E::file("a", "12345")]);
    b.unpacked = Some(1 << 38);
    let e = index_error(&sevenz(&[b])).await;
    assert!(e.message().contains("archive_max_ratio"), "{e}");

    // The same in the shade of enough other data.
    let mut b = B::lzma2(vec![E::file("a", "12345")]);
    b.unpacked = Some(100 << 20);
    let pad = B::copy(vec![E::file("pad", vec![1u8; 200_000])]);
    let e = index_error(&sevenz(&[b, pad])).await;
    assert!(e.message().contains("archive_max_ratio"), "{e}");

    // More members than allowed.
    let many = B::copy((0..50).map(|i| E::file(&format!("f{i}"), "x")).collect());
    let limits = ArchiveLimits {
        max_members: 49,
        ..ArchiveLimits::DEFAULT
    };
    let e = index(&raw_source(&sevenz(&[many]), None), limits).await;
    let e = e.map(|_| ()).unwrap_err();
    assert!(e.message().contains("more than 49 entries"), "{e}");

    // Counts nothing backs.
    for at in 1..head.len() {
        let mut h = head.clone();
        h.splice(at..at + 1, [0xff; 9]);
        let _ = index(
            &raw_source(&container(b"123456789", &h), None),
            ArchiveLimits::DEFAULT,
        )
        .await;
    }
}

#[tokio::test]
async fn an_archive_without_its_end_is_not_called_damaged() {
    let whole = fixture("solid.7z");
    let e = index_error(&whole[..whole.len() - 1]).await;
    assert!(e.message().contains("its end is missing"), "{e}");

    let mem = MemFs::new();
    mem.put("/t.7z.001", &whole[..5000]);
    let src = source(mem, "/t.7z.001", "sevenz");
    let e = index(&src, ArchiveLimits::DEFAULT).await;
    let e = e.map(|_| ()).unwrap_err();
    assert!(e.message().contains("split archive"), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_decoder_budget_bounds_how_many_there_are() {
    let blocks: Vec<B> = (0..12)
        .map(|i| {
            B::lzma2(vec![
                E::file(&format!("a{i}"), pattern(600_000, i)),
                E::file(&format!("b{i}"), pattern(1000, i + 100)),
            ])
        })
        .collect();
    let fmt = SevenZFormat {
        decoder_memory: 3 * MIN_CHARGE,
        ..SevenZFormat::default()
    };
    let raw = Arc::new(Raw::with(&sevenz(&blocks), fmt, None).await);
    let live = raw.state.live_decoders();
    let tasks: Vec<_> = (0..12)
        .map(|i| {
            let raw = raw.clone();
            tokio::spawn(async move {
                assert!(raw.read(&format!("a{i}")).await == pattern(600_000, i));
            })
        })
        .collect();
    for t in tasks {
        t.await.unwrap();
    }
    assert!(raw.state.decoder_memory().peak() <= 3 * MIN_CHARGE);
    assert!(live() <= 3, "{}", live());
    assert!(raw.state.idle_decoders() > 0);

    // They end with the mount.
    drop(Arc::into_inner(raw).unwrap());
    assert_eq!(live(), 0);
}

#[tokio::test]
async fn only_the_decoder_asked_for_is_ended() {
    let raw = Raw::new(&solid(&many(2, 1000))).await;
    raw.read(&many(2, 1000)[0].0).await;
    let used = raw.state.decoder_memory().used();
    assert_eq!((raw.state.idle_decoders(), used), (1, MIN_CHARGE));
    assert!(!raw.state.evict_one(&|_| false));
    assert_eq!(raw.state.idle_decoders(), 1);
    assert!(raw.state.evict_one(&|n| n == used));
    assert_eq!(raw.state.idle_decoders(), 0);
    assert_eq!(raw.state.decoder_memory().used(), 0);
}

#[tokio::test]
async fn links_beyond_the_budget_are_hidden() {
    // A zstd block counts 130 MiB: two of them are over it.
    let zstd = |n: &str| {
        let mut b = B::copy(vec![E::link(n, "x")]);
        b.packed = empty_frames(0, b"x");
        (b.id, b.props) = zstd_coder();
        b
    };
    let long = "y".repeat(5000);
    let raw = Raw::new(&sevenz(&[
        zstd("first"),
        zstd("second"),
        B::lzma2(vec![E::link("long", &long), E::link("good", "target")]),
    ]))
    .await;
    let rejected: Vec<_> = raw.index.rejected().iter().map(|r| &r.name[..]).collect();
    assert_eq!(rejected, ["second", "long"]);
}

#[tokio::test]
async fn a_cancelled_open_stops() {
    let mut src = raw_source(&fixture("solid.7z"), None);
    src.options.cancel = CancelToken::new();
    src.options.cancel.cancel();
    let e = index(&src, ArchiveLimits::DEFAULT).await;
    assert_eq!(e.map(|_| ()).unwrap_err().kind(), ErrorKind::Retryable);
}

#[tokio::test]
async fn a_dropped_read_leaves_the_mount_usable() {
    let members = many(8, 2 << 20);
    let raw = Raw::new(&solid(&members)).await;
    for _ in 0..5 {
        let mut r = raw.open(&members[7].0).await;
        let mut buf = [0u8; 10];
        // Polled once, so that the read is under way, then dropped.
        let read = r.read(&mut buf);
        tokio::pin!(read);
        assert!(pending(read.as_mut()).await);
    }
    for (name, data) in &members {
        assert!(&raw.read(name).await == data, "{name}");
    }
}

// ------------------------------------------------------------ passwords

#[tokio::test]
async fn encrypted_members_ask_for_the_password_when_read() {
    let w = put(&fixture("encrypted.7z"));
    let _tab = w.table.mount(root().mount(), "tab").await.unwrap();
    let a = below(&root(), "a.txt");
    assert_eq!(w.vfs.stat(&a, false).await.unwrap().size, 54_890);
    let t = w.vfs.content_traits(&a);
    assert!(t.confidential && t.checked_at_end);

    let e = w.vfs.open_read(&a).await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::NeedsPassword);
    let mount = e.path().unwrap().mount().clone();
    assert_eq!(&mount, root().mount(), "what to set the password for");

    let cache = PasswordCache::new();
    w.table.set_secret_source(Some(Arc::new(cache.clone())));
    drop(_tab);
    let _tab = w.table.mount(root().mount(), "tab").await.unwrap();
    cache.set(&mount, Secret::from_slice(b"wrong")).unwrap();
    let e = w.vfs.open_read(&a).await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::BadPassword);
    cache.set(&mount, Secret::from_slice(b"fixture")).unwrap();
    for (path, want) in expected() {
        assert!(read(&*w.vfs, path).await.unwrap() == want, "{path}");
    }
    cache.forget(&mount);
    let e = w.vfs.open_read(&a).await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::NeedsPassword, "not kept elsewhere");
}

/// BCJ2 with encryption: eight coders, four of them AES, all with one key.
#[tokio::test]
async fn the_longest_chain_7zip_makes_opens() {
    let bytes = fixture("bcj2_names.7z");
    let raw = encrypted_raw(&bytes, &counting("fixture")).await;
    for (path, want) in expected().into_iter().filter(|(p, _)| p.is_ascii()) {
        assert!(raw.read(path).await == want, "{path}");
    }
}

#[tokio::test]
async fn encrypted_names_need_the_password_to_mount() {
    let w = put(&fixture("names.7z"));
    let at = root();
    let mounting = || w.table.mount(at.mount(), "tab");
    let e = mounting().await.map(|_| ()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NeedsPassword);
    assert_eq!(e.path().unwrap().mount(), root().mount());

    let bad = cache("wrong");
    w.table.set_secret_source(Some(Arc::new(bad.clone())));
    let e = mounting().await.map(|_| ()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::BadPassword);
    assert_eq!(e.path().unwrap().mount(), root().mount());

    let good = cache("fixture");
    w.table.set_secret_source(Some(Arc::new(good.clone())));
    let tab = mounting().await.unwrap();
    for (path, want) in expected() {
        assert!(read(&*w.vfs, path).await.unwrap() == want, "{path}");
    }
    let empty = below(&root(), "empty");
    assert!(w.vfs.content_traits(&empty).confidential);
    drop(tab);
    assert_eq!(w.table.cached_index_bytes(), 0, "the names are not kept");
    good.clear();
    let e = mounting().await.map(|_| ()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NeedsPassword);
}

/// A table of contents behind AES and a method Duet has no decoder for:
/// that stands in the open, so no password is asked for.
#[tokio::test]
async fn an_unsupported_method_under_encrypted_names_is_not_a_wrong_password() {
    let mut b = aes("pw", vec![E::file("x", [0u8; 32])]);
    b.then = vec![(vec![4, 1, 8], Vec::new())];
    let secrets = counting("pw");
    let src = raw_source(&packed_header(&b, 32, None), Some(secrets.clone()));
    let e = index(&src, ArchiveLimits::DEFAULT).await;
    let e = e.map(|_| ()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
    assert!(e.message().to_lowercase().contains("deflate"), "{e}");
    assert_eq!(secrets.asked.load(Ordering::Relaxed), 0);
}

/// What a password makes of a table of contents that has no checksum may
/// look like anything, also like one Duet does not support.
#[tokio::test]
async fn noise_that_looks_unsupported_is_a_wrong_password() {
    // One file, whose times are "in an external stream".
    let table = [1u8, 5, 1, 0x14, 2, 1, 1, 0, 0];
    let b = aes("wrong", vec![E::file("x", table)]);
    for (crc, kind, rejected) in [
        (None, ErrorKind::BadPassword, 1),
        // With one, it is known to be right.
        (Some(crc32fast::hash(&table)), ErrorKind::Fatal, 0),
        (Some(1), ErrorKind::BadPassword, 1),
    ] {
        let secrets = counting("wrong");
        let bytes = packed_header(&b, table.len() as u64, crc);
        let src = raw_source(&bytes, Some(secrets.clone()));
        let e = index(&src, ArchiveLimits::DEFAULT).await;
        let e = e.map(|_| ()).unwrap_err();
        assert_eq!(e.kind(), kind, "{e}");
        assert_eq!(e.message().contains("support"), kind == ErrorKind::Fatal);
        assert_eq!(secrets.rejected.load(Ordering::Relaxed), rejected);
        let again = index(&src, ArchiveLimits::DEFAULT).await;
        let again = again.map(|_| ()).unwrap_err().kind();
        assert_eq!(again == ErrorKind::NeedsPassword, rejected == 1);
    }
}

#[tokio::test]
async fn a_packed_table_opens_with_and_without_a_checksum() {
    let table = sevenz_support::header(&[B::copy(vec![E::file("a", "12345")])]);
    for crc in [None, Some(crc32fast::hash(&table))] {
        // The member's data does not matter: it is where the table is.
        let b = aes("pw", vec![E::file("x", table.clone())]);
        let bytes = packed_header(&b, table.len() as u64, crc);
        let src = raw_source(&bytes, Some(counting("pw")));
        let i = index(&src, ArchiveLimits::DEFAULT).await.unwrap();
        assert!(i.lookup(&UnixPathBuf::new("/a").unwrap(), true).is_ok());
        assert!(i.is_confidential());
    }
    // One whose place the writer never noted.
    let mut bytes = sevenz(&[B::copy(vec![E::file("a", "12345")])]);
    bytes[8..32].fill(0);
    assert_eq!(Raw::new(&bytes).await.read("a").await, b"12345");
    let mut bytes = fixture("solid.7z");
    bytes[8..32].fill(0);
    assert!(Raw::new(&bytes).await.read("a.txt").await == expected()[0].1);
}

/// The parser goes over all files for each property, and cannot be stopped.
#[tokio::test]
async fn a_large_table_that_repeats_itself_is_refused() {
    let names = |i| E::file(&format!("{i:05}{}", "n".repeat(60)), "");
    let table = sevenz_support::header(&[B::copy((0..10_000).map(names).collect())]);
    assert!(table.len() > 1 << 20);
    let raw = Raw::new(&container(b"", &table)).await;
    assert_eq!(raw.index.member_count(), 10_000);
    // Times, for none of the files, twice.
    let mut times = vec![0x14, 0xff];
    times.extend((2 + 10_000u64 / 8).to_le_bytes());
    times.resize(times.len() + 2 + 10_000 / 8, 0);
    let table = [&table[..table.len() - 2], &times, &times, &[0, 0]].concat();
    let e = index_error(&container(b"", &table)).await;
    assert!(e.message().contains("damaged"), "{e}");
}

fn deltas(n: usize) -> Vec<Coder> {
    vec![(DELTA.to_vec(), vec![0]); n]
}

#[tokio::test]
async fn long_chains_of_methods_are_refused() {
    // Eight is what 7-Zip itself gets to.
    let mut b = B::lzma2(vec![E::file("a", "12345"), E::link("l", "a")]);
    b.then = deltas(MAX_CODERS - 1);
    let raw = Raw::new(&sevenz(std::slice::from_ref(&b))).await;
    assert_eq!(raw.state.decoders_started(), 0);
    // (The file's own data was not made for those filters.)
    assert!(raw.try_read("a").await.is_err());
    assert_eq!(raw.state.decoders_started(), 1);

    b.then = deltas(MAX_CODERS);
    let raw = Raw::new(&sevenz(std::slice::from_ref(&b))).await;
    assert_eq!(raw.index.rejected_total(), 1, "the link");
    let e = raw.try_open("a").await.err().unwrap();
    assert!(e.message().contains("9 methods in a row"), "{e}");

    let e = index_error(&packed_header(&b, 100, None)).await;
    assert!(e.message().contains("9 methods in a row"), "{e}");
}

const ZSTD: &[u8] = &[4, 0xf7, 0x11, 1];
const BZIP2: &[u8] = &[4, 2, 2];

fn zstd_coder() -> Coder {
    (ZSTD.to_vec(), vec![1, 5, 1, 0, 0])
}

/// `n` zstd frames with nothing in them, then `data`.
fn empty_frames(n: usize, data: &[u8]) -> Vec<u8> {
    let mut all = zstd::encode_all(&b""[..], 1).unwrap().repeat(n);
    all.extend(zstd::encode_all(data, 1).unwrap());
    all
}

/// LZMA2 at its worst: four bytes for one.
fn one_byte_chunks(data: &[u8]) -> Vec<u8> {
    let mut all: Vec<u8> = data.iter().flat_map(|&b| [2, 0, 0, b]).collect();
    // The first one resets the dictionary.
    all[0] = 1;
    all.push(0);
    all
}

/// A decoder in the middle of a chain cannot be stopped from outside, so
/// none that may take in much for little is fed by another.
#[tokio::test]
async fn data_compressed_twice_is_refused() {
    let entries = || vec![E::file("a", "12345"), E::link("l", "a")];
    let lzma2_coder = || {
        let b = B::lzma2(Vec::new());
        (b.id, b.props)
    };
    let named = |id: &[u8], props: &[u8]| (id.to_vec(), props.to_vec());
    let filter = || deltas(1).remove(0);
    let chain = |packed: Vec<u8>, coders: Vec<Coder>| {
        let mut b = B::copy(entries());
        b.packed = packed;
        ((b.id, b.props), b.then) = (coders[0].clone(), coders[1..].to_vec());
        b
    };
    // LZMA2, LZMA2, zstd: some MiB of nothing from a few hundred bytes.
    let nothing = lzma2(&lzma2(&empty_frames(300_000, b"12345a")));
    let mut all = vec![(
        chain(nothing, vec![lzma2_coder(), lzma2_coder(), zstd_coder()]),
        "zstd and then with LZMA2",
    )];
    // LZMA2 six times: 4 KiB of padding is 16 MiB on the way.
    let mut tower = one_byte_chunks(&[&b"12345a"[..], &[0; 4096]].concat());
    (0..3).for_each(|_| tower = one_byte_chunks(&tower));
    let tower = lzma2(&lzma2(&tower));
    let mut tower = chain(tower, vec![lzma2_coder(); 6]);
    // A large size, and enough data for the limit on the ratio to let it by.
    tower.entries.push(E::file("padding", vec![0; 64 << 20]));
    tower.packed.resize(100_000, 0);
    all.push((tower, "LZMA2 and then with LZMA2"));
    // Any two, with or without something in between.
    let lzma = named(&[3, 1, 1], &[0x5d, 0, 0, 1, 0]);
    let ppmd = named(&[3, 4, 1], &[6, 0, 0, 1, 0]);
    let bzip2 = named(BZIP2, &[]);
    for (first, second, names) in [
        (&lzma, &ppmd, "LZMA and then with PPMd"),
        (&ppmd, &bzip2, "PPMd and then with BZip2"),
        (&bzip2, &lzma, "BZip2 and then with LZMA"),
    ] {
        for coders in [
            vec![second.clone(), first.clone()],
            vec![second.clone(), filter(), filter(), first.clone()],
        ] {
            all.push((chain(vec![0; 100], coders), names));
        }
    }
    for (b, names) in all {
        let raw = Raw::new(&sevenz(std::slice::from_ref(&b))).await;
        assert_eq!(raw.index.rejected_total(), 1, "the link");
        let e = raw.try_open("a").await.err().unwrap();
        assert!(e.message().contains(names), "{e}");
        assert_eq!(raw.state.decoders_started(), 0);
        // As a table of contents, whatever size it claims.
        for size in [100, 1 << 30] {
            let e = index_error(&packed_header(&b, size, None)).await;
            assert!(e.message().contains(names), "{e}");
        }
    }

    // The other way round it is an ordinary filter.
    let data = pattern(100_000, 3);
    let mut last = 0u8;
    let deltas_of: Vec<u8> = data
        .iter()
        .map(|&x| x.wrapping_sub(std::mem::replace(&mut last, x)))
        .collect();
    let mut b = B::copy(vec![E::file("a", data.clone())]);
    (b.id, b.props) = zstd_coder();
    b.packed = empty_frames(3, &deltas_of);
    b.then = deltas(1);
    let raw = Raw::new(&sevenz(&[b])).await;
    assert!(raw.read("a").await == data);
}

/// A decoder can be given any amount of nothing by the file itself too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_read_stops_though_nothing_is_unpacked() {
    let mut b = B::copy(vec![E::file("a", "data")]);
    (b.id, b.props) = zstd_coder();
    // Some 90 MiB.
    b.packed = empty_frames(10_000_000, b"data");
    let bytes = sevenz(&[b]);
    let mem = MemFs::new();
    mem.put("/t.7z", &bytes);
    let live = Arc::new(Mutex::new(Live {
        bytes,
        fault: None,
        stall: None,
        given: 0,
    }));
    let mut src = source(mem.clone(), "/t.7z", "sevenz");
    src.fs = Arc::new(LiveFs {
        inner: mem,
        live: live.clone(),
    });
    let raw = Raw::of(src, SevenZFormat::default()).await;
    live.lock().unwrap().given = 0;
    let given = || live.lock().unwrap().given;
    let memory = raw.state.decoder_memory();
    let mut r = raw.open("a").await;
    {
        let mut buf = [0u8; 4];
        let read = r.read(&mut buf);
        tokio::pin!(read);
        while given() < 2 << 20 {
            assert!(pending(read.as_mut()).await, "it was to take longer");
            tokio::task::yield_now().await;
        }
    }
    assert!(memory.used() > 0);
    drop(r);
    let (at, begun) = (given(), std::time::Instant::now());
    while memory.used() > 0 {
        assert!(begun.elapsed() < std::time::Duration::from_secs(20));
        tokio::task::yield_now().await;
    }
    println!("given back after {:?}", begun.elapsed());
    // Eight reads of 128 KiB, and what was under way.
    assert!(given() - at <= 10 << 17, "{} more bytes", given() - at);
    assert_eq!(raw.state.decoded_bytes(), 0);
}

#[tokio::test]
async fn one_key_per_block() {
    let secrets = counting("pw");
    let one = aes("pw", vec![E::file("a", "0123456789abcdef")]);
    for (props, ok) in [
        (one.props.clone(), true),
        // Another work factor; another salt.
        (vec![one.props[0] ^ 1], false),
        (vec![one.props[0] | 0x80, one.props[1], 7], false),
    ] {
        let mut b = one.clone();
        let mut p = one.props.clone();
        p.splice(..props.len().min(2), props.iter().take(2).copied());
        if props.len() == 3 {
            p.insert(2, props[2]);
        }
        b.then = vec![(AES.to_vec(), p)];
        let raw = encrypted_raw(&sevenz(&[b.clone()]), &secrets).await;
        let e = raw.try_open("a").await.err().unwrap();
        let several = e.message().contains("several keys");
        assert_eq!(several, !ok, "{e}");
        // Only then is the password asked for, and does not fit.
        assert_eq!(e.kind() == ErrorKind::BadPassword, ok, "{e}");
        let e = index_error(&packed_header(&b, 16, None)).await;
        assert_eq!(e.kind() == ErrorKind::NeedsPassword, ok, "{e}");
    }
}

#[tokio::test]
async fn an_encrypted_file_without_a_checksum_needs_a_proven_password() {
    let mut loose = E::file("loose", "no checksum here");
    loose.unchecked = true;
    // Alone: nothing can prove a password.
    let secrets = counting("pw");
    let raw = encrypted_raw(&sevenz(&[aes("pw", vec![loose.clone()])]), &secrets).await;
    let e = raw.try_open("loose").await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::Fatal);
    assert!(e.message().contains("no checksum"), "{e}");
    assert_eq!(secrets.asked.load(Ordering::Relaxed), 0);

    // With another in its block; the first block has another password.
    let blocks = [
        aes("other", vec![E::file("first", "an unrelated file")]),
        aes("pw", vec![E::file("sum", "with a checksum!"), loose]),
    ];
    let raw = encrypted_raw(&sevenz(&blocks), &secrets).await;
    assert_eq!(raw.read("loose").await, b"no checksum here");
    let secrets = counting("other");
    let raw = encrypted_raw(&sevenz(&blocks), &secrets).await;
    assert_eq!(raw.read("first").await, b"an unrelated file");
    // Known to be good, but not here.
    let e = raw.try_open("loose").await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::BadPassword);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_archive_does_not_block_an_ordinary_one() {
    // A model of 700 MiB (never touched by so little data): two of them
    // are more than all archives together may have.
    let ppmd = || {
        let mut b = B::copy(vec![E::file("a", pattern(600_000, 1))]);
        let mut w = sevenz_rust2::ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
        w.set_content_methods(vec![sevenz_rust2::EncoderMethod::PPMD.into()]);
        let e = sevenz_rust2::ArchiveEntry::new_file("x");
        w.push_archive_entry(e, Some(std::io::Cursor::new(b.packed)))
            .unwrap();
        let bytes = w.finish().unwrap().into_inner();
        let mut from = std::io::Cursor::new(&bytes);
        let a = sevenz_rust2::Archive::read(&mut from, &sevenz_rust2::Password::empty()).unwrap();
        b.packed = bytes[32..][..a.pack_sizes()[0] as usize].to_vec();
        b.id = vec![3, 4, 1];
        b.props = a.blocks[0].coders[0].properties().to_vec();
        b.props[1..5].copy_from_slice(&(700u32 << 20).to_le_bytes());
        sevenz(&[b])
    };
    let bytes = ppmd();
    let (one, two) = (Raw::new(&bytes).await, Raw::new(&bytes).await);
    let mut first = one.open("a").await;
    first.read_u8().await.unwrap();
    let second = two.read("a");
    tokio::pin!(second);
    assert!(pending(second.as_mut()).await);
    let small = Raw::new(&fixture("solid.7z")).await;
    assert!(small.read("a.txt").await == expected()[0].1);
    assert!(pending(second.as_mut()).await, "it waits");
    // Its mount gone, the memory is there again.
    drop(first);
    drop(one);
    assert!(second.await == pattern(600_000, 1));
}

/// Whatever a password protects stays off the disk, also where the block
/// itself is not encrypted.
#[tokio::test]
async fn nothing_confidential_is_spilled() {
    let secret = vec![("secret".to_string(), pattern(5000, 1))];
    let open = vec![("open".to_string(), pattern(300_000, 2))];
    let blocks = [("pw", secret), ("", open.clone())];
    // (names encrypted, inside an encrypted archive) -> files kept
    for (names, inside, kept) in [(false, false, 1), (true, false, 0), (false, true, 0)] {
        let bytes = encrypted(&blocks, names);
        let mut raw = encrypted_raw(&bytes, &counting("pw")).await;
        assert_eq!(raw.index.is_confidential(), names);
        raw.src.confidential = inside;
        let mut r = raw.open("open").await;
        for at in [200_000, 0] {
            let mut buf = [0u8; 1000];
            r.seek(std::io::SeekFrom::Start(at)).await.unwrap();
            r.read_exact(&mut buf).await.unwrap();
            assert_eq!(buf[..], open[0].1[at as usize..][..1000]);
        }
        drop(r);
        for _ in 0..2 {
            assert!(raw.read("open").await == open[0].1);
        }
        assert_eq!(raw.state.spill_files(), kept, "{names} {inside}");
    }
}

/// The same through the mount table, for a plain 7z in an encrypted one.
#[tokio::test]
async fn a_plain_archive_in_an_encrypted_one_spills_no_member() {
    let members = many(2, 300_000);
    let inner = vec![("in.7z".to_string(), solid(&members))];
    for (password, spills) in [("", true), ("pw", false)] {
        let w = put(&encrypted(&[(password, inner.clone())], false));
        w.table.set_secret_source(Some(Arc::new(cache("pw"))));
        let deep = nested("sevenz", below(&root(), "in.7z"));
        let _tab = w.table.mount(deep.mount(), "tab").await.unwrap();
        let before = w.table.spill_bytes();
        let file = below(&deep, "d/f001");
        for _ in 0..2 {
            let mut v = Vec::new();
            let mut r = w.vfs.open_read(&file).await.unwrap();
            r.read_to_end(&mut v).await.unwrap();
            assert!(v == members[1].1);
        }
        assert_eq!(w.table.spill_bytes() > before, spills, "{password:?}");
    }
}

/// Without a spill file, a step back costs a pass over the block. Small
/// ones share it.
#[tokio::test]
async fn stepping_back_in_an_encrypted_file_shares_its_passes() {
    let size = 3u64 << 20;
    let data = pattern(size as usize, 7);
    let bytes = encrypted(&[("pw", vec![("f".to_string(), data.clone())])], false);
    let raw = encrypted_raw(&bytes, &counting("pw")).await;
    // Bytes unpacked, in passes, for reading backwards down to `to`.
    let walk = async |step: u64, to: u64| {
        let mut r = raw.open("f").await;
        let before = raw.state.decoded_bytes();
        let mut end = size;
        while end > to {
            let at = end.saturating_sub(step);
            let mut buf = vec![0u8; (end - at) as usize];
            r.seek(std::io::SeekFrom::Start(at)).await.unwrap();
            r.read_exact(&mut buf).await.unwrap();
            assert!(buf == data[at as usize..end as usize], "at {at}");
            end = at;
        }
        (raw.state.decoded_bytes() - before) as f64 / size as f64
    };
    let passes = walk(4096, size - 8 * 4096).await;
    assert!(passes <= 2.0, "{passes}");
    // All the way, in steps that fit no buffer evenly.
    let passes = walk(100_003, 0).await;
    assert!(passes <= 5.0, "{passes}");
    assert_eq!(raw.state.spill_files(), 0);
}

/// Counts how often it is asked and what is rejected.
struct Counting {
    cache: PasswordCache,
    asked: AtomicU32,
    rejected: AtomicU32,
}

#[async_trait]
impl SecretSource for Counting {
    async fn secret(&self, mount: &MountId, attempt: u32) -> Option<Secret> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        self.cache.secret(mount, attempt).await
    }

    fn reject(&self, mount: &MountId, serial: u64) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
        self.cache.reject(mount, serial);
    }
}

fn counting(password: &str) -> Arc<Counting> {
    Arc::new(Counting {
        cache: cache(password),
        asked: AtomicU32::new(0),
        rejected: AtomicU32::new(0),
    })
}

async fn encrypted_raw(bytes: &[u8], secrets: &Arc<Counting>) -> Raw {
    Raw::with(bytes, SevenZFormat::default(), Some(secrets.clone())).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_password_is_tried_once_and_its_work_is_not_lost() {
    let members = many(20, 100_000);
    let bytes = encrypted(&[("p\u{e4}ss", members.clone())], false);
    let secrets = counting("p\u{e4}ss");
    let raw = encrypted_raw(&bytes, &secrets).await;
    assert_eq!(secrets.asked.load(Ordering::Relaxed), 0, "not for listing");
    assert_eq!(raw.state.decoders_started(), 0);
    // Opened together: one trial.
    let (a, b, c) = tokio::join!(raw.open("d/f000"), raw.open("d/f001"), raw.open("d/f002"));
    assert_eq!(raw.state.decoders_started(), 1);
    assert_eq!(raw.state.decoded_bytes(), 100_000);
    drop((a, b, c));
    for (name, data) in &members {
        assert!(&raw.read(name).await == data, "{name}");
    }
    // The first file twice: for the trial, and to be read.
    assert!(raw.state.decoded_bytes() <= 2_000_000 + 100_000);
    assert!(raw.read("d/f003").await == members[3].1);
    assert!(raw.read("d/f003").await == members[3].1);
    assert_eq!(raw.state.spill_files(), 0, "nothing decrypted is kept");
    assert_eq!(secrets.rejected.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_wrong_password_that_cannot_be_tried_is_found_at_the_end() {
    // The only file is over the trial's limit.
    let big = vec![("big".to_string(), pattern(17 << 20, 5))];
    let bytes = encrypted(&[("right", big.clone())], false);
    let secrets = counting("wrong");
    let raw = encrypted_raw(&bytes, &secrets).await;
    let e = raw.try_read("big").await.unwrap_err();
    assert!(WrongPasswordOrDamaged::is(&e), "{e}");
    assert_eq!(secrets.rejected.load(Ordering::Relaxed), 1);
    let e = raw.try_open("big").await.err().unwrap();
    assert_eq!(e.kind(), ErrorKind::NeedsPassword, "it was dropped");
    let mount = root().mount().clone();
    secrets
        .cache
        .set(&mount, Secret::from_slice(b"right"))
        .unwrap();
    // A decoder left behind by the right password is not another's.
    let mut r = raw.open("big").await;
    r.read_u8().await.unwrap();
    drop(r);
    assert_eq!(raw.state.idle_decoders(), 1);
    secrets
        .cache
        .set(&mount, Secret::from_slice(b"wrong"))
        .unwrap();
    let mut r = raw.open("big").await;
    r.seek(std::io::SeekFrom::Start(1 << 20)).await.unwrap();
    let mut buf = [0u8; 100];
    let got = r.read_exact(&mut buf).await.map(|_| &buf[..]);
    assert!(got.ok() != Some(&big[0].1[1 << 20..][..100]));
    drop(r);
    secrets
        .cache
        .set(&mount, Secret::from_slice(b"right"))
        .unwrap();
    assert!(raw.read("big").await == big[0].1);
}

#[tokio::test]
async fn damage_under_a_proven_password_keeps_the_password() {
    let members = many(4, 200_000);
    let mut bytes = encrypted(&[("pw", members.clone())], false);
    let at = bytes.len() / 2;
    bytes[at] ^= 1;
    let secrets = counting("pw");
    let raw = encrypted_raw(&bytes, &secrets).await;
    assert!(raw.read("d/f000").await == members[0].1);
    let e = raw.try_read("d/f003").await.unwrap_err();
    assert!(!WrongPasswordOrDamaged::is(&e), "{e}");
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(secrets.rejected.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn blocks_with_different_passwords_each_take_their_own() {
    let one = vec![("one".to_string(), pattern(5000, 1))];
    let two = vec![("two".to_string(), pattern(9000, 2))];
    let bytes = encrypted(&[("first", one.clone()), ("second", two.clone())], false);
    let mount = root().mount().clone();
    let secrets = counting("second");
    let raw = encrypted_raw(&bytes, &secrets).await;
    assert!(raw.read("two").await == two[0].1);
    let e = raw.try_read("one").await.unwrap_err();
    assert!(WrongPasswordOrDamaged::is(&e), "{e}");
    secrets
        .cache
        .set(&mount, Secret::from_slice(b"first"))
        .unwrap();
    assert!(raw.read("one").await == one[0].1);
}

#[tokio::test]
async fn a_password_trial_ends_with_its_caller() {
    let members = vec![("f".to_string(), pattern(12 << 20, 5))];
    let bytes = encrypted(&[("pw", members)], false);
    let secrets = counting("pw");
    let raw = encrypted_raw(&bytes, &secrets).await;
    let live = raw.state.live_decoders();
    {
        let open = raw.try_open("f");
        tokio::pin!(open);
        // Until the trial's decoder is running, past making its key.
        while raw.state.decoded_bytes() == 0 {
            assert!(pending(open.as_mut()).await);
            tokio::task::yield_now().await;
        }
    }
    // Nobody waits any more. The decoder stops where it is and goes to the
    // pool; at the end of its block it would have ended.
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while raw.state.idle_decoders() == 0 && live() != 0 {
        assert!(std::time::Instant::now() < limit, "still running");
        tokio::task::yield_now().await;
    }
    assert_eq!(raw.state.idle_decoders(), 1);
    assert!(raw.state.decoded_bytes() < 12 << 20);
}

/// The longest password with the highest work factor takes many seconds.
/// Neither whoever stops waiting nor the end of the runtime waits for it.
#[test]
fn nobody_waits_for_a_dear_key() {
    use sevenz_rust2::encoder_options::AesEncoderOptions;
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, Password, SourceReader};
    use std::time::{Duration, Instant};
    let archive = |names: bool| {
        let mut w = ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
        let mut aes = AesEncoderOptions::new(Password::new("right"));
        aes.num_cycles_power = 24;
        w.set_content_methods(vec![aes.into()]);
        w.set_encrypt_header(names);
        let data = SourceReader::new(std::io::Cursor::new(pattern(5000, 1)));
        w.push_archive_entries(vec![ArchiveEntry::new_file("f")], vec![data])
            .unwrap();
        w.finish().unwrap().into_inner()
    };
    let long = "w".repeat(duet_archive::sevenz::LONGEST_PASSWORD);
    for names in [true, false] {
        let bytes = archive(names);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let start = runtime.block_on(async {
            let wait = Duration::from_millis(300);
            if names {
                let w = put(&bytes);
                w.table.set_secret_source(Some(Arc::new(cache(&long))));
                let at = root();
                let mount = w.table.mount(at.mount(), "tab");
                assert!(tokio::time::timeout(wait, mount).await.is_err());
            } else {
                let raw = encrypted_raw(&bytes, &counting(&long)).await;
                let open = raw.try_open("f");
                assert!(tokio::time::timeout(wait, open).await.is_err());
                assert_eq!(raw.state.decoders_started(), 1);
                let held = raw.state.decoder_memory().peak();
                assert_eq!(held, 0, "memory held while the key is made");
            }
            Instant::now()
        });
        drop(runtime);
        let waited = start.elapsed();
        assert!(waited < Duration::from_secs(2), "{names}: {waited:?}");
    }
}

#[tokio::test]
async fn a_container_that_goes_away_costs_no_password() {
    let members = many(3, 400_000);
    let bytes = encrypted(&[("pw", members.clone())], false);
    let w = World::plain();
    let file = w.dir.path().join("t.7z");
    std::fs::write(&file, &bytes).unwrap();
    let container = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
    let root = nested("sevenz", container);
    let cache = PasswordCache::new();
    cache.set(root.mount(), Secret::from_slice(b"pw")).unwrap();
    w.table.set_secret_source(Some(Arc::new(cache.clone())));
    let _tab = w
        .table
        .mount_with(root.mount(), "tab", MountOptions::default())
        .await
        .unwrap();
    let first = below(&root, "d/f000");
    let mut v = Vec::new();
    let mut r = w.vfs.open_read(&first).await.unwrap();
    r.read_to_end(&mut v).await.unwrap();
    assert!(v == members[0].1);
    std::fs::write(&file, vec![0u8; bytes.len() + 1]).unwrap();
    let second = below(&root, "d/f001");
    let e = match w.vfs.open_read(&second).await {
        Err(e) => e,
        Ok(mut r) => {
            let e = r.read_to_end(&mut Vec::new()).await.unwrap_err();
            Box::new(VfsError::from_io(e))
        }
    };
    assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
    assert!(cache.contains(root.mount()));
}

#[tokio::test]
async fn an_error_of_the_drive_is_neither_damage_nor_a_wrong_password() {
    let members = many(3, 400_000);
    let bytes = encrypted(&[("pw", members.clone())], false);
    // Gone (an error), or shorter than it was (an early end).
    for kind in [Some(std::io::ErrorKind::TimedOut), None] {
        let w = put(&bytes);
        let live = Arc::new(Mutex::new(Live {
            bytes: bytes.clone(),
            fault: None,
            stall: None,
            given: 0,
        }));
        w.table.register_root(
            sftp_root(),
            Arc::new(LiveFs {
                inner: w.remote.clone(),
                live: live.clone(),
            }),
        );
        let cache = cache("pw");
        w.table.set_secret_source(Some(Arc::new(cache.clone())));
        let _tab = w.table.mount(root().mount(), "tab").await.unwrap();
        live.lock().unwrap().fault = Some((100_000, kind));
        let e = match w.vfs.open_read(&below(&root(), "d/f001")).await {
            Err(e) => e,
            Ok(mut r) => {
                let e = r.read_to_end(&mut Vec::new()).await.unwrap_err();
                assert!(!WrongPasswordOrDamaged::is(&e), "{e}");
                Box::new(VfsError::from_io(e))
            }
        };
        assert_ne!(e.kind(), ErrorKind::BadPassword, "{e}");
        assert!(cache.contains(root().mount()), "{kind:?}");
        live.lock().unwrap().fault = None;
        assert!(read(&*w.vfs, "d/f001").await.unwrap() == members[1].1);
    }
}

#[tokio::test]
async fn no_decoder_outlives_its_mount() {
    let members = many(2, 300_000);
    let bytes = solid(&members);
    for _ in 0..100 {
        let raw = Raw::new(&bytes).await;
        let live = raw.state.live_decoders();
        let mut r = raw.open("d/f000").await;
        r.read_u8().await.unwrap();
        assert_eq!(live(), 1);
        drop(r);
        drop(raw);
        assert_eq!(live(), 0);
    }
}
