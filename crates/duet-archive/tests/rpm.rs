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

/// A source package has its files in no folder, in both forms.
#[tokio::test]
async fn names_of_a_source_package() {
    let files = [F::file("demo.spec", b"spec"), F::file("a.patch", b"patch")];
    let forms = [rpm(&files, Comp::Gz), rpm_stripped(&files, Comp::Gz)];
    assert_eq!(forms.each_ref().map(|f| has_tag(f, 5008)), [false, true]);
    for bytes in forms {
        assert_eq!(names(&*parse(&bytes).await), ["a.patch", "demo.spec"]);
        let (k, root) = open(&bytes).await;
        assert_eq!(read(&k, &below(&root, "demo.spec")).await, b"spec");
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
        "Name: demo\nVersion: 1\nSource0: data\nRelease: 1\nSummary: a test\nLicense: MIT\nBuildArch: noarch\n\
         %description\na test\n%install\nmkdir -p %{buildroot}/usr/share/demo\n\
         cp %{_sourcedir}/data '%{buildroot}/usr/share/demo/big file'\n\
         ln '%{buildroot}/usr/share/demo/big file' %{buildroot}/usr/share/demo/again\n\
         ln '%{buildroot}/usr/share/demo/big file' %{buildroot}/usr/share/demo/zz\n\
         ln -s /usr/share/demo/again %{buildroot}/usr/link\n\
         %files\n/usr/share/demo\n/usr/link\n%ghost /usr/share/demo/ghost\n\
         %ghost /usr/share/demo/zz\n",
    )
    .unwrap();
    let d = dir.path().display();
    // Format 6 (rpm 6; older ones do not know the setting) has a stripped
    // payload.
    for format in ["4", "6"] {
        for payload in ["w6.gzdio", "w1.bzdio", "w1.xzdio", "w3.zstdio", "w.ufdio"] {
            let mut damaged = Vec::new();
            let mut make = |what: &str, made: &str| {
                let out = Command::new("rpmbuild")
                    .args([what, "--define", &format!("_binary_payload {payload}")])
                    .args(["--define", &format!("_source_payload {payload}")])
                    .args(["--define", &format!("_rpmformat {format}")])
                    .args(["--define", &format!("_topdir {d}")])
                    .args(["--define", &format!("_sourcedir {d}")])
                    .args(["--define", &format!("_rpmdir {d}")])
                    .args(["--define", &format!("_srcrpmdir {d}")])
                    .args(["--define", &format!("_dbpath {d}/db")])
                    .arg(&spec)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{payload}: {out:?}");
                let bytes = std::fs::read(dir.path().join(made)).unwrap();
                // The sizes format 6 has; what was asked for may be ignored.
                let six = has_tag(&bytes, 5008);
                let mut bad = bytes.clone();
                bad[header_of(&bytes).end - 30] ^= 1;
                damaged.push(bad);
                assert!(!six || format == "6");
                if format == "6" && !six {
                    eprintln!("NOT COVERED: this rpmbuild has no format 6 ({what})");
                }
                bytes
            };
            let source = make("-bs", "demo-1-1.src.rpm");
            assert_eq!(names(&*parse(&source).await), ["data", "demo.spec"]);
            let (k, root) = open(&source).await;
            assert!(read(&k, &below(&root, "data")).await == data, "{payload}");
            let bytes = make("-bb", "noarch/demo-1-1.noarch.rpm");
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
            for bad in damaged {
                fatal(&bad, "its header is damaged").await;
            }
            // The second is the last link of the file that is there.
            for ghost in ["ghost", "zz"] {
                let p = below(&root, &format!("usr/share/demo/{ghost}"));
                assert!(k.world.vfs.stat(&p, false).await.is_err(), "{ghost}");
            }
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
    let again = [&payload[..20], &payload[..]].concat();
    fatal(&package(&file_tags(&files), &again), "comes twice").await;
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
            let needle = match count {
                u32::MAX => "out of bounds",
                _ => damaged,
            };
            fatal(&package(&bad, &payload), needle).await;
        }
    }
    // The times go on where the header ends.
    let mut past = file_tags(&files);
    past.retain(|t| t.0 != 1034);
    past.push((1034, 4, 2, vec![0; 4]));
    fatal(&package(&past, &payload), "out of bounds").await;
    // The same for a type of shorter values.
    past.last_mut().unwrap().1 = 7;
    fatal(&package(&past, &payload), damaged).await;
    past.last_mut().unwrap().1 = 10;
    fatal(&package(&past, &payload), "unknown type").await;
    let mut outside = file_tags(&files);
    outside[6] = ints(1116, [0, 9]);
    fatal(&package(&outside, &payload), damaged).await;
    let evil = [F::file("./../a", b""), F::file("./b/../../c", b"")];
    let i = parse(&rpm_stripped(&evil, Comp::Plain)).await;
    assert_eq!((names(&i).len(), i.rejected_total()), (0, 2));
}

/// One bit of the payload, compressed or not, in both forms.
#[tokio::test]
async fn damage_in_the_payload_is_noticed() {
    let files: Vec<F> = (0..40)
        .map(|i| F::file(&format!("./f{i}"), pattern(3000, i)))
        .collect();
    for comp in [Comp::Zst, Comp::Plain, Comp::Gz] {
        for good in [rpm(&files, comp), rpm_stripped(&files, comp)] {
            parse(&good).await;
            let payload = good.len() - header_of(&good).end;
            for n in 0..60 {
                let mut bad = good.clone();
                let at = bad.len() - 1 - n * (payload - 1) / 59;
                bad[at] ^= 1 << (n % 8);
                fatal(&bad, "").await;
            }
            // Past the end of the cpio stream, too.
            fatal(&[&good[..], b"x"].concat(), "").await;
        }
    }
    // In the contents of a file nothing else notices it.
    let mut bad = rpm(&files, Comp::Plain);
    let at = bad.len() - 1000;
    bad[at] ^= 1;
    fatal(&bad, "wrong checksum").await;

    // A digest of another kind is not taken for this one; upper case is one.
    let payload = cpio(&files);
    let mut tags = digest_tags(&payload);
    tags[0].3.make_ascii_uppercase();
    parse(&package(&tags, &payload)).await;
    tags[0] = text(5092, "00");
    fatal(&package(&tags, &payload), "wrong checksum").await;
    fatal(&package(&tags[..1], &payload), "wrong checksum").await;
    tags[1] = ints(5093, [10]);
    parse(&package(&tags, &payload)).await;
}

/// One bit of the header, in both forms, and what it is checked against.
#[tokio::test]
async fn damage_in_the_header_is_noticed() {
    let files = [
        F::file("./usr/some name", b"0123456789"),
        F::file("./usr/b", b""),
    ];
    let wrong = "its header is damaged (wrong checksum)";
    for good in [rpm(&files, Comp::Gz), rpm_stripped(&files, Comp::Gz)] {
        assert_eq!(parse(&good).await.rejected_total(), 0);
        let header = header_of(&good);
        let find = |what: &[u8]| {
            let at = good[header.clone()].windows(what.len());
            header.start + at.into_iter().position(|w| w == what).unwrap()
        };
        let digest = digest_tags(&good[header.end..])[0].3.clone();
        // A letter of a name, a size, the payload's digest, and its tag.
        let size = find(&[0, 0, 0, 10, 0, 0, 0, 0]) + 3;
        for at in [
            find(b"some name"),
            size,
            find(&digest),
            find(&[0, 0, 0x13, 0xe4]) + 3,
        ] {
            let mut bad = good.clone();
            bad[at] ^= 1;
            fatal(&bad, wrong).await;
        }
        for at in header.clone() {
            let mut bad = good.clone();
            bad[at] ^= 1 << (at % 8);
            fatal(&bad, "corrupt package").await;
        }
        // The header is intact, so a damaged signature is noticed or does
        // not matter.
        let intact = names(&*parse(&good).await);
        let mut refused = 0;
        for at in 96..header.start {
            for bit in 0..8 {
                let mut bad = good.clone();
                bad[at] ^= 1 << bit;
                match parse_with(&bad, ArchiveLimits::DEFAULT).await {
                    Ok(i) => assert_eq!(names(&i), intact, "{at} {bit}"),
                    Err(e) => {
                        assert!(e.to_string().contains("corrupt package"), "{at}: {e}");
                        refused += 1;
                    }
                }
            }
        }
        // Each bit of the digest, but for those that change a letter's case.
        assert!(refused > 64 * 7, "{refused}");
    }
}

#[tokio::test]
async fn what_the_signature_says() {
    let files = [F::file("./a", b"a")];
    let (tags, payload) = (old_file_tags(&files), cpio(&files));
    let with = |v: V| package_with(&[v], &tags, &payload);
    let digest = |package: &[u8]| {
        let hash = signed(&tags, &payload);
        let at = 96 + 16 + 4 * 16;
        assert_eq!(header_of(package).len(), header_of(&hash).len());
        String::from_utf8(hash[at..at + 64].to_vec()).unwrap()
    };
    // Without the digest; with it; with one that is none.
    let old = package(&tags, &payload);
    parse(&old).await;
    parse(&with(text(273, &digest(&old).to_uppercase()))).await;
    for bad in ["", "00", &digest(&old)[1..]] {
        fatal(&with(text(273, bad)), "wrong checksum").await;
    }
    // Bounds, here as in the header.
    for bad in [
        (1008, 7, 4000, vec![0; 40]),
        (1008, 7, u32::MAX, vec![0; 40]),
        (273, 6, 200, vec![0; 65]),
        // As bytes, these would fit into the 20 there are.
        (269, 3, 11, vec![0; 8]),
        (269, 4, 6, vec![0; 8]),
        (269, 5, 3, vec![0; 8]),
    ] {
        fatal(&with(bad), "out of bounds").await;
    }
    fatal(&with((1008, 99, 1, vec![0; 8])), "unknown type").await;
}

/// What the header lists and the payload lacks: a file, and the one name of
/// a file that has the data.
#[tokio::test]
async fn files_that_are_missing_are_noticed() {
    let files = [
        F::hard("./usr/a", 7, b""),
        F::file("./usr/other", b"other"),
        F::hard("./usr/b", 7, b"twelve bytes"),
    ];
    let both = |payload: &[F]| {
        let old = package(&old_file_tags(&files), &cpio(payload));
        // The numbers of a stripped stream stay right without the last ones.
        [old, package(&file_tags(&files), &stripped(payload))]
    };
    for good in both(&files) {
        assert_eq!(parse(&good).await.rejected_total(), 0);
    }
    for bad in both(&files[..2]) {
        fatal(&bad, "/usr/b\u{201d} is missing").await;
    }
    fatal(&both(&files[1..])[0], "/usr/a\u{201d} is missing").await;
    // All names are there, none has the data.
    let empty = files.clone().map(|f| F {
        data: Vec::new(),
        ..f
    });
    fatal(&both(&empty)[0], "is missing").await;

    // One that is not to be there (a "ghost"), in both forms: the last link
    // of a file, whose data comes with the one before.
    let files = [
        F::hard("./usr/a", 7, b""),
        F::hard("./usr/b", 7, b"twelve bytes"),
        F::hard("./usr/c", 7, b""),
    ];
    let forms = [
        (old_file_tags(&files), cpio(&files[..2])),
        (file_tags(&files), stripped(&files[..2])),
    ];
    for (mut tags, payload) in forms {
        tags[3] = ints(1037, [0, 0, 1 << 6]);
        let (k, root) = open(&package(&tags, &payload)).await;
        for name in ["usr/a", "usr/b"] {
            assert_eq!(read(&k, &below(&root, name)).await, b"twelve bytes");
        }
    }

    // Names as other programs write them, and without what rpm has.
    let files = [
        F::hard("./usr/a", 7, b""),
        F::file("./usr/other", b"other"),
        F::hard("./usr/b", 7, b"twelve bytes"),
    ];
    let mut plain = files.clone();
    plain[1].name = "/usr/other".to_owned();
    plain[2].name = "usr/b".to_owned();
    let mut tags = old_file_tags(&files);
    tags.retain(|t| ![1034, 1037, 1095, 1096].contains(&t.0));
    parse(&package(&tags, &cpio(&plain))).await;
}

/// A small package that names one file over and over; and two files the
/// header gives the same name, which are not that.
#[tokio::test]
async fn a_stripped_payload_has_each_file_once() {
    let long = [F::file(&format!("./{}", "n".repeat(16_000)), b"")];
    let entry = &stripped(&long)[..16];
    let mut flood = entry.repeat(3_000_000);
    flood.extend(&stripped(&long)[16..]);
    let small = signed(&file_tags(&long), &compress(Comp::Zst, &flood));
    assert!(small.len() < 100_000, "{}", small.len());
    fatal(&small, "comes twice").await;

    let same = [F::file("./a", b"1"), F::file("./a", b"2")];
    for bytes in [rpm(&same, Comp::Plain), rpm_stripped(&same, Comp::Plain)] {
        let i = parse(&bytes).await;
        assert_eq!((names(&i).len(), i.rejected_total()), (1, 1));
    }
    // A file that is not to be there does no harm if it is, once.
    let mut tags = file_tags(&same[..1]);
    tags[3] = ints(1037, [1 << 6]);
    parse(&package(&tags, &stripped(&same[..1]))).await;
}

/// A link's target of a size no memory has.
#[tokio::test]
async fn a_link_with_a_huge_target() {
    let files = [F::link("./l", "a")];
    let mut tags = file_tags(&files);
    tags[0].3 = (1u64 << 62).to_be_bytes().to_vec();
    fatal(&package(&tags, &stripped(&files)), "inside a file").await;
}

/// The package's root can be a file of its own, however it is written.
#[tokio::test]
async fn the_root_as_a_folder_of_the_package() {
    let list = old_file_tags(&[F::dir("./"), F::file("./a", b"a")]);
    for root in [".", "./", "/"] {
        let payload = cpio(&[F::dir(root), F::file("./a", b"a")]);
        assert_eq!(names(&*parse(&package(&list, &payload)).await), ["a"]);
    }
}

/// What names take is counted in full in the header, and only while they
/// wait for their file in the payload.
#[tokio::test]
async fn long_folder_names_count() {
    let limits = ArchiveLimits {
        max_name_bytes: 1000,
        ..ArchiveLimits::DEFAULT
    };
    let folder = "d".repeat(200);
    // The index has the folder's name once.
    let files: Vec<F> = (0..15)
        .map(|i| {
            let data: &[u8] = if i % 3 == 2 { b"data" } else { b"" };
            F::hard(&format!("./{folder}/{i:02}"), 1 + i / 3, data)
        })
        .collect();
    let i = parse_with(&rpm_unlisted(&files, Comp::Plain), limits).await;
    assert_eq!(i.unwrap().rejected_total(), 0);
    for bytes in [rpm(&files, Comp::Plain), rpm_stripped(&files, Comp::Plain)] {
        let e = parse_with(&bytes, limits).await.unwrap_err();
        assert!(e.message().contains("list of files is damaged"), "{e}");
        parse(&bytes).await;
    }
}

/// The header's list and links that wait for their file count as memory of
/// all open archives, before it is taken.
#[tokio::test]
async fn lists_and_waiting_links_count_as_memory() {
    let files: Vec<F> = (0..60_000).map(|i| F::file(&i.to_string(), b"")).collect();
    // Without the payload it belongs to: nothing else is counted.
    let list = package(&old_file_tags(&files), &cpio(&[]));
    // Counted before it is read: what is wrong with this comes later.
    let mut tags = old_file_tags(&files);
    tags.retain(|t| t.0 != 1116);
    let damaged = package(&tags, &cpio(&[]));
    let folder = "d".repeat(4000);
    let few: Vec<F> = (0..3000)
        .map(|i| F::file(&format!("./{folder}/{i}"), b""))
        .collect();
    let long = package(&old_file_tags(&few), &cpio(&[]));
    let links: Vec<F> = (0..60_000)
        .map(|i| F::hard(&i.to_string(), 1, b""))
        .collect();
    let mut waiting = cpio(&links);
    waiting.truncate(waiting.len() - 100);
    let waiting = package(&[], &waiting);
    let single: Vec<F> = (0..60_000).map(|i| F::hard("a", i + 1, b"")).collect();
    let mut single = cpio(&single);
    single.truncate(single.len() - 100);
    let single = package(&[], &single);
    let all = [
        (list, "is missing"),
        (damaged, "list of files is damaged"),
        (long, "is missing"),
        (waiting, "ends here"),
        (single, "ends here"),
    ];
    for (bytes, why) in &all {
        fatal(bytes, why).await;
    }
    if !own_process() {
        return;
    }
    let _others = no_room_for_lists();
    for (i, (bytes, _)) in all.iter().enumerate() {
        let e = parse_with(bytes, ArchiveLimits::DEFAULT).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Memory, "{i}: {e}");
    }
    parse(&rpm(&[F::file("./f", b"x")], Comp::Xz)).await;
}

/// Lists of names that would take a lot of memory or time.
#[tokio::test]
async fn huge_lists_of_names_are_refused_early() {
    let files = [F::file("./a", b"")];
    for tag in [1117, 1118] {
        // Ten million empty names in ten megabytes.
        let mut tags = old_file_tags(&files);
        let at = tags.iter().position(|t| t.0 == tag).unwrap();
        tags[at] = (tag, 8, 10_000_000, vec![0; 10_000_000]);
        fatal(&package(&tags, &cpio(&files)), "entries").await;
        // A name of twenty megabytes, and then two thousand times.
        let mut tags = file_tags(&vec![files[0].clone(); 2000]);
        let long = "n".repeat(20 << 20);
        if tag == 1117 {
            tags[at] = texts(tag, &[vec![&long[..]], vec!["a"; 1999]].concat());
        } else {
            tags[at] = texts(tag, &[&long]);
        }
        let payload = stripped(&vec![files[0].clone(); 2000]);
        let start = std::time::Instant::now();
        fatal(&package(&tags, &payload), "list of files is damaged").await;
        assert!(start.elapsed().as_secs() < 5);
    }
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
        let flood = rpm_unlisted(&vec![f; 60], Comp::Gz);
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
    let e = parse_with(&rpm_unlisted(&vec![long; 6], Comp::Gz), limits).await;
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
    for good in [
        rpm(&files, Comp::Plain),
        rpm_stripped(&files, Comp::Plain),
        // Nothing stops these at the first checksum.
        package(&old_file_tags(&files), &cpio(&files)),
        package(&file_tags(&files), &stripped(&files)),
    ] {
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
