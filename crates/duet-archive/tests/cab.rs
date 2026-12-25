// SPDX-License-Identifier: MIT
//! T-6.1.6: cabinets: the read-only conformance suite for every method, a
//! cross-check of the fixtures with cabextract and bsdtar (skipped, with a
//! message, where they are not installed), and hostile ones.

mod cab_util;
mod common;
mod tar_util;

use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use cab_util::*;
use common::*;
use duet_archive::cab::CabFormat;
use duet_archive::tar::{TarData, TarState};
use duet_archive::{ArchiveFormat, ArchiveIndex, ArchiveLimits, ArchiveProvider, Formats};
use duet_types::{Caps, ErrorKind, UnixPathBuf, VPath};
use duet_vfs::TypedProvider;
use duet_vfs::conformance::{Features, Mounted, ReadOnlyBackend, Tree, TreeEntry};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{MountSource, ScratchSpace};
use tar_util::pattern;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

// ------------------------------------------------------------ conformance

struct CabBackend(Method, bool);

#[async_trait]
impl ReadOnlyBackend for CabBackend {
    fn features(&self) -> Features {
        Features {
            symlinks: false,
            explicit_dirs: false,
            expected_caps: Caps::RANDOM_READ | Caps::CHEAP_STAT,
        }
    }

    async fn build(&self, tree: &Tree) -> Mounted {
        let files = tree.entries.iter().filter_map(|e| match e {
            TreeEntry::File { contents, .. } => {
                let name = e.path().replace('/', "\\");
                Some((name.into_bytes(), contents.to_vec()))
            }
            _ => None,
        });
        let folder = Fo {
            method: self.0,
            files: files.collect(),
        };
        let mem = match self.1 {
            true => {
                MemFs::new().with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK)
            }
            false => MemFs::new(),
        };
        let world = World::new(mem, ArchiveLimits::DEFAULT);
        world.remote.put("/t.cab", &cab(&[folder], self.1));
        let root = nested("cab", vp("sftp://host/t.cab"));
        let fs = world.vfs.clone();
        let keep = keep(world, &root).await;
        Mounted {
            fs,
            root,
            keep: Box::new(keep),
        }
    }
}

mod stored {
    use super::*;
    duet_vfs::read_only_conformance!(CabBackend(Method::Stored, false));
}
mod mszip {
    use super::*;
    duet_vfs::read_only_conformance!(CabBackend(Method::MsZip, true));
}
mod lzx {
    use super::*;
    duet_vfs::read_only_conformance!(CabBackend(Method::Lzx(16), false));
}

// ------------------------------------------------------------ helpers

type Index = ArchiveIndex<TarData>;

fn raw_source(bytes: &[u8]) -> MountSource {
    let mem = MemFs::new();
    mem.put("/t.cab", bytes);
    source(mem, "/t.cab", "cab")
}

async fn parse_with(bytes: &[u8], limits: ArchiveLimits) -> duet_types::Result<Arc<Index>> {
    let p = ArchiveProvider::new(CabFormat::default(), limits);
    TypedProvider::open_index(&p, &raw_source(bytes)).await
}

async fn parse(bytes: &[u8]) -> Arc<Index> {
    parse_with(bytes, ArchiveLimits::DEFAULT)
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

async fn fatal(bytes: &[u8], needle: &str) {
    let r = parse_with(bytes, ArchiveLimits::DEFAULT).await;
    let e = r.map(|_| ()).expect_err("should be refused");
    assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
    assert!(e.to_string().contains(needle), "{needle}: {e}");
}

/// Reads `path` of the cabinet `bytes`, on its own.
async fn read(bytes: &[u8], path: &str) -> Result<Vec<u8>, String> {
    let i = parse(bytes).await;
    read_with(&i, bytes, &TarState::default(), path).await
}

async fn read_with(
    i: &Index,
    bytes: &[u8],
    state: &TarState,
    path: &str,
) -> Result<Vec<u8>, String> {
    let id = i.lookup(&UnixPathBuf::new(&format!("/{path}")).unwrap(), true);
    let file = i.file(id.unwrap()).unwrap();
    let (format, src) = (CabFormat::default(), raw_source(bytes));
    let r = format.open_member(&src, state, file).await;
    let mut v = Vec::new();
    let mut r = r.map_err(|e| e.to_string())?;
    r.read_to_end(&mut v).await.map_err(|e| e.to_string())?;
    Ok(v)
}

const METHODS: [Method; 5] = [
    Method::Stored,
    Method::MsZip,
    Method::Lzx(15),
    Method::Lzx(17),
    Method::Lzx(21),
];

/// Text that repeats itself near and far, within blocks and across them.
fn text(len: usize) -> Vec<u8> {
    let lines = (0..).flat_map(|i: u32| {
        format!("line {i}: {} {}\n", i % 7, i.wrapping_mul(2_654_435_761)).into_bytes()
    });
    lines.take(len).collect()
}

/// With what looks like calls, near and far, for LZX to translate.
fn calls(len: usize) -> Vec<u8> {
    let calls = (0..).flat_map(|i: i32| {
        let to = i.wrapping_mul(0x01f3_5a7d) >> (i % 24);
        [&[0x55, i as u8, 0xe8][..], &to.to_le_bytes()].concat()
    });
    calls.take(len).collect()
}

fn members() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("readme.txt", text(5000)),
        ("dir\\long.txt", text(200_000)),
        ("dir\\empty", Vec::new()),
        ("dir\\zeros", vec![0; 70_000]),
        ("noise.bin", pattern(90_001, 4)),
        ("program", calls(100_001)),
    ]
}

fn borrowed<'a>(m: &'a [(&'static str, Vec<u8>)]) -> Vec<(&'a str, &'a [u8])> {
    m.iter().map(|(n, d)| (*n, d.as_slice())).collect()
}

// ------------------------------------------------------------ well-formed

#[tokio::test]
async fn every_method_unpacks_across_its_blocks() {
    let m = members();
    for reserved in [false, true] {
        let folders = METHODS.map(|method| {
            let mut f = Fo::new(method, &borrowed(&m));
            for (name, _) in &mut f.files {
                *name = [format!("{method:?}\\").as_bytes(), name].concat();
            }
            f
        });
        let bytes = cab(&folders, reserved);
        let i = parse(&bytes).await;
        assert_eq!(i.rejected_total(), 0);
        for method in METHODS {
            for (name, data) in &m {
                let path = format!("{method:?}/{}", name.replace('\\', "/"));
                let got = read(&bytes, &path).await;
                assert!(got.as_ref() == Ok(data), "{path}: {:?}", got.err());
            }
        }
    }
}

/// The fixtures are checked by other decoders: without reserved bytes by
/// cabextract, which has another idea of their checksum, with them by
/// libarchive.
#[tokio::test]
async fn other_programs_agree() {
    for (program, reserved) in [("cabextract", false), ("bsdtar", true)] {
        if !have_tool(program) {
            continue;
        }
        let m = members();
        for method in METHODS {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("t.cab");
            let to = dir.path().join("out");
            std::fs::create_dir(&to).unwrap();
            std::fs::write(&file, cab(&[Fo::new(method, &borrowed(&m))], reserved)).unwrap();
            let mut run = Command::new(program);
            match reserved {
                true => run.arg("-xf").arg(&file).arg("-C").arg(&to),
                false => run.arg("-q").arg("-d").args([&to, &file]),
            };
            let out = run.output().unwrap();
            assert!(out.status.success(), "{program} {method:?}: {out:?}");
            for (name, data) in &m {
                let got = std::fs::read(to.join(name.replace('\\', "/")));
                assert!(&got.unwrap() == data, "{program} {method:?}: {name}");
            }
        }
    }
}

/// Read in order, a folder is unpacked once; the folders do not mix.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_is_unpacked_once() {
    let folder = |method, seed: u64| Fo {
        method,
        files: (0..50)
            .map(|n| {
                let name = format!("{seed}\\f{n}").into_bytes();
                (name, pattern(20_000, seed + n))
            })
            .collect(),
    };
    let bytes = cab(
        &[folder(Method::MsZip, 100), folder(Method::Lzx(18), 200)],
        false,
    );
    let i = parse(&bytes).await;
    let state = TarState::default();
    for n in 0..50 {
        for seed in [100, 200] {
            let got = read_with(&i, &bytes, &state, &format!("{seed}/f{n}")).await;
            assert!(got == Ok(pattern(20_000, seed + n)), "{seed} {n}");
        }
    }
    // Members at the same place of two folders are not the same.
    let place = |seed: u32| {
        let p = UnixPathBuf::new(&format!("/{seed}/f7")).unwrap();
        let id = i.lookup(&p, true).unwrap();
        CabFormat::default().locality(i.file(id).unwrap().data)
    };
    assert_ne!(place(100), place(200));
    // A folder's part of the index is counted once, not once per file.
    let counted = CabFormat::default().locator_bytes(&i);
    assert!(counted < 4096, "{counted} bytes");
    for seed in [100, 200] {
        let p = UnixPathBuf::new(&format!("/{seed}/f0")).unwrap();
        let id = i.lookup(&p, true).unwrap();
        let shared = &i.file(id).unwrap().data.seek;
        assert_eq!(shared.decoded_bytes(), 50 * 20_000);
    }
}

/// The window of a decoder that waits for the next read is accounted for.
#[tokio::test]
async fn decoders_are_charged_for_their_window() {
    let data = text(300_000);
    let bytes = cab(&[Fo::new(Method::Lzx(21), &[("f", &data)])], false);
    let i = parse(&bytes).await;
    let id = i.lookup(&UnixPathBuf::new("/f").unwrap(), true).unwrap();
    let (state, src) = (TarState::default(), raw_source(&bytes));
    let format = CabFormat::default();
    let r = format.open_member(&src, &state, i.file(id).unwrap());
    let mut r = r.await.unwrap();
    r.read_exact(&mut [0; 100]).await.unwrap();
    assert!(state.decoder_memory().used() >= 2 << 20);
}

#[tokio::test]
async fn reading_backwards_works() {
    let data = text(300_000);
    let bytes = cab(&[Fo::new(Method::Lzx(16), &[("f", &data)])], false);
    let w = World::plain();
    w.remote.put("/t.cab", &bytes);
    let root = nested("cab", vp("sftp://host/t.cab"));
    let k = keep(w, &root).await;
    let p: VPath = root.join("f").unwrap();
    let m = k.world.vfs.stat(&p, false).await.unwrap();
    assert_eq!(m.size, 300_000);
    assert_eq!(m.modified.unwrap().secs, 1_700_000_000);
    let mut r = k.world.vfs.open_read(&p).await.unwrap();
    for at in [250_000, 100, 32_760, 0] {
        r.seek(std::io::SeekFrom::Start(at as u64)).await.unwrap();
        let mut got = [0; 20];
        r.read_exact(&mut got).await.unwrap();
        assert_eq!(got, data[at..at + 20]);
    }
}

/// Of a cabinet in an encrypted archive, nothing goes to the disk.
#[tokio::test]
async fn nothing_confidential_is_spilled() {
    let data = [pattern(1 << 20, 1), pattern(3 << 20, 2)];
    let bytes = cab(
        &[Fo::new(Method::MsZip, &[("a", &data[0]), ("b", &data[1])])],
        false,
    );
    for confidential in [false, true] {
        let mut src = raw_source(&bytes);
        let tmp = tempfile::tempdir().unwrap();
        let space = ScratchSpace::standalone(tmp.path().join("mounts"), None);
        src.options.scratch = Some(space);
        src.confidential = confidential;
        let format = CabFormat::default();
        let i = parse(&bytes).await;
        let id = i.lookup(&UnixPathBuf::new("/b").unwrap(), true).unwrap();
        let state = format.mount_state(&src, &i).unwrap();
        for _ in 0..2 {
            let m = i.file(id).unwrap();
            let r = format.open_member(&src, &state, m).await;
            let mut v = Vec::new();
            r.unwrap().read_to_end(&mut v).await.unwrap();
            assert!(v == data[1]);
        }
        assert_eq!(state.spill_files(), usize::from(!confidential));
    }
}

/// Another cabinet in its place, with the files the other way round.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cabinet_replaced_while_open_is_not_read() {
    let with = |[a, b]: [&str; 2]| {
        let files = [(a, &[b'x'; 3000][..]), (b, &[b'y'; 3000][..])];
        cab(&[Fo::new(Method::MsZip, &files)], false)
    };
    replaced_while_open("cab", &with(["a", "b"]), &with(["b", "a"])).await;
}

#[test]
fn detection() {
    let f = Formats::builtin();
    assert_eq!(f.detect(&cab(&[], false), None), Some("cab"));
    assert_eq!(f.detect(b"", Some("X.CAB")), Some("cab"));
    assert_eq!(f.detect(b"MSCFxxxx", None), None);
}

// ------------------------------------------------------------ hostile

#[tokio::test]
async fn what_duet_cannot_read_is_named() {
    let f = |n| Fo::new(Method::Other(n), &[("f", b"data")]);
    let e = read(&cab(&[f(0x0a42)], false), "f").await.unwrap_err();
    assert!(e.contains("Quantum compression, which Duet"), "{e}");
    for n in [7, 3 | 14 << 8, 3 | 22 << 8, 3] {
        let e = read(&cab(&[f(n)], false), "f").await.unwrap_err();
        assert!(e.contains("an unknown compression"), "{e}");
    }
    let mut part = cab(&[f(0)], false);
    for flag in [1, 2, 3] {
        part[30] = flag;
        part[34] = 1;
        fatal(&part, "part 2 of a set of cabinets").await;
    }
}

#[tokio::test]
async fn hostile_names_are_left_out() {
    let names = [
        "..\\x",
        "\\abs",
        "C:\\x",
        "a\\..\\..\\x",
        "ok\\f",
        "../y",
        "/etc/z",
    ];
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (*n, &b"x"[..])).collect();
    let i = parse(&cab(&[Fo::new(Method::Stored, &files)], false)).await;
    let top = i.children(duet_archive::index::ROOT).unwrap();
    assert_eq!(top.map(|(n, _)| n).collect::<Vec<_>>(), ["ok"]);
    assert_eq!(i.rejected_total(), 6);
}

#[tokio::test]
async fn tables_that_lie_are_refused() {
    let good = cab(&[Fo::new(Method::Stored, &[("f", b"12345")])], false);
    // The header is 36 bytes, the folder 8, then the file.
    for (at, value, needle) in [
        (9, 0xff, "it should have"),
        (39, 0xff, "behind its end"),
        (44 + 2, 0xff, "larger than the folder"),
        (44 + 7, 0xff, "larger than the folder"),
        (44 + 8, 1, "in a folder it does not have"),
        (44 + 8, 0xff, "in a folder it does not have"),
        (17, 0xff, "ends in its table"),
        (26, 0xff, ""),
        (28, 0xff, ""),
        (0, 0, "bad magic"),
    ] {
        let mut bad = good.clone();
        bad[at] = value;
        fatal(&bad, needle).await;
    }
    for cut in 0..good.len() {
        fatal(&good[..cut], "").await;
    }
    let long = "n".repeat(5000);
    let long = cab(&[Fo::new(Method::Stored, &[(&long, b"")])], false);
    fatal(&long, "a name without an end").await;
}

type Patch<'a> = &'a dyn Fn(&mut Vec<u8>);

#[tokio::test]
async fn blocks_that_lie_are_errors() {
    for method in METHODS {
        let data = text(40_000);
        let good = cab(&[Fo::new(method, &[("f", &data)])], false);
        let at = data_start(&good);
        let damaged = |patch: Patch<'_>| {
            let mut bad = good.clone();
            // Without a checksum, which would tell.
            bad[at..at + 4].fill(0);
            patch(&mut bad);
            bad
        };
        assert!(read(&damaged(&|_| ()), "f").await == Ok(data));
        let mut wrong_sum = good.clone();
        wrong_sum[at] ^= 1;
        let e = read(&wrong_sum, "f").await.unwrap_err();
        assert!(e.contains("checksum"), "{method:?}: {e}");
        let patches: [(&str, Patch<'_>); 4] = [
            ("empty", &|b| b[at + 6..at + 8].fill(0)),
            ("shorter", &|b| b[at + 7] = 0x7f),
            ("larger", &|b| b[at + 6] = 1),
            ("huge", &|b| b[at + 4..at + 6].fill(0xff)),
        ];
        for (what, patch) in patches {
            let e = read(&damaged(patch), "f").await;
            assert!(e.is_err(), "{method:?}: {what}");
        }
    }
}

/// A block that says it has more than there is room for, with others before
/// it, which is when it would not fit.
#[tokio::test]
async fn a_block_larger_than_the_format_allows() {
    for method in METHODS {
        let mut bad = cab(&[Fo::new(method, &[("f", &text(70_000))])], false);
        let mut at = data_start(&bad);
        for _ in 0..2 {
            at += 8 + usize::from(u16::from_le_bytes([bad[at + 4], bad[at + 5]]));
        }
        bad[at..at + 4].fill(0);
        bad[at + 6..at + 8].fill(0xff);
        let e = read(&bad, "f").await.unwrap_err();
        assert!(e.contains("bytes for 65535"), "{method:?}: {e}");
    }
}

/// Every bit of a compressed block changed, without a checksum to tell: an
/// error or other data of the right length, never a panic that gets out.
#[tokio::test]
async fn any_bit_of_a_block_changed() {
    for method in [Method::MsZip, Method::Lzx(15)] {
        let data = text(600);
        let good = cab(&[Fo::new(method, &[("f", &data)])], false);
        let at = data_start(&good);
        for i in at + 4..good.len() {
            for bit in 0..8 {
                let mut bad = good.clone();
                bad[at..at + 4].fill(0);
                bad[i] ^= 1 << bit;
                match read(&bad, "f").await {
                    Ok(got) => assert_eq!(got.len(), data.len()),
                    Err(e) => assert!(!e.contains("makes no sense"), "{e}"),
                }
            }
        }
    }
}

/// The same for every kind of LZX block, at places all over them.
#[tokio::test]
async fn damaged_blocks_of_every_kind() {
    let data = [text(30_000), calls(45_000)].concat();
    let good = cab(&[Fo::new(Method::Lzx(15), &[("f", &data)])], false);
    let at = data_start(&good);
    let mut errors = 0;
    for n in 0..600 {
        let mut bad = good.clone();
        bad[at..at + 4].fill(0);
        let second = at + 8 + usize::from(u16::from_le_bytes([bad[at + 4], bad[at + 5]]));
        bad[second..second + 4].fill(0);
        let i = at + 8 + n * 7919 % (bad.len() - at - 8);
        bad[i] ^= 1 << (n % 8);
        match read(&bad, "f").await {
            Ok(got) => assert_eq!(got.len(), data.len()),
            Err(e) => {
                errors += 1;
                assert!(!e.contains("makes no sense"), "{e}");
            }
        }
    }
    assert!(errors > 100, "{errors}");
}

/// An uncompressed block sets the distances the next ones may repeat: here
/// farther than there is anything. What comes out is as wrong as with any
/// other damage a block has no checksum against, but the decoder must not
/// panic on it (nor on the changed bits above).
#[tokio::test]
async fn distances_past_the_window_do_not_panic() {
    let data = text(70_000);
    let mut bad = cab(&[Fo::new(Method::Lzx(15), &[("f", &data)])], false);
    let mut at = data_start(&bad);
    while at < bad.len() {
        bad[at..at + 4].fill(0);
        at += 8 + usize::from(u16::from_le_bytes([bad[at + 4], bad[at + 5]]));
    }
    let distances = |b: &[u8]| (0..12).all(|i| (b[i] == 0) == (i % 4 != 0));
    let at = bad.windows(12).rposition(distances).unwrap();
    for value in [0, 0x7f, 0xff] {
        bad[at..at + 12].fill(value);
        let got = read(&bad, "f").await.unwrap();
        assert_eq!(got.len(), data.len());
        assert!(got != data);
    }
}

#[tokio::test]
async fn overlapping_files_count_in_full() {
    let data = pattern(1 << 20, 1);
    let good = cab(&[Fo::new(Method::Stored, &[("f", &data)])], false);
    // The one file five hundred times: its entry has 18 bytes.
    let mut bytes = good[..44].to_vec();
    for n in 0..500u32 {
        bytes.extend(&good[44..60]);
        bytes.extend(format!("{n:04}\0").bytes());
    }
    bytes[28..30].copy_from_slice(&500u16.to_le_bytes());
    let base = bytes.len() as u32;
    bytes[36..40].copy_from_slice(&base.to_le_bytes());
    bytes.extend(&good[62..]);
    let size = bytes.len() as u32;
    bytes[8..12].copy_from_slice(&size.to_le_bytes());
    assert_eq!(parse(&bytes).await.rejected_total(), 0);
    let limits = |max_total_size, max_members| ArchiveLimits {
        max_total_size,
        max_members,
        ..ArchiveLimits::DEFAULT
    };
    for l in [limits(10 << 20, 1_000_000), limits(1 << 40, 400)] {
        let e = parse_with(&bytes, l).await.map(|_| ()).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
    }
}

/// As many folders and files as there can be, in one place: listed from the
/// table alone.
#[tokio::test]
async fn the_largest_table_is_listed() {
    let one = |i: u32| Fo::new(Method::Lzx(21), &[(&format!("f{i:05}"), b"x")]);
    let folders: Vec<Fo> = (0..65_535).map(one).collect();
    let mut bytes = cab(&folders, false);
    let first = data_start(&bytes) as u32;
    for i in 0..65_535 {
        // The same block for all, and as many as it says.
        bytes[36 + 8 * i..40 + 8 * i].copy_from_slice(&first.to_le_bytes());
        bytes[40 + 8 * i..42 + 8 * i].copy_from_slice(&[0xff; 2]);
    }
    let i = parse(&bytes).await;
    assert_eq!(i.total_size(), 65_535);
    let format = CabFormat::default();
    let memory = format.locator_bytes(&i);
    assert!(memory < 64 << 20, "{memory} bytes");
    assert_eq!(read(&bytes, "f65534").await.unwrap(), b"x");
}

#[tokio::test]
async fn a_cancelled_open_stops() {
    let src = raw_source(&cab(&[Fo::new(Method::Stored, &[("f", b"x")])], false));
    src.options.cancel.cancel();
    let p = ArchiveProvider::new(CabFormat::default(), ArchiveLimits::DEFAULT);
    let e = TypedProvider::open_index(&p, &src).await;
    assert_eq!(e.map(|_| ()).unwrap_err().kind(), ErrorKind::Retryable);
}
