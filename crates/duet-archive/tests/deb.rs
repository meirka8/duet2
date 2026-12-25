// SPDX-License-Identifier: MIT
//! T-6.1.6: Debian packages: the read-only conformance suite against
//! `data/`, packages made by dpkg-deb (skipped, with a message, where it is
//! not installed), and hostile ones.

mod common;
mod tar_util;

use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use common::*;
use duet_archive::deb::DebFormat;
use duet_archive::index::ROOT;
use duet_archive::tar::{SpillConfig, TarData, TarFormat, TarState};
use duet_archive::{
    ArchiveFormat, ArchiveIndex, ArchiveLimits, ArchiveProvider, Formats, RejectReason,
};
use duet_types::{Caps, EntryKind, ErrorKind, UnixPathBuf, VPath};
use duet_vfs::conformance::{Features, Mounted, ReadOnlyBackend, Tree};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{CancelToken, MountSource, ScratchSpace};
use duet_vfs::{FileSystem, TypedProvider};
use tar_util::*;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// A package of these tars, as `dpkg-deb` lays it out.
fn deb(control: (Comp, &[u8]), data: (Comp, &[u8])) -> Vec<u8> {
    let part = |name: &str, (comp, tar): (Comp, &[u8])| {
        let name = format!("{name}.{}", ext(comp)).into_bytes();
        (name, compress(comp, tar))
    };
    members(&[
        (b"debian-binary".to_vec(), b"2.0\n".to_vec()),
        part("control", control),
        part("data", data),
    ])
}

/// `ar` members under dpkg's plain names (no `/` at the end).
fn members(all: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut out = b"!<arch>\n".to_vec();
    for (name, data) in all {
        let name = std::str::from_utf8(name).unwrap();
        out.extend(header_full(
            name,
            "1700000000",
            "0",
            "0",
            "100644",
            &data.len().to_string(),
            b"`\n",
        ));
        out.extend_from_slice(data);
        if out.len() % 2 == 1 {
            out.push(b'\n');
        }
    }
    out
}

fn control_tar() -> Vec<u8> {
    let mut w = TarW::new();
    w.dir("./").file("./control", b"Package: demo\n");
    w.finish()
}

// ------------------------------------------------------------ conformance

/// The tree is the package's `data/`.
struct DebBackend(Comp, Place);

#[async_trait]
impl ReadOnlyBackend for DebBackend {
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
        let bytes = deb((Comp::Gz, &control_tar()), (self.0, &tree_tar(tree)));
        let remote = |mem: MemFs| {
            let world = World::new(mem, ArchiveLimits::DEFAULT);
            world.remote.put("/a/t.deb", &bytes);
            (world, nested("deb", vp("sftp://host/a/t.deb")))
        };
        let (world, root) = match self.1 {
            Place::Local => {
                let world = World::plain();
                let file = world.dir.path().join("t.deb");
                std::fs::write(&file, &bytes).unwrap();
                let file = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
                (world, nested("deb", file))
            }
            Place::Mem => remote(MemFs::new()),
            Place::MemSpilled => remote(
                MemFs::new().with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK),
            ),
            Place::Nested => {
                let world = World::plain();
                let mut outer = TarW::new();
                outer.file("t.deb", &bytes);
                world.remote.put("/a/o.tar", &outer.finish());
                let outer = nested("tar", vp("sftp://host/a/o.tar"));
                (world, nested("deb", outer.join("t.deb").unwrap()))
            }
        };
        let fs = world.vfs.clone();
        let keep = keep(world, &root).await;
        Mounted {
            fs,
            root: root.join("data").unwrap(),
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
    plain_local => DebBackend(Comp::Plain, Place::Local);
    gz_mem => DebBackend(Comp::Gz, Place::Mem);
    xz_local => DebBackend(Comp::Xz, Place::Local);
    zst_spilled => DebBackend(Comp::Zst, Place::MemSpilled);
    bz2_in_tar => DebBackend(Comp::Bz2, Place::Nested);
}

// ------------------------------------------------------------ helpers

type Index = ArchiveIndex<TarData>;

fn raw_source(bytes: &[u8]) -> MountSource {
    let mem = MemFs::new();
    mem.put("/t.deb", bytes);
    source(mem, "/t.deb", "deb")
}

async fn parse_with(bytes: &[u8], limits: ArchiveLimits) -> duet_types::Result<Arc<Index>> {
    let p = ArchiveProvider::new(DebFormat::default(), limits);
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
    assert!(e.to_string().contains(needle), "{e}");
    assert!(e.to_string().contains("Debian package: "), "{e}");
}

fn names(i: &Index, dir: &str) -> Vec<String> {
    let id = match dir {
        "" => ROOT,
        d => i.lookup(&UnixPathBuf::new(d).unwrap(), true).unwrap(),
    };
    let all = i.children(id).unwrap();
    all.map(|(n, _)| n.to_owned()).collect()
}

/// A file of the index, by its path.
fn file<'a>(i: &'a Index, path: &str) -> duet_archive::FileMember<'a, TarData> {
    let id = i.lookup(&UnixPathBuf::new(path).unwrap(), true);
    i.file(id.unwrap_or_else(|e| panic!("{path}: {e:?}")))
        .unwrap()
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
async fn a_package_shows_its_two_halves_and_the_rest() {
    let mut data = TarW::new();
    data.raw(&{
        let mut b = block(b"./", 0, b'5', b"");
        b[100..107].copy_from_slice(b"0000750");
        seal(&mut b);
        b
    });
    data.dir("./usr/").file("./usr/x", b"X");
    data.symlink("./abs", "/usr/x");
    data.symlink("./usr/abs", "/usr/x");
    data.symlink("./usr/rel", "../usr/x");
    // `..` ends at `/` too: neither leads to the package's scripts.
    data.symlink("./out", "../control/control");
    data.symlink("./usr/out", "../../../control/control");
    data.symlink("./nowhere", "../control/postinst");
    data.dir("./control/")
        .file("./control/control", b"installed");
    let bytes = members(&[
        (b"debian-binary".to_vec(), b"2.0\n".to_vec()),
        (b"control.tar".to_vec(), control_tar()),
        (b"data.tar".to_vec(), data.finish()),
        (b"_gpgorigin".to_vec(), b"signature".to_vec()),
    ]);
    let w = World::plain();
    w.remote.put("/d.deb", &bytes);
    let root = nested("deb", vp("sftp://host/d.deb"));
    let k = keep(w, &root).await;
    let fs = &*k.world.vfs;
    for (path, want) in [
        ("debian-binary", "2.0\n"),
        ("_gpgorigin", "signature"),
        ("control/control", "Package: demo\n"),
        ("data/usr/x", "X"),
        // As installed: `/` is the package's `data`.
        ("data/abs", "X"),
        ("data/usr/abs", "X"),
        ("data/usr/rel", "X"),
        ("data/out", "installed"),
        ("data/usr/out", "installed"),
    ] {
        assert_eq!(
            read(fs, &below(&root, path)).await,
            want.as_bytes(),
            "{path}"
        );
    }
    let e = fs.stat(&below(&root, "data/nowhere"), true).await;
    assert_eq!(e.unwrap_err().kind(), ErrorKind::NotFound);
    let m = fs.stat(&below(&root, "data"), false).await.unwrap();
    assert_eq!((m.kind, m.mode), (EntryKind::Directory, Some(0o750)));
    assert_eq!(m.modified.unwrap().secs, 0o14_524_770_000);
    assert_eq!(k.lease.hidden_members(), 0);
}

#[test]
fn a_package_is_told_from_any_other_ar_archive() {
    let f = Formats::builtin();
    let d = deb((Comp::Gz, &control_tar()), (Comp::Gz, &control_tar()));
    assert_eq!(f.detect(&d, None), Some("deb"));
    assert_eq!(f.detect(&d[..68], Some("lib.a")), Some("deb"));
    assert_eq!(
        f.detect(&ar_gnu(&[(b"a.o", b"x")]), Some("x.deb")),
        Some("ar")
    );
    assert_eq!(f.detect(b"", Some("x.deb")), Some("deb"));
}

/// Both halves have a member at the same place of their own stream. A
/// decoder or a spilled file of one is never used for the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_halves_are_not_mixed_up() {
    let tar = |seed| {
        let mut w = TarW::new();
        w.file("big", &pattern(3 << 20, seed));
        w.file("second", &pattern(2 << 20, seed + 10));
        w.finish()
    };
    let bytes = deb((Comp::Zst, &tar(1)), (Comp::Zst, &tar(2)));
    let w = World::plain();
    w.remote.put("/d.deb", &bytes);
    let root = nested("deb", vp("sftp://host/d.deb"));
    let k = keep(w, &root).await;
    // Twice: the second time from the pool and the spill cache.
    for _ in 0..3 {
        let mut tasks = Vec::new();
        for (half, seed) in [("control", 1), ("data", 2)] {
            for (name, len, seed) in [("big", 3 << 20, seed), ("second", 2 << 20, seed + 10)] {
                let fs = k.world.vfs.clone();
                let p = below(&root, &format!("{half}/{name}"));
                tasks.push(tokio::spawn(async move {
                    let mut r = fs.open_read(&p).await.unwrap();
                    let want = pattern(len, seed);
                    for from in [1 << 20, 0] {
                        r.seek(std::io::SeekFrom::Start(from as u64)).await.unwrap();
                        let mut v = Vec::new();
                        r.read_to_end(&mut v).await.unwrap();
                        assert!(v == want[from..], "{p} from {from}");
                    }
                }));
            }
        }
        for t in tasks {
            t.await.unwrap();
        }
    }
}

/// The same, one after the other with everything in the open: the spill
/// cache is asked for members by a key of both streams.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn members_at_the_same_place_have_different_keys() {
    let tar = |seed| {
        let mut w = TarW::new();
        w.file("f", &pattern(3 << 20, seed));
        w.finish()
    };
    let bytes = deb((Comp::Zst, &tar(1)), (Comp::Zst, &tar(2)));
    let src = raw_source(&bytes);
    let i = parse(&bytes).await;
    let (a, b) = (file(&i, "/control/f"), file(&i, "/data/f"));
    assert_eq!(a.data.offset, b.data.offset);
    let format = DebFormat::default();
    assert_ne!(format.locality(a.data), format.locality(b.data));
    let state = TarState::default();
    for (m, seed) in [(a.clone(), 1), (b, 2), (a.clone(), 1)] {
        let mut r = format.open_member(&src, &state, m).await.unwrap();
        let mut start = vec![0; 1 << 20];
        r.read_exact(&mut start).await.unwrap();
        assert!(start == pattern(3 << 20, seed)[..1 << 20]);
    }
    // `/control/f` was left a megabyte in: its decoder would do for this
    // place, if it were the same stream's.
    assert!(state.idle_decoders() > 0);
    let b = file(&i, "/data/f");
    let state = TarState::default();
    for (m, seed, from) in [(a, 1, 0), (b, 2, 2 << 20)] {
        let mut r = format.open_member(&src, &state, m).await.unwrap();
        r.seek(std::io::SeekFrom::Start(from as u64)).await.unwrap();
        let mut got = vec![0; 1000];
        r.read_exact(&mut got).await.unwrap();
        assert!(got == pattern(3 << 20, seed)[from..from + 1000]);
    }
}

/// The tars are read once to be listed, and a file from the nearest point.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_are_read_from_a_checkpoint_not_from_the_start() {
    let mut w = TarW::new();
    for i in 0..20 {
        w.file(&format!("f{i}"), &pattern(1 << 20, i));
    }
    let bytes = deb((Comp::Gz, &control_tar()), (Comp::Gz, &w.finish()));
    let src = raw_source(&bytes);
    let i = parse(&bytes).await;
    let format = DebFormat::default();
    let state = TarState::default();
    let last = file(&i, "/data/f19");
    let mut r = format
        .open_member(&src, &state, last.clone())
        .await
        .unwrap();
    let mut v = Vec::new();
    r.read_to_end(&mut v).await.unwrap();
    assert!(v == pattern(1 << 20, 19));
    let decoded = last.data.seek.decoded_bytes();
    assert!(decoded < 4 << 20, "{decoded} bytes");
    // The index knows the memory of both streams' checkpoints.
    assert!(format.locator_bytes(&i) > 32 * 1024 * 10);
}

// ------------------------------------------------------------ dpkg-deb

#[tokio::test]
async fn packages_made_by_dpkg_deb() {
    if Command::new("dpkg-deb").arg("--version").output().is_err() {
        let required = std::env::var_os("DUET_REQUIRE_IMAGE_TOOLS").is_some();
        assert!(!required, "dpkg-deb is not installed");
        eprintln!("SKIPPED packages_made_by_dpkg_deb: dpkg-deb is not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    let doc = tree.join("usr/share/doc/demo");
    std::fs::create_dir_all(tree.join("DEBIAN")).unwrap();
    std::fs::create_dir_all(&doc).unwrap();
    let control = "Package: demo\nVersion: 1.0\nArchitecture: all\n\
                   Maintainer: Nobody <nobody@example.org>\nDescription: a test\n";
    std::fs::write(tree.join("DEBIAN/control"), control).unwrap();
    let long = "l".repeat(150);
    let data = pattern(700_000, 5);
    std::fs::write(doc.join("read me"), &data).unwrap();
    std::fs::write(doc.join(&long), b"long").unwrap();
    std::os::unix::fs::symlink("/usr/share/doc/demo/read me", tree.join("usr/link")).unwrap();
    for z in ["none", "gzip", "xz", "zstd"] {
        let file = dir.path().join(format!("{z}.deb"));
        let out = Command::new("dpkg-deb")
            .args(["--root-owner-group", "--build", &format!("-Z{z}")])
            .args([&tree, &file])
            .output()
            .unwrap();
        if !out.status.success() {
            // An older one without zstd.
            eprintln!("SKIPPED dpkg-deb -Z{z}: {out:?}");
            continue;
        }
        let w = World::plain();
        w.remote.put("/d.deb", &std::fs::read(&file).unwrap());
        let root = nested("deb", vp("sftp://host/d.deb"));
        let k = keep(w, &root).await;
        let fs = &*k.world.vfs;
        let got = read(fs, &below(&root, "control/control")).await;
        assert_eq!(got, control.as_bytes(), "{z}");
        assert!(
            read(fs, &below(&root, "data/usr/link")).await == data,
            "{z}"
        );
        let p = below(&root, &format!("data/usr/share/doc/demo/{long}"));
        assert_eq!(read(fs, &p).await, b"long", "{z}");
        assert_eq!(k.lease.hidden_members(), 0);
    }
}

/// A package in an encrypted archive leaves nothing of its files on disk.
#[tokio::test]
async fn nothing_confidential_is_spilled() {
    let mut data = TarW::new();
    for i in 0..8 {
        data.file(&format!("./f{i}"), &pattern(3 << 20, i));
    }
    // One frame, as dpkg writes it: read from the start each time.
    let bytes = members(&[
        (b"debian-binary".to_vec(), b"2.0\n".to_vec()),
        (b"control.tar.zst".to_vec(), zst(&control_tar())),
        (b"data.tar.zst".to_vec(), zst(&data.finish())),
    ]);
    for confidential in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let mut src = raw_source(&bytes);
        let space = ScratchSpace::standalone(tmp.path().join("mounts"), None);
        src.options.scratch = Some(space);
        src.confidential = confidential;
        let format = DebFormat {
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
        let m = file(&i, "/data/f1");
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

/// Another package of the same size in its place: the old one's places are
/// not looked for in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_package_replaced_while_open_is_not_read() {
    let package = |names: [&str; 2]| {
        let mut w = TarW::new();
        for (n, name) in names.iter().enumerate() {
            w.file(name, &[b'x' + n as u8; 3000]);
        }
        deb((Comp::Gz, &control_tar()), (Comp::Gz, &w.finish()))
    };
    let w = World::plain();
    let path = w.dir.path().join("d.deb");
    std::fs::write(&path, package(["a", "b"])).unwrap();
    let on_disk = VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap());
    let a = below(&nested("deb", on_disk), "data/a");
    let old = w.table.mount(a.mount(), "tab").await.unwrap();
    assert_eq!(read(&**old.fs(), &a).await, [b'x'; 3000]);
    let new = path.with_extension("new");
    std::fs::write(&new, package(["b", "a"])).unwrap();
    std::fs::rename(&new, &path).unwrap();
    let e = match old.fs().open_read(&a).await {
        Ok(mut r) => r
            .read_to_end(&mut Vec::new())
            .await
            .unwrap_err()
            .to_string(),
        Err(e) => e.to_string(),
    };
    assert!(e.contains("the archive changed"), "{e}");
    assert!(!w.table.refresh(&old).await.unwrap());
    let new = w.table.mount(a.mount(), "tab").await.unwrap();
    assert_eq!(read(&**new.fs(), &a).await, [b'y'; 3000]);
}

// ------------------------------------------------------------ hostile

#[tokio::test]
async fn names_cannot_leave_their_half() {
    let mut data = TarW::new();
    data.file("../control/control", b"fake");
    data.file("/etc/passwd", b"fake");
    data.file("a/../../control/x", b"fake");
    data.file("ok", b"");
    data.hardlink("hard", "../control/control");
    data.hardlink("hard2", "control");
    let i = parse(&deb((Comp::Gz, &control_tar()), (Comp::Xz, &data.finish()))).await;
    assert_eq!(names(&i, ""), ["control", "data", "debian-binary"]);
    assert_eq!(names(&i, "/data"), ["ok"]);
    assert_eq!(names(&i, "/control"), ["control"]);
    let reasons: Vec<_> = i.rejected().iter().map(|r| r.reason.clone()).collect();
    use RejectReason::*;
    assert_eq!(
        reasons,
        [Traversal, Absolute, Traversal, BadLinkTarget, BadLinkTarget]
    );
    assert_eq!(file(&i, "/control/control").size, 14);
}

#[tokio::test]
async fn members_that_pose_as_the_halves_lose() {
    let tar = control_tar();
    let good = |name: &str| (name.as_bytes().to_vec(), tar.clone());
    let version = (b"debian-binary".to_vec(), b"2.0\n".to_vec());
    let i = parse(&members(&[
        version.clone(),
        (b"data".to_vec(), b"not the files".to_vec()),
        good("control.tar"),
        good("data.tar"),
        (b"control".to_vec(), b"not the scripts".to_vec()),
        (b"../../x".to_vec(), b"x".to_vec()),
        (b"data/bin/evil".to_vec(), b"x".to_vec()),
        (b"control/prerm/".to_vec(), b"x".to_vec()),
        (b"#1/20".to_vec(), b"a name of 20 bytes..".to_vec()),
        (b"data.tar.lzma".to_vec(), b"no decoder".to_vec()),
    ]))
    .await;
    assert_eq!(
        names(&i, ""),
        ["control", "data", "data.tar.lzma", "debian-binary"]
    );
    for half in ["/data", "/control"] {
        assert_eq!(names(&i, half), ["control"]);
    }
    assert_eq!(i.rejected_total(), 6);

    fatal(
        &members(&[
            version.clone(),
            good("control.tar"),
            good("data.tar"),
            good("data.tar"),
        ]),
        "a second data.tar",
    )
    .await;
    fatal(
        &members(&[version.clone(), good("data.tar")]),
        "it has no control.tar",
    )
    .await;
    fatal(
        &members(&[version, good("control.tar")]),
        "it has no data.tar",
    )
    .await;
}

#[tokio::test]
async fn damaged_packages_are_refused() {
    let whole = deb((Comp::Gz, &control_tar()), (Comp::Zst, &control_tar()));
    for cut in 0..whole.len() - 1 {
        let e = parse_with(&whole[..cut], ArchiveLimits::DEFAULT).await;
        assert!(e.is_err(), "cut at {cut}");
    }
    // The half is as long as its member, not as the package: what is
    // behind it is never decoded.
    let tar = control_tar();
    let mut two = members(&[
        (b"debian-binary".to_vec(), vec![]),
        (b"control.tar".to_vec(), tar.clone()),
        (b"data.tar".to_vec(), tar.clone()),
    ]);
    let size_at = 8 + 60 + 48;
    two[size_at..size_at + 10].copy_from_slice(b"1000      ");
    fatal(&two, "").await;
    let e = |bytes: Vec<u8>| async move { fatal(&bytes, "data.tar").await };
    e(members(&[
        (b"debian-binary".to_vec(), vec![]),
        (b"control.tar".to_vec(), tar.clone()),
        (
            b"data.tar.xz".to_vec(),
            b"\xfd7zXZ\0 and nothing more".to_vec(),
        ),
    ]))
    .await;
    let mut lies = whole.clone();
    // `debian-binary` has four bytes here.
    let size_at = size_at + 4;
    lies[size_at..size_at + 10].copy_from_slice(b"9999999999");
    fatal(&lies, "only").await;
    lies[size_at..size_at + 10].copy_from_slice(b"-1        ");
    fatal(&lies, "bad size").await;
}

#[tokio::test]
async fn bombs_and_floods_are_refused() {
    let mut w = TarW::new();
    w.file("zeros", &vec![0; 80 << 20]);
    let bomb = deb((Comp::Gz, &control_tar()), (Comp::Zst, &w.finish()));
    fatal(&bomb, "bomb").await;
    let limits = ArchiveLimits {
        max_members: 50,
        ..ArchiveLimits::DEFAULT
    };
    let mut flood = vec![(b"debian-binary".to_vec(), vec![])];
    flood.extend((0..60).map(|i| (format!("_{i}").into_bytes(), vec![])));
    let e = parse_with(&members(&flood), limits).await.unwrap_err();
    assert!(e.message().contains("50 entries"), "{e}");
    // The members of both halves count together.
    let mut w = TarW::new();
    for i in 0..30 {
        w.file(&format!("{i}"), b"");
    }
    let tar = w.finish();
    let both = deb((Comp::Gz, &tar), (Comp::Gz, &tar));
    let e = parse_with(&both, limits).await.unwrap_err();
    assert!(e.message().contains("50 entries"), "{e}");
}

#[tokio::test]
async fn a_cancelled_open_stops() {
    let bytes = deb((Comp::Gz, &control_tar()), (Comp::Gz, &control_tar()));
    let mut src = raw_source(&bytes);
    src.options.cancel = CancelToken::new();
    src.options.cancel.cancel();
    let p = ArchiveProvider::new(DebFormat::default(), ArchiveLimits::DEFAULT);
    let e = TypedProvider::open_index(&p, &src).await;
    assert_eq!(e.map(|_| ()).unwrap_err().kind(), ErrorKind::Retryable);
}

#[tokio::test]
async fn cancelling_stops_in_the_middle_of_a_half() {
    let mut w = TarW::new();
    w.file("big", &pattern(4 << 20, 1));
    let tar = w.finish();
    for comp in [Comp::Gz, Comp::Xz, Comp::Zst, Comp::Bz2] {
        let bytes = deb((Comp::Gz, &control_tar()), (comp, &tar));
        let mem = MemFs::new();
        mem.put("/t.deb", &bytes);
        let mut src = source(mem.clone(), "/t.deb", "deb");
        src.fs = Arc::new(CancelAfter {
            inner: mem,
            token: src.options.cancel.clone(),
            after: bytes.len() as u64 / 3,
        });
        let p = ArchiveProvider::new(DebFormat::default(), ArchiveLimits::DEFAULT);
        let e = TypedProvider::open_index(&p, &src).await;
        assert_eq!(e.map(|_| ()).unwrap_err().kind(), ErrorKind::Retryable);
    }
}
