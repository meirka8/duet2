// SPDX-License-Identifier: MIT
//! What browsing asks of the framework beyond the filesystem itself
//! (Phase 6 plan B5): self-extracting archives are recognised by their
//! content, a mount says how many members it hides, and a slow open
//! reports how far it is.

mod common;
mod sevenz_support;
mod tar_util;
mod zip_support;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use common::*;
use duet_archive::Formats;
use duet_types::{Caps, ErrorKind, Result, Timestamp, UnixPathBuf, VPath, VfsError};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{MountOptions, OpenPhase, OpenProgress};
use duet_vfs::{FileSystem, LocalFs};
use tar_util::{Comp, TarW, compress, pattern};
use tokio::io::AsyncReadExt;
use zip_support::*;

async fn detect(fs: &MemFs, name: &str, bytes: &[u8]) -> Option<&'static str> {
    fs.put(name, bytes);
    let p = vp(&format!("file://{name}"));
    Formats::builtin().detect_at(fs, &p).await.unwrap()
}

fn stub(magic: &[u8]) -> Vec<u8> {
    let mut v = magic.to_vec();
    v.extend(pattern(100_000, 7));
    v
}

// ------------------------------------------------------------ detection

#[tokio::test]
async fn self_extracting_zips_are_recognised_and_open() {
    let members = [M::file("a.txt", "one"), M::file("d/b.txt", "two")];
    for magic in [&b"MZ\x90\x00"[..], b"\x7fELF\x02\x01"] {
        for (adjust, zip64, comment, trailing) in [
            (false, false, &b""[..], &b""[..]),
            (true, false, b"a comment", b""),
            (false, true, b"", b""),
            (true, true, b"", b""),
            // An Authenticode signature is appended after the zip.
            (false, false, b"", &[0x30; 5000]),
        ] {
            let bytes = zip_with(
                &members,
                &Opts {
                    prefix: stub(magic),
                    adjust,
                    zip64,
                    comment: comment.to_vec(),
                    trailing: trailing.to_vec(),
                    ..Opts::default()
                },
            );
            let what = format!("{magic:?} adjust={adjust} zip64={zip64}");
            let mem = MemFs::new();
            for name in ["/setup.exe", "/setup", "/setup.a"] {
                assert_eq!(
                    detect(&mem, name, &bytes).await,
                    Some("zip"),
                    "{what} {name}"
                );
            }
            // What detection promises, the parser keeps.
            let w = World::plain();
            w.remote.put("/setup.exe", &bytes);
            let root = nested("zip", vp("sftp://host/setup.exe"));
            let member = root.join("a.txt").unwrap();
            assert_eq!(w.vfs.stat(&member, false).await.unwrap().size, 3, "{what}");
        }
    }
}

#[tokio::test]
async fn a_program_that_only_mentions_zip_is_not_an_archive() {
    let mem = MemFs::new();
    assert_eq!(detect(&mem, "/plain.exe", &stub(b"MZ")).await, None);
    assert_eq!(detect(&mem, "/tiny", b"MZ").await, None);
    assert_eq!(detect(&mem, "/tiny2", b"\x7fELF").await, None);

    // The end record's signature in the program's data, with whatever
    // follows it, and a record that points at no directory.
    let mut mentions = stub(b"\x7fELF");
    mentions.extend_from_slice(b"PK\x05\x06");
    mentions.extend(pattern(500, 3));
    assert_eq!(detect(&mem, "/unzip", &mentions).await, None);
    let mut points_nowhere = stub(b"MZ");
    let size = points_nowhere.len() as u32;
    points_nowhere.extend_from_slice(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
    points_nowhere.extend_from_slice(&100u32.to_le_bytes());
    points_nowhere.extend_from_slice(&(size - 100).to_le_bytes());
    points_nowhere.extend_from_slice(&[0, 0]);
    assert_eq!(detect(&mem, "/lies.exe", &points_nowhere).await, None);

    // Not a program: the end is not looked at.
    let text = zip_with(
        &[M::file("a", "x")],
        &Opts {
            prefix: b"#!/bin/sh\n".to_vec(),
            ..Opts::default()
        },
    );
    assert_eq!(detect(&mem, "/script.sh", &text).await, None);
}

#[tokio::test]
async fn a_program_that_cannot_be_seeked_cheaply_is_not_read_to_its_end() {
    let bytes = zip_with(
        &[M::file("a", "x")],
        &Opts {
            prefix: stub(b"MZ"),
            ..Opts::default()
        },
    );
    for caps in [Caps::empty(), Caps::RANDOM_READ] {
        let mem = MemFs::new().with_caps(caps);
        assert_eq!(detect(&mem, "/setup.exe", &bytes).await, None, "{caps:?}");
        assert_eq!(detect(&mem, "/setup.zip", &bytes).await, Some("zip"));
    }
}

/// The panel tells the two apart by the kind (`duet-ui`, `archives.rs`):
/// "password-protected" against "can't be opened".
#[tokio::test]
async fn an_archive_with_encrypted_names_is_not_a_damaged_one() {
    let whole = sevenz_support::fixture("names.7z");
    let mem = MemFs::new();
    assert_eq!(detect(&mem, "/a.7z", &whole).await, Some("sevenz"));
    let w = World::plain();
    w.remote.put("/a.7z", &whole);
    let mut damaged = whole.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 1;
    w.remote.put("/damaged.7z", &damaged);
    for (name, kind) in [
        ("a.7z", ErrorKind::NeedsPassword),
        ("damaged.7z", ErrorKind::Fatal),
    ] {
        let root = nested("sevenz", vp(&format!("sftp://host/{name}")));
        let e = w.table.mount(root.mount(), "tab").await;
        let e = e.map(|_| ()).unwrap_err();
        assert_eq!(e.kind(), kind, "{name}: {e}");
        if kind == ErrorKind::NeedsPassword {
            // Whom the password is for.
            assert_eq!(e.path().unwrap().mount(), root.mount());
        }
    }
}

// ------------------------------------------------------------ hidden members

#[tokio::test]
async fn a_lease_says_how_many_members_are_hidden() {
    let w = World::plain();
    w.remote.put(
        "/bad.zip",
        &zip(&[
            M::file("ok.txt", "1"),
            M::file("../escape", "2"),
            M::file("/etc/passwd", "3"),
            M::file("ok.txt", "4"),
        ]),
    );
    w.remote.put("/good.zip", &zip(&[M::file("ok.txt", "1")]));
    let bad = nested("zip", vp("sftp://host/bad.zip"));
    let good = nested("zip", vp("sftp://host/good.zip"));
    let lease = w.table.mount(bad.mount(), "tab").await.unwrap();
    let hidden = lease.hidden_members();
    assert!(hidden >= 2, "{hidden}");
    assert_eq!(lease.clone_as("viewer").hidden_members(), hidden);
    drop(lease);
    // From the cached index too.
    let again = w.table.mount(bad.mount(), "tab").await.unwrap();
    assert_eq!(again.hidden_members(), hidden);
    let lease = w.table.mount(good.mount(), "tab").await.unwrap();
    assert_eq!(lease.hidden_members(), 0);
}

// ------------------------------------------------------------ progress

fn progress() -> (OpenProgress, MountOptions) {
    let p = OpenProgress::new();
    let options = MountOptions {
        progress: Some(p.clone()),
        ..MountOptions::default()
    };
    (p, options)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_a_compressed_tar_reports_its_compressed_bytes() {
    let mut t = TarW::new();
    for i in 0..20 {
        t.file(&format!("f{i}"), &pattern(50_000, i));
    }
    let bytes = compress(Comp::Gz, &t.finish());
    let w = World::plain();
    w.remote.put("/a.tar.gz", &bytes);
    let root: VPath = nested("tar", vp("sftp://host/a.tar.gz"));
    let (p, options) = progress();
    let lease = w
        .table
        .mount_with(root.mount(), "tab", options)
        .await
        .unwrap();
    let end = p.get().expect("a tar reports");
    assert_eq!(end.phase, OpenPhase::Reading);
    assert_eq!(end.total, bytes.len() as u64);
    assert!(end.done > end.total / 2 && end.done <= end.total, "{end:?}");

    // Already open: nothing to report.
    let (p, options) = progress();
    let _second = w
        .table
        .mount_with(root.mount(), "tab", options)
        .await
        .unwrap();
    assert_eq!(p.get(), None);
    drop(lease);
}

#[tokio::test]
async fn copying_a_container_locally_reports_the_copy() {
    let remote = MemFs::new().with_caps(Caps::empty());
    let bytes = zip(&[M::file("a", pattern(3_000_000, 1))]);
    remote.put("/a.zip", &bytes);
    let w = World::new(remote, duet_archive::ArchiveLimits::DEFAULT);
    let root = nested("zip", vp("sftp://host/a.zip"));
    let (p, options) = progress();
    let lease = w
        .table
        .mount_with(root.mount(), "tab", options)
        .await
        .unwrap();
    assert!(w.table.live()[0].spilled);
    let end = p.get().unwrap();
    // Zip itself reports nothing after the copy.
    assert_eq!(end.phase, OpenPhase::Copying);
    assert_eq!(
        (end.done, end.total),
        (bytes.len() as u64, bytes.len() as u64)
    );
    drop(lease);
}

// ------------------------------------------------------- special files

fn mkfifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo must be runnable");
    assert!(status.success(), "mkfifo {}", path.display());
}

fn local(path: &Path) -> VPath {
    VPath::local(UnixPathBuf::from_os_lossy(path.as_os_str()).unwrap())
}

/// What is not a regular file is no archive, whatever it is called, and
/// asking neither blocks (a FIFO nobody writes to) nor reads (a device).
#[test]
fn a_fifo_a_device_and_a_directory_are_not_archives() {
    let (tx, rx) = std::sync::mpsc::channel();
    // `LocalFs` blocks its thread, so a hang can only be seen from another.
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let w = World::plain();
            let at = |n: &str| w.dir.path().join(n);
            mkfifo(&at("pipe.zip"));
            std::os::unix::fs::symlink(at("pipe.zip"), at("to-pipe.zip")).unwrap();
            std::os::unix::fs::symlink("/dev/zero", at("zero.zip")).unwrap();
            std::fs::create_dir(at("dir.zip")).unwrap();
            std::fs::write(at("real"), zip(&[M::file("a", "b")])).unwrap();
            std::os::unix::fs::symlink(at("real"), at("to-real")).unwrap();
            let formats = Formats::builtin();
            for (name, want) in [
                ("pipe.zip", None),
                ("dir.zip", None),
                ("zero.zip", None),
                ("to-pipe.zip", None),
                ("real", Some("zip")),
                ("to-real", Some("zip")),
            ] {
                let p = local(&at(name));
                let fss: [&dyn FileSystem; 2] = [&LocalFs, &*w.vfs];
                for fs in fss {
                    let got = formats.detect_at(fs, &p).await;
                    tx.send((name, want, fs.scheme(), got)).unwrap();
                }
            }
        });
    });
    for _ in 0..12 {
        let (name, want, fs, got) = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("detection hangs (or panicked)");
        assert_eq!(got.unwrap(), want, "{name} through {fs}");
    }
}

// ------------------------------------- a container changed under a mount

fn ctime(path: &Path) -> (i64, i64) {
    let m = std::fs::metadata(path).unwrap();
    (m.ctime(), m.ctime_nsec())
}

/// Repeats `change` until the kernel's clock has moved on enough for it to
/// show in the file's ctime.
fn until_ctime_moves(path: &Path, change: impl Fn()) {
    let before = ctime(path);
    while ctime(path) == before {
        change();
    }
}

#[derive(Clone, Copy, Debug)]
enum Change {
    RenamedOver,
    InPlace,
    /// The same size and mtime afterwards: only the ctime tells.
    InPlaceMtimeRestored,
}

fn change(file: &Path, how: Change, bytes: &[u8]) {
    let mtime = std::fs::metadata(file).unwrap().modified().unwrap();
    until_ctime_moves(file, || match how {
        Change::RenamedOver => {
            let new = file.with_extension("new");
            std::fs::write(&new, bytes).unwrap();
            std::fs::rename(&new, file).unwrap();
        }
        Change::InPlace | Change::InPlaceMtimeRestored => {
            std::fs::write(file, bytes).unwrap();
            if let Change::InPlaceMtimeRestored = how {
                let f = std::fs::File::options().write(true).open(file).unwrap();
                f.set_modified(mtime).unwrap();
            }
        }
    });
}

async fn read_all(fs: &dyn FileSystem, p: &VPath) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    let mut r = fs.open_read(p).await?;
    r.read_to_end(&mut v).await.map_err(VfsError::from_io)?;
    Ok(v)
}

/// One archive in two versions of the same size: the members swap places,
/// so an index of one reads the other's bytes from the other.
fn two_versions(scheme: &str) -> (Vec<u8>, Vec<u8>) {
    let version = |names: [&str; 2]| {
        let (x, y) = (vec![b'x'; 3000], vec![b'y'; 3000]);
        if scheme == "ar" {
            ar_gnu(&[(names[0].as_bytes(), &x), (names[1].as_bytes(), &y)])
        } else {
            let mut t = TarW::new();
            t.file(names[0], &x).file(names[1], &y);
            t.finish()
        }
    };
    let (old, new) = (version(["a", "b"]), version(["b", "a"]));
    assert_eq!(old.len(), new.len());
    (old, new)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_on_a_replaced_container_fails_its_reads_and_refresh_recovers() {
    for scheme in ["ar", "tar"] {
        let (one, two) = two_versions(scheme);
        for how in [
            Change::RenamedOver,
            Change::InPlace,
            Change::InPlaceMtimeRestored,
        ] {
            let what = format!("{scheme} {how:?}");
            let w = World::plain();
            let file = w.dir.path().join("c");
            std::fs::write(&file, &one).unwrap();
            let a = nested(scheme, local(&file)).join("a").unwrap();
            let old = w.table.mount(a.mount(), "tab").await.unwrap();
            assert!(read_all(&**old.fs(), &a).await.unwrap() == [b'x'; 3000]);

            change(&file, how, &two);
            assert!(!w.table.is_current(&old).await.unwrap(), "{what}");
            for retired in [false, true] {
                let e = read_all(&**old.fs(), &a).await.expect_err(&what);
                assert_eq!(e.kind(), ErrorKind::Retryable, "{what} {retired}");
                assert!(e.to_string().contains("the archive changed"), "{what}: {e}");
                // The tree itself is the old one, and still answers.
                assert_eq!(old.fs().stat(&a, false).await.unwrap().size, 3000);
                assert!(!w.table.refresh(&old).await.unwrap(), "{what}");
            }
            let new = w.table.mount(a.mount(), "tab").await.unwrap();
            assert!(read_all(&**new.fs(), &a).await.unwrap() == [b'y'; 3000]);
            assert!(w.table.refresh(&new).await.unwrap(), "{what}");
        }
    }
}

/// The index kept after a teardown must not serve a container rewritten
/// since, or "a" would return the bytes of "b".
#[tokio::test(flavor = "multi_thread")]
async fn a_cached_index_is_not_reused_after_a_rewrite_that_restores_the_mtime() {
    for scheme in ["ar", "tar"] {
        let (one, two) = two_versions(scheme);
        let w = World::plain();
        let file = w.dir.path().join("c");
        std::fs::write(&file, &one).unwrap();
        let a = nested(scheme, local(&file)).join("a").unwrap();
        assert!(read_all(&*w.vfs, &a).await.unwrap() == [b'x'; 3000]);
        assert_eq!(w.table.cached_indexes(), 1);
        change(&file, Change::InPlaceMtimeRestored, &two);
        assert!(read_all(&*w.vfs, &a).await.unwrap() == [b'y'; 3000]);
    }
}

/// A chmod or a rename there and back leaves the bytes alone but moves the
/// ctime, so it counts as a change: one refresh, and everything reads.
#[tokio::test(flavor = "multi_thread")]
async fn refresh_recovers_from_a_chmod_and_from_a_rename_there_and_back() {
    let (bytes, _) = two_versions("tar");
    let w = World::plain();
    let file = w.dir.path().join("c");
    std::fs::write(&file, &bytes).unwrap();
    let a = nested("tar", local(&file)).join("a").unwrap();
    let mut tab = w.table.mount(a.mount(), "tab").await.unwrap();
    let chmod = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&file, mode).unwrap();
    };
    let away = || {
        std::fs::rename(&file, file.with_extension("away")).unwrap();
        std::fs::rename(file.with_extension("away"), &file).unwrap();
    };
    let changes: [&dyn Fn(); 2] = [&|| chmod(0o600), &away];
    for touch in changes {
        until_ctime_moves(&file, touch);
        assert!(!w.table.refresh(&tab).await.unwrap());
        let e = read_all(&**tab.fs(), &a).await.expect_err("old lease");
        assert_eq!(e.kind(), ErrorKind::Retryable);
        tab = w.table.mount(a.mount(), "tab").await.unwrap();
        assert!(w.table.refresh(&tab).await.unwrap(), "settled at once");
        assert!(read_all(&**tab.fs(), &a).await.unwrap() == [b'x'; 3000]);
        assert_eq!(w.table.live().len(), 1, "the old mount went");
    }
}

/// A container that was copied locally is not looked at again: its old
/// lease goes on reading the old bytes.
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_on_a_replaced_container_that_was_copied_still_reads() {
    let (one, two) = two_versions("ar");
    let mem = MemFs::new().with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK);
    let w = World::new(mem, duet_archive::ArchiveLimits::DEFAULT);
    let a = w.remote_ar("c", &one).join("a").unwrap();
    let old = w.table.mount(a.mount(), "tab").await.unwrap();
    w.remote.put("/a/c", &two);
    assert!(!w.table.refresh(&old).await.unwrap());
    assert!(read_all(&**old.fs(), &a).await.unwrap() == [b'x'; 3000]);
    assert!(read_all(&*w.vfs, &a).await.unwrap() == [b'y'; 3000]);
}

// ------------------------------------------------- archives in archives

/// `levels` tars around a tar of `names[0]` (all x) and `names[1]` (all y).
/// Every inner container carries the same sub-second mtime whatever is in
/// it, and has nothing else to tell two versions apart by.
fn onion(names: [&str; 2], levels: usize) -> Vec<u8> {
    let mut t = TarW::new();
    t.file(names[0], &[b'x'; 3000])
        .file(names[1], &[b'y'; 3000]);
    let mut bytes = t.finish();
    for _ in 0..levels {
        let mut outer = TarW::new();
        outer.pax(&[("mtime", b"1700000000.123456789")]);
        outer.file("inner.tar", &bytes);
        bytes = outer.finish();
    }
    bytes
}

/// `a` in the innermost tar of an [`onion`] in `file`.
fn core(file: &Path, levels: usize) -> VPath {
    let mut root = nested("tar", local(file));
    for _ in 0..levels {
        root = nested("tar", root.join("inner.tar").unwrap());
    }
    root.join("a").unwrap()
}

/// The indexes kept of the inner archives go with the outer one's: the old
/// one would return the bytes of "b" for "a".
#[tokio::test(flavor = "multi_thread")]
async fn a_cached_inner_index_is_not_reused_after_the_outer_archive_changed() {
    for levels in [1, 2, 3] {
        let w = World::plain();
        let file = w.dir.path().join("o.tar");
        let (one, two) = (onion(["a", "b"], levels), onion(["b", "a"], levels));
        assert_eq!(one.len(), two.len());
        std::fs::write(&file, &one).unwrap();
        let a = core(&file, levels);
        assert!(read_all(&*w.vfs, &a).await.unwrap() == [b'x'; 3000]);
        assert_eq!(w.table.cached_indexes(), levels + 1);
        change(&file, Change::InPlace, &two);
        // The outer ones are parsed first, one at a time, by whoever looks
        // at them; the inner one is still to be found out.
        let outer = core(&file, 0).mount().clone();
        drop(w.table.mount(&outer, "tab").await.unwrap());
        assert!(
            read_all(&*w.vfs, &a).await.unwrap() == [b'y'; 3000],
            "{levels} level(s) deep: the old index was used"
        );
    }
}

/// Entering an unchanged inner archive again still parses nothing.
#[tokio::test(flavor = "multi_thread")]
async fn cached_inner_indexes_are_reused_while_nothing_changed() {
    let w = World::plain();
    let file = w.dir.path().join("o.tar");
    std::fs::write(&file, onion(["a", "b"], 2)).unwrap();
    let a = core(&file, 2);
    let mut first = None;
    for _ in 0..3 {
        let progress = OpenProgress::new();
        let options = MountOptions {
            progress: Some(progress.clone()),
            ..MountOptions::default()
        };
        let lease = w.table.mount_with(a.mount(), "tab", options).await.unwrap();
        assert!(read_all(&**lease.fs(), &a).await.unwrap() == [b'x'; 3000]);
        let read = progress.get().is_some();
        assert_eq!(read, first.is_none(), "parsed once, then never");
        first = Some(());
    }
}

/// An inner archive that is open while the outer one is rewritten reads
/// nothing wrong either: it fails until it is opened again.
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_on_an_inner_archive_fails_its_reads_once_the_outer_one_changed() {
    for levels in [1, 2] {
        let w = World::plain();
        let file = w.dir.path().join("o.tar");
        std::fs::write(&file, onion(["a", "b"], levels)).unwrap();
        let a = core(&file, levels);
        let old = w.table.mount(a.mount(), "tab").await.unwrap();
        assert!(read_all(&**old.fs(), &a).await.unwrap() == [b'x'; 3000]);
        change(&file, Change::InPlace, &onion(["b", "a"], levels));
        // Through the lease, and through the router (the same live mount).
        for fs in [old.fs(), &w.vfs] {
            let e = read_all(&**fs, &a).await.expect_err("an old reader");
            assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
        }
        assert!(!w.table.refresh(&old).await.unwrap());
        assert!(read_all(&*w.vfs, &a).await.unwrap() == [b'y'; 3000]);
        drop(old);
        assert!(read_all(&*w.vfs, &a).await.unwrap() == [b'y'; 3000]);
    }
}

// ------------------------------------------- a ctime that means nothing

fn drifting() -> World {
    let mem = MemFs::new().with_ctime(|n| Timestamp::new(1_700_000_000 + n as i64, 1));
    World::new(mem, duet_archive::ArchiveLimits::DEFAULT)
}

/// On a backend whose ctime moves with every `stat` an archive opens,
/// reads and stays current; a real change is still noticed.
#[tokio::test(flavor = "multi_thread")]
async fn a_ctime_that_moves_with_every_stat_is_not_a_change() {
    for scheme in ["ar", "tar"] {
        let (one, two) = two_versions(scheme);
        let w = drifting();
        w.remote.put("/c", &one);
        let a = nested(scheme, vp("sftp://host/c")).join("a").unwrap();
        let tab = w.table.mount(a.mount(), "tab").await.unwrap();
        for _ in 0..5 {
            assert!(read_all(&**tab.fs(), &a).await.unwrap() == [b'x'; 3000]);
            assert!(w.table.is_current(&tab).await.unwrap(), "{scheme}");
            assert!(w.table.refresh(&tab).await.unwrap(), "{scheme}");
        }
        w.remote.put("/c", &two);
        let e = read_all(&**tab.fs(), &a).await.expect_err("changed");
        assert_eq!(e.kind(), ErrorKind::Retryable);
        assert!(!w.table.refresh(&tab).await.unwrap());
        let tab = w.table.mount(a.mount(), "tab").await.unwrap();
        assert!(read_all(&**tab.fs(), &a).await.unwrap() == [b'y'; 3000]);
        assert!(w.table.refresh(&tab).await.unwrap());
    }
}

/// What `cp -p` does after it put the mtime back -- owner, mode -- moves
/// the ctime again, twice. That is no drift: the change is seen.
#[tokio::test(flavor = "multi_thread")]
async fn a_ctime_that_moves_a_little_longer_is_still_a_change() {
    let (bytes, _) = two_versions("tar");
    let moves = Arc::new(AtomicU64::new(u64::MAX));
    let from = moves.clone();
    let mem = MemFs::new().with_ctime(move |n| {
        let from = from.load(Ordering::SeqCst);
        Timestamp::new(1_700_000_000 + n.saturating_sub(from).min(3) as i64, 1)
    });
    let w = World::new(mem, duet_archive::ArchiveLimits::DEFAULT);
    w.remote.put("/c", &bytes);
    let a = nested("tar", vp("sftp://host/c")).join("a").unwrap();
    let tab = w.table.mount(a.mount(), "tab").await.unwrap();
    assert!(w.table.is_current(&tab).await.unwrap());
    // From the next `stat` on: moved, moved, moved, and then still.
    let next = w.remote.stats();
    moves.store(next - 1, Ordering::SeqCst);
    assert!(!w.table.is_current(&tab).await.unwrap());
}

/// A ctime on the move only while the archive is being opened -- `cp -a`
/// setting attributes, two files changing places -- is no drift either: it
/// is at rest when it is looked at again after the parse. The archive is
/// opened once more, and from then on a moved ctime counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_ctime_that_settles_during_the_open_is_not_called_drift() {
    let (bytes, _) = two_versions("tar");
    // The table and the archive each look four times before the parse.
    let mem = MemFs::new().with_ctime(|n| Timestamp::new(1_700_000_000 + n.min(9) as i64, 1));
    let w = World::new(mem, duet_archive::ArchiveLimits::DEFAULT);
    w.remote.put("/c", &bytes);
    let a = nested("tar", vp("sftp://host/c")).join("a").unwrap();
    let tab = w.table.mount(a.mount(), "tab").await.unwrap();
    let read = read_all(&**tab.fs(), &a).await.map(|v| v.len());
    let e = read.expect_err("the archive called it drift");
    assert_eq!(e.kind(), ErrorKind::Retryable);
    assert!(!w.table.refresh(&tab).await.unwrap(), "the table did");
    let tab = w.table.mount(a.mount(), "tab").await.unwrap();
    assert!(read_all(&**tab.fs(), &a).await.unwrap() == [b'x'; 3000]);
    assert!(w.table.refresh(&tab).await.unwrap());
}

/// Somebody changing the file's mode in a tight loop looks like a backend
/// whose ctime means nothing; but this one's meant something when the
/// archive was opened, so a rewrite with the time put back is seen.
#[tokio::test(flavor = "multi_thread")]
async fn a_ctime_kept_moving_after_the_open_does_not_hide_a_rewrite() {
    for scheme in ["ar", "tar"] {
        let (one, two) = two_versions(scheme);
        let moving = Arc::new(AtomicBool::new(false));
        let on = moving.clone();
        let mem = MemFs::new().with_ctime(move |n| {
            let n = if on.load(Ordering::SeqCst) { n } else { 0 };
            Timestamp::new(1_700_000_000 + n as i64, 1)
        });
        let w = World::new(mem, duet_archive::ArchiveLimits::DEFAULT);
        w.remote.put("/c", &one);
        let a = nested(scheme, vp("sftp://host/c")).join("a").unwrap();
        let tab = w.table.mount(a.mount(), "tab").await.unwrap();
        assert!(w.table.is_current(&tab).await.unwrap());

        moving.store(true, Ordering::SeqCst);
        w.remote.rewrite_quietly("/c", &two);
        let read = read_all(&**tab.fs(), &a).await.map(|v| v.len());
        let e = read.expect_err(scheme);
        assert_eq!(e.kind(), ErrorKind::Retryable, "{scheme}");
        assert!(!w.table.is_current(&tab).await.unwrap(), "{scheme}");
        assert!(!w.table.refresh(&tab).await.unwrap(), "{scheme}");
    }
}

// ------------------------------------------ two holders, two changes

/// Two tabs on one archive. The second reopens it after a first change;
/// the first, which only looks after another change, must not end up on
/// the second's mount: it refreshes, and mounts once.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_holder_gets_the_present_version_not_the_one_in_between() {
    for spilled in [false, true] {
        for levels in [0, 1, 2] {
            let what = format!("spilled {spilled}, {levels} level(s) deep");
            let mut mem = MemFs::new();
            if spilled {
                mem = mem.with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK);
            }
            let w = World::new(mem, duet_archive::ArchiveLimits::DEFAULT);
            let version = |fill: u8| {
                let mut t = TarW::new();
                t.file("a", &[fill; 3000]);
                (0..levels).fold(t.finish(), |bytes, _| {
                    let mut outer = TarW::new();
                    outer.file("inner.tar", &bytes);
                    outer.finish()
                })
            };
            w.remote.put("/c", &version(b'1'));
            let mut root = nested("tar", vp("sftp://host/c"));
            for _ in 0..levels {
                root = nested("tar", root.join("inner.tar").unwrap());
            }
            let a = root.join("a").unwrap();
            let first = w.table.mount(a.mount(), "first").await.unwrap();
            let second = w.table.mount(a.mount(), "second").await.unwrap();

            w.remote.put("/c", &version(b'2'));
            assert!(!w.table.refresh(&second).await.unwrap(), "{what}");
            let second = w.table.mount(a.mount(), "second").await.unwrap();
            assert!(read_all(&**second.fs(), &a).await.unwrap() == [b'2'; 3000]);

            w.remote.put("/c", &version(b'3'));
            assert!(!w.table.refresh(&first).await.unwrap(), "{what}");
            let first = w.table.mount(a.mount(), "first").await.unwrap();
            assert!(
                read_all(&**first.fs(), &a).await.expect(&what) == [b'3'; 3000],
                "{what}: not the present version"
            );
            assert!(w.table.refresh(&first).await.unwrap(), "{what}");
            // And the second joins the first instead of reopening again.
            assert!(!w.table.refresh(&second).await.unwrap(), "{what}");
            let second = w.table.mount(a.mount(), "second").await.unwrap();
            assert!(Arc::ptr_eq(first.fs(), second.fs()), "{what}");
        }
    }
}

/// Retiring an inner archive leaves the outer one alone, and an old lease
/// on the inner one keeps that open. If the outer one is what changed, the
/// inner one can be opened again all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_retired_inner_archive_opens_again_after_the_outer_one_changed() {
    for levels in [1, 2] {
        let w = World::plain();
        let file = w.dir.path().join("o.tar");
        std::fs::write(&file, onion(["a", "b"], levels)).unwrap();
        let a = core(&file, levels);
        let old = w.table.mount(a.mount(), "tab").await.unwrap();
        change(&file, Change::InPlace, &onion(["b", "a"], levels));
        assert!(w.table.retire(a.mount()));
        let new = w.table.mount(a.mount(), "tab").await.unwrap();
        assert!(read_all(&**new.fs(), &a).await.unwrap() == [b'y'; 3000]);
        assert!(w.table.is_current(&new).await.unwrap());
        let e = read_all(&**old.fs(), &a).await.expect_err("the old one");
        assert_eq!(e.kind(), ErrorKind::Retryable);
    }
}

// ------------------------------------------------- mounting, and a FIFO

/// Mounting and reading while the path keeps changing between the archive
/// and a FIFO nobody writes to: it fails, but never waits.
#[test]
fn mounting_never_waits_for_a_fifo_swapped_in() {
    let mut plain = TarW::new();
    plain.file("a", &[b'x'; 3000]);
    let plain = plain.finish();
    let archives = [
        (
            "zip",
            zip_with(&[M::file("a", [b'x'; 3000])], &Opts::default()),
        ),
        ("ar", ar_gnu(&[(b"a", &[b'x'; 3000])])),
        ("tar", compress(Comp::Gz, &plain)),
        ("tar", plain),
    ];
    for (scheme, bytes) in archives {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        std::fs::write(at("x"), bytes).unwrap();
        mkfifo(&at("other"));
        let a = nested(scheme, local(&at("x"))).join("a").unwrap();
        let reader = std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                let (mut opened, mut refused) = (0, 0);
                while opened < 500 || refused < 500 {
                    let w = World::plain();
                    match w.table.mount(a.mount(), "tab").await {
                        Ok(tab) => {
                            opened += 1;
                            for _ in 0..4 {
                                if let Ok(v) = read_all(&**tab.fs(), &a).await {
                                    assert!(v == [b'x'; 3000]);
                                }
                            }
                        }
                        Err(_) => refused += 1,
                    }
                }
            });
        });
        let start = std::time::Instant::now();
        while !reader.is_finished() {
            exchange(&at("x"), &at("other"));
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "{scheme}: an open waits for the FIFO"
            );
        }
        reader.join().unwrap();
    }
}

/// Swaps two names, with no moment at which either is missing.
fn exchange(a: &Path, b: &Path) {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE).unwrap();
}

// ------------------------------------------------------------ index size

/// What every format says its index takes, against what its members need
/// at the very least, and the cache's budget with real archives.
#[tokio::test]
async fn a_large_index_is_not_kept_after_the_last_lease() {
    let table = |bytes: u64| {
        let w = World::plain();
        let table = duet_vfs::MountTable::new(duet_vfs::MountTableConfig {
            index_cache_bytes: bytes,
            spill_root: None,
            ..Default::default()
        });
        table.register_root(sftp_root(), Arc::new(w.remote.clone()));
        duet_archive::register_builtin(&table, duet_archive::ArchiveLimits::DEFAULT).unwrap();
        (w, table)
    };
    let names: Vec<String> = (0..5000).map(|i| format!("dir/member-{i:05}")).collect();
    let mut tar = TarW::new();
    let mut ar = b"!<arch>\n".to_vec();
    for n in &names {
        tar.file(n, b"");
        ar.extend(
            format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                &n[4..],
                0,
                0,
                0,
                644,
                0
            )
            .bytes(),
        );
    }
    let tar = tar.finish();
    let members: Vec<M> = names.iter().map(|n| M::file(n, "")).collect();
    for (scheme, large) in [
        ("zip", zip_with(&members, &Opts::default())),
        ("tar", tar.clone()),
        ("tar", compress(Comp::Gz, &tar)),
        ("ar", ar),
    ] {
        // A node and a name each: 100 bytes are the least.
        let (w, all) = table(u64::MAX);
        w.remote.put("/large", &large);
        let id = nested(scheme, vp("sftp://host/large")).mount().clone();
        drop(all.mount(&id, "tab").await.unwrap());
        let size = all.cached_index_bytes();
        assert!((500_000..3_000_000).contains(&size), "{scheme}: {size}");

        let (w, tight) = table(size - 1);
        w.remote.put("/large", &large);
        w.remote
            .put("/small", &zip_with(&[M::file("a", "x")], &Opts::default()));
        let small = nested("zip", vp("sftp://host/small")).mount().clone();
        drop(tight.mount(&small, "tab").await.unwrap());
        drop(tight.mount(&id, "tab").await.unwrap());
        assert_eq!(tight.cached_indexes(), 1, "{scheme}");
        assert!(tight.cached_index_bytes() < 2000, "{scheme}");
    }
}

/// The seek index of a compressed tar and the maps of sparse members count
/// too, though the tree does not hold them itself.
#[tokio::test]
async fn gzip_windows_count_towards_the_size_of_an_index() {
    let w = World::plain();
    let mut tar = TarW::new();
    tar.file("big", &pattern(24 << 20, 5));
    let plain = tar.finish();
    w.remote.put("/plain", &plain);
    w.remote.put("/gz", &compress(Comp::Gz, &plain));
    let mut sizes = Vec::new();
    for name in ["plain", "gz"] {
        let before = w.table.cached_index_bytes();
        let id = nested("tar", vp(&format!("sftp://host/{name}")));
        drop(w.table.mount(id.mount(), "tab").await.unwrap());
        sizes.push(w.table.cached_index_bytes() - before);
    }
    assert!(sizes[1] > sizes[0] + 32 * 1024, "{sizes:?}");
}

/// Member reads after the opener's token was cancelled, in every format.
#[tokio::test]
async fn members_open_after_a_late_cancel() {
    let w = World::plain();
    let mut tar = TarW::new();
    tar.file("f", b"data");
    let tar = tar.finish();
    for (scheme, bytes) in [
        ("zip", zip_with(&[M::file("f", "data")], &Opts::default())),
        ("tar", tar.clone()),
        ("tar", compress(Comp::Gz, &tar)),
        ("tar", compress(Comp::Zst, &tar)),
        (
            "ar",
            format!(
                "!<arch>\n{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\ndata",
                "f", 0, 0, 0, 644, 4
            )
            .into_bytes(),
        ),
    ] {
        w.remote.put("/x", &bytes);
        let root = nested(scheme, vp("sftp://host/x"));
        let options = MountOptions::default();
        let token = options.cancel.clone();
        let lease = w.table.mount_with(root.mount(), "tab", options).await;
        let lease = lease.unwrap();
        token.cancel();
        let mut data = Vec::new();
        let f = root.join("f").unwrap();
        let mut r = lease.fs().open_read(&f).await.unwrap();
        r.read_to_end(&mut data).await.unwrap();
        assert_eq!(data, b"data", "{scheme}");
    }
}
