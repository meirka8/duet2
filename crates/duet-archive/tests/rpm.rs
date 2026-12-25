// SPDX-License-Identifier: MIT
//! T-6.1.6: RPM packages: the read-only conformance suite for both forms of
//! payload, packages made by rpmbuild (skipped, with a message, where it is
//! not installed), and hostile ones.

mod common;
mod rpm_util;
mod tar_util;

use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use common::*;
use duet_archive::index::ROOT;
use duet_archive::rpm::RpmFormat;
use duet_archive::tar::{SpillConfig, TarData, TarFormat};
use duet_archive::{ArchiveFormat, ArchiveIndex, ArchiveLimits, ArchiveProvider, Formats};
use duet_types::{Caps, EntryKind, ErrorKind, UnixPathBuf, VPath};
use duet_vfs::TypedProvider;
use duet_vfs::conformance::{Features, Mounted, ReadOnlyBackend, Tree, TreeEntry};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::ScratchSpace;
use rpm_util::*;
use tar_util::{Comp, compress, pattern};
use tokio::io::AsyncReadExt;

// ------------------------------------------------------------ conformance

/// Compression, whether the payload is stripped, whether it is spilled.
struct RpmBackend(Comp, bool, bool);

#[async_trait]
impl ReadOnlyBackend for RpmBackend {
    fn features(&self) -> Features {
        let seek = match self.0 {
            Comp::Plain => Caps::CHEAP_SEEK,
            _ => Caps::empty(),
        };
        Features {
            symlinks: true,
            explicit_dirs: true,
            expected_caps: Caps::RANDOM_READ | Caps::CHEAP_STAT | seek,
        }
    }

    async fn build(&self, tree: &Tree) -> Mounted {
        let files: Vec<F> = tree
            .entries
            .iter()
            .map(|e| {
                let name = format!("./{}", e.path());
                match e {
                    TreeEntry::File { contents, .. } => F::file(&name, contents),
                    TreeEntry::Dir { .. } => F::dir(&name),
                    TreeEntry::Symlink { target, .. } => F::link(&name, target),
                }
            })
            .collect();
        let bytes = match self.1 {
            true => rpm_stripped(&files, self.0),
            false => rpm(&files, self.0),
        };
        let mem = match self.2 {
            true => {
                MemFs::new().with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK)
            }
            false => MemFs::new(),
        };
        let world = World::new(mem, ArchiveLimits::DEFAULT);
        world.remote.put("/t.rpm", &bytes);
        let root = nested("rpm", vp("sftp://host/t.rpm"));
        let fs = world.vfs.clone();
        let keep = keep(world, &root).await;
        Mounted {
            fs,
            root,
            keep: Box::new(keep),
        }
    }
}

macro_rules! conformance {
    ($($m:ident => $b:expr;)*) => {$(
        mod $m {
            use super::*;
            duet_vfs::read_only_conformance!($b);
        }
    )*};
}

conformance! {
    plain => RpmBackend(Comp::Plain, false, false);
    gz => RpmBackend(Comp::Gz, false, false);
    xz_spilled => RpmBackend(Comp::Xz, false, true);
    zst_stripped => RpmBackend(Comp::Zst, true, false);
    plain_stripped => RpmBackend(Comp::Plain, true, false);
}

// ------------------------------------------------------------ helpers

type Index = ArchiveIndex<TarData>;

async fn parse_with(bytes: &[u8], limits: ArchiveLimits) -> duet_types::Result<Arc<Index>> {
    let mem = MemFs::new();
    mem.put("/t.rpm", bytes);
    let p = ArchiveProvider::new(RpmFormat::default(), limits);
    TypedProvider::open_index(&p, &source(mem, "/t.rpm", "rpm")).await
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

fn names(i: &Index) -> Vec<String> {
    let all = i.children(ROOT).unwrap();
    all.map(|(n, _)| n.to_owned()).collect()
}

fn below(root: &VPath, path: &str) -> VPath {
    path.split('/')
        .fold(root.clone(), |p, c| p.join(c).unwrap())
}

async fn open(bytes: &[u8]) -> (Keep, VPath) {
    let w = World::plain();
    w.remote.put("/t.rpm", bytes);
    let root = nested("rpm", vp("sftp://host/t.rpm"));
    (keep(w, &root).await, root)
}

async fn read(k: &Keep, p: &VPath) -> Vec<u8> {
    let r = k.world.vfs.open_read(p).await;
    let mut r = r.unwrap_or_else(|e| panic!("{e}"));
    let mut v = Vec::new();
    r.read_to_end(&mut v).await.unwrap();
    v
}

// ------------------------------------------------------------ well-formed

#[tokio::test]
async fn hard_links_all_have_the_data() {
    let data = pattern(100_000, 1);
    let files = [
        F::hard("./a", 7, b""),
        F::file("./other", b"other"),
        F::hard("./b", 7, b""),
        F::hard("./c", 7, &data),
        // Links of an empty file.
        F::hard("./e1", 8, b""),
        F::hard("./e2", 8, b""),
        F::new("./fifo", 0o010_600, b""),
    ];
    for bytes in [rpm(&files, Comp::Zst), rpm_stripped(&files, Comp::Xz)] {
        let (k, root) = open(&bytes).await;
        for name in ["a", "b", "c"] {
            assert!(read(&k, &below(&root, name)).await == data, "{name}");
        }
        assert_eq!(read(&k, &below(&root, "other")).await, b"other");
        for name in ["e1", "e2"] {
            assert!(read(&k, &below(&root, name)).await.is_empty());
        }
        let fifo = k.world.vfs.stat(&below(&root, "fifo"), false).await;
        assert_eq!(fifo.unwrap().kind, EntryKind::Fifo);
        let m = k.world.vfs.stat(&below(&root, "c"), false).await.unwrap();
        assert_eq!(m.size, 100_000);
        assert_eq!(m.mode.map(|m| m & 0o7777), Some(0o644));
        assert_eq!(m.modified.unwrap().secs, 1_700_000_000);
    }
}

#[test]
fn detection() {
    let f = Formats::builtin();
    assert_eq!(f.detect(&rpm(&[], Comp::Gz)[..100], None), Some("rpm"));
    assert_eq!(f.detect(b"", Some("x.rpm")), Some("rpm"));
}

#[tokio::test]
async fn packages_made_by_rpmbuild() {
    if !have_tool("rpmbuild") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("demo.spec");
    let data = pattern(300_000, 3);
    std::fs::write(dir.path().join("data"), &data).unwrap();
    std::fs::write(
        &spec,
        "Name: demo\nVersion: 1\nRelease: 1\nSummary: a test\nLicense: MIT\nBuildArch: noarch\n\
         %description\na test\n%install\nmkdir -p %{buildroot}/usr/share/demo\n\
         cp %{_sourcedir}/data '%{buildroot}/usr/share/demo/big file'\n\
         ln '%{buildroot}/usr/share/demo/big file' %{buildroot}/usr/share/demo/again\n\
         ln -s /usr/share/demo/again %{buildroot}/usr/link\n\
         %files\n/usr/share/demo\n/usr/link\n%ghost /usr/share/demo/ghost\n",
    )
    .unwrap();
    let d = dir.path().display();
    // Format 6 (rpm 6; older ones do not know the setting) has a stripped
    // payload.
    for format in ["4", "6"] {
        for payload in ["w6.gzdio", "w1.bzdio", "w1.xzdio", "w3.zstdio", "w.ufdio"] {
            let out = Command::new("rpmbuild")
                .args(["-bb", "--define", &format!("_binary_payload {payload}")])
                .args(["--define", &format!("_rpmformat {format}")])
                .args(["--define", &format!("_topdir {d}")])
                .args(["--define", &format!("_sourcedir {d}")])
                .args(["--define", &format!("_rpmdir {d}")])
                .args(["--define", &format!("_dbpath {d}/db")])
                .arg(&spec)
                .output()
                .unwrap();
            assert!(out.status.success(), "{payload}: {out:?}");
            let made = dir.path().join("noarch/demo-1-1.noarch.rpm");
            let bytes = std::fs::read(&made).unwrap();
            let i = parse(&bytes).await;
            assert_eq!(i.rejected_total(), 0);
            assert_eq!(names(&i), ["usr"]);
            let (k, root) = open(&bytes).await;
            for name in ["share/demo/big file", "share/demo/again", "link"] {
                let p = below(&root, &format!("usr/{name}"));
                let kind = k.world.vfs.stat(&p, false).await.unwrap().kind;
                assert_eq!(kind == EntryKind::Symlink, name == "link");
                assert!(read(&k, &p).await == data, "{format} {payload}: {name}");
            }
            let ghost = below(&root, "usr/share/demo/ghost");
            assert!(k.world.vfs.stat(&ghost, false).await.is_err());
        }
    }
}

/// A package in an encrypted archive leaves nothing of its files on disk.
#[tokio::test]
async fn nothing_confidential_is_spilled() {
    let files: Vec<F> = (0..8)
        .map(|i| F::file(&format!("./f{i}"), pattern(3 << 20, i)))
        .collect();
    // One frame, as rpm writes it.
    let bytes = package(&[text(1124, "cpio")], &tar_util::zst(&cpio(&files)));
    for confidential in [false, true] {
        let mem = MemFs::new();
        mem.put("/t.rpm", &bytes);
        let mut src = source(mem, "/t.rpm", "rpm");
        let tmp = tempfile::tempdir().unwrap();
        let space = ScratchSpace::standalone(tmp.path().join("mounts"), None);
        src.options.scratch = Some(space);
        src.confidential = confidential;
        let format = RpmFormat {
            tar: TarFormat {
                spill: SpillConfig {
                    tail: 4 << 20,
                    ..SpillConfig::DEFAULT
                },
                ..TarFormat::default()
            },
        };
        let p = ArchiveProvider::new(format, ArchiveLimits::DEFAULT);
        let i = TypedProvider::open_index(&p, &src).await.unwrap();
        let id = i.lookup(&UnixPathBuf::new("/f1").unwrap(), true).unwrap();
        let m = i.file(id).unwrap();
        assert_eq!(m.data.seek.ring().is_none(), confidential);
        let state = format.mount_state(&src, &i).unwrap();
        for _ in 0..2 {
            let r = format.open_member(&src, &state, m.clone()).await;
            let mut v = Vec::new();
            r.unwrap().read_to_end(&mut v).await.unwrap();
            assert!(v == pattern(3 << 20, 1));
        }
        assert_eq!(state.spill_files(), usize::from(!confidential));
    }
}

/// Another package in its place, with the files the other way round.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_package_replaced_while_open_is_not_read() {
    let package = |[a, b]: [&str; 2]| {
        rpm(
            &[F::file(a, [b'x'; 3000]), F::file(b, [b'y'; 3000])],
            Comp::Gz,
        )
    };
    replaced_while_open("rpm", &package(["./a", "./b"]), &package(["./b", "./a"])).await;
}

// ------------------------------------------------------------ hostile

#[tokio::test]
async fn hostile_names_are_left_out() {
    let files = [
        F::file("../x", b""),
        F::file("/etc/passwd", b""),
        F::file("./a/../../x", b""),
        F::file("./ok", b"1"),
        F::hard("../y", 5, b""),
        F::hard("./z", 5, b"data"),
        F::link("./long", &"t/".repeat(3000)),
    ];
    let i = parse(&rpm(&files, Comp::Gz)).await;
    assert_eq!(names(&i), ["ok", "z"]);
    assert_eq!(i.rejected_total(), 5);
}

/// Links lead to files of the package or nowhere: `/` is its root.
#[tokio::test]
async fn links_stay_in_the_package() {
    let files = [
        F::file("./etc/passwd", b"the package's"),
        F::link("./abs", "/etc/passwd"),
        F::link("./usr/rel", "../etc/passwd"),
        F::link("./usr/out", "../../../etc/passwd"),
        F::link("./shadow", "/etc/shadow"),
        F::link("./l", "/etc"),
        F::link("./loop", "loop"),
    ];
    for bytes in [rpm(&files, Comp::Gz), rpm_stripped(&files, Comp::Gz)] {
        let (k, root) = open(&bytes).await;
        for name in ["abs", "usr/rel", "l/passwd"] {
            assert_eq!(read(&k, &below(&root, name)).await, b"the package's");
        }
        for name in ["usr/out", "shadow", "loop"] {
            let e = k.world.vfs.stat(&below(&root, name), true).await;
            assert!(e.is_err(), "{name}");
        }
    }
}

#[tokio::test]
async fn what_duet_cannot_read_is_named() {
    let lzma = b"\x5d\0\0\x80\0\xff\xff\xff\xff\xff\xff\xff\xff\0";
    let old = package(&[text(1124, "cpio"), text(1125, "lzma")], lzma);
    fatal(&old, "compressed with lzma").await;
    let junk = package(&[text(1125, "gzip")], b"junk junk");
    fatal(&junk, "missing or damaged").await;
    fatal(&package(&[], b""), "missing or damaged").await;
    let delta = package(&[text(1124, "drpm")], b"");
    fatal(&delta, "\u{201c}drpm\u{201d}").await;
}

#[tokio::test]
async fn damaged_headers_are_refused() {
    let good = rpm(&[F::file("./f", b"x")], Comp::Plain);
    // The trailer has 124 bytes.
    for cut in 0..good.len() - 124 {
        let r = parse_with(&good[..cut], ArchiveLimits::DEFAULT).await;
        assert!(r.is_err(), "{cut}");
    }
    for (at, value) in [
        (96 + 8, 0xff),
        (96 + 12, 0xff),
        (96 + 13, 0xff),
        (96, 0),
        (0, 0),
    ] {
        let mut bad = good.clone();
        bad[at] = value;
        fatal(&bad, "corrupt package").await;
    }
    let many = vec![text(1, "x"); 70_000];
    fatal(&package(&many, b""), "too large").await;
}

#[tokio::test]
async fn damaged_payloads_are_refused() {
    let with = |payload: &[u8]| package(&[text(1124, "cpio")], payload);
    let gz = |b: &[u8]| compress(Comp::Gz, b);
    let good = cpio(&[F::file("./f", b"12345678")]);
    // Sizes, names and numbers that lie: the field, what is written there.
    for (field, digits, needle) in [
        (6, "ffffffff", ""),
        (11, "ffffffff", "a name of"),
        (11, "00000000", "a name of 0 bytes"),
        (11, "00000003", "without an end"),
        (6, "0000zz00", "malformed number"),
        (6, "+0000008", "malformed number"),
        (6, "00000003", "expected here"),
    ] {
        let mut bad = good.clone();
        let at = 6 + 8 * field;
        bad[at..at + 8].copy_from_slice(digits.as_bytes());
        fatal(&with(&bad), needle).await;
        fatal(&with(&gz(&bad)), needle).await;
    }
    for cut in (1..good.len() - 4).step_by(3) {
        fatal(&with(&good[..cut]), "").await;
        fatal(&with(&gz(&good[..cut])), "").await;
    }
    let zst = compress(Comp::Zst, &cpio(&[F::file("./f", pattern(50_000, 1))]));
    fatal(&with(&zst[..zst.len() - 20]), "").await;
}

#[tokio::test]
async fn a_stripped_payload_is_held_against_the_header() {
    let files = [F::file("./usr/a", b"12"), F::file("./usr/b", b"345")];
    let payload = stripped(&files);
    fatal(&package(&[text(1124, "cpio")], &payload), "does not list").await;
    let mut wrong = payload.clone();
    wrong[13] = b'2';
    fatal(&package(&file_tags(&files), &wrong), "does not list").await;
    let damaged = "list of files is damaged";
    for tag in 0..file_tags(&files).len() {
        // Without it (but for the sizes, whose absence is the case above),
        // a value short, and out of bounds.
        if tag > 0 {
            let mut missing = file_tags(&files);
            missing.remove(tag);
            fatal(&package(&missing, &payload), damaged).await;
        }
        for count in [1, u32::MAX] {
            let mut bad = file_tags(&files);
            bad[tag].2 = count;
            if (bad[tag].0, count) == (1118, 1) {
                continue; // One folder is all there is.
            }
            fatal(&package(&bad, &payload), damaged).await;
        }
    }
    let mut outside = file_tags(&files);
    outside[6] = ints(1116, [0, 9]);
    fatal(&package(&outside, &payload), damaged).await;
    let evil = [F::file("./../a", b""), F::file("./b/../../c", b"")];
    let i = parse(&rpm_stripped(&evil, Comp::Plain)).await;
    assert_eq!((names(&i).len(), i.rejected_total()), (0, 2));
}

#[tokio::test]
async fn bombs_and_floods_are_refused() {
    let zeros = [F::file("./zeros", vec![0; 80 << 20])];
    fatal(&rpm(&zeros, Comp::Zst), "bomb").await;
    // The same where it does not show in any file's size.
    let hidden = [F::new("./fifo", 0o010_600, vec![0; 80 << 20])];
    fatal(&rpm(&hidden, Comp::Zst), "bomb").await;
    let limits = ArchiveLimits {
        max_members: 50,
        ..ArchiveLimits::DEFAULT
    };
    // Also when they are links that wait for a file.
    for f in [F::file("./f", b""), F::hard("./f", 3, b"")] {
        let flood = rpm(&vec![f; 60], Comp::Gz);
        let e = parse_with(&flood, limits).await.unwrap_err();
        assert!(e.message().contains("50"), "{e}");
    }
    // Without a name to count: noticed before the stream's end.
    let mut waiting = cpio(&vec![F::hard("", 3, b""); 60]);
    waiting.truncate(waiting.len() - 130);
    let e = parse_with(&package(&[], &waiting), limits)
        .await
        .unwrap_err();
    assert!(e.message().contains("50"), "{e}");
    let limits = ArchiveLimits {
        max_name_bytes: 1000,
        ..ArchiveLimits::DEFAULT
    };
    let long = F::hard(&"n".repeat(200), 3, b"");
    let e = parse_with(&rpm(&vec![long; 6], Comp::Gz), limits).await;
    let e = e.unwrap_err();
    assert!(e.message().contains("links without a file"), "{e}");
}

#[tokio::test]
async fn cancelling_stops_in_the_middle_of_the_payload() {
    let bytes = rpm(&[F::file("./big", pattern(4 << 20, 1))], Comp::Gz);
    let mem = MemFs::new();
    mem.put("/t.rpm", &bytes);
    let mut src = source(mem.clone(), "/t.rpm", "rpm");
    src.fs = Arc::new(CancelAfter {
        inner: mem,
        token: src.options.cancel.clone(),
        after: bytes.len() as u64 / 3,
    });
    let p = ArchiveProvider::new(RpmFormat::default(), ArchiveLimits::DEFAULT);
    let e = TypedProvider::open_index(&p, &src).await;
    assert_eq!(e.map(|_| ()).unwrap_err().kind(), ErrorKind::Retryable);
}

/// Every byte of a small package set to a few values: refused or listed,
/// without a panic.
#[tokio::test]
async fn any_byte_changed() {
    let files = [
        F::link("./l", "a"),
        F::hard("./a", 2, b""),
        F::hard("./b", 2, b"xyz"),
    ];
    for good in [rpm(&files, Comp::Plain), rpm_stripped(&files, Comp::Plain)] {
        for at in 96..good.len() {
            for value in [0, 1, b'0', b'f', 0x7f, 0xff] {
                let mut bad = good.clone();
                bad[at] = value;
                if let Err(e) = parse_with(&bad, ArchiveLimits::DEFAULT).await {
                    assert!(!e.to_string().contains("panic"), "{at}: {e}");
                }
            }
        }
    }
}
