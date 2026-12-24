// SPDX-License-Identifier: MIT
//! T-6.1.3 (decryption), what a stream may be trusted for: archives nested
//! in encrypted members, containers that change or fail under an open
//! reader, reads that skip to the end, work done without yielding, and
//! what is left on disk.

mod common;
mod zip_crypto_support;
mod zip_support;

use std::io::{ErrorKind as IoKind, SeekFrom};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use common::*;
use duet_archive::zip::WrongPasswordOrDamaged;
use duet_types::{ErrorKind, MountId, UnixPathBuf, VPath};
use duet_vfs::mount::{MountOptions, Secret, SecretSource};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf};
use zip_crypto_support::*;
use zip_support::*;

/// `len` bytes that do not compress or repeat.
fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

const GOOD: &[u8] = b"pay 100 to alice";
const EVIL: &[u8] = b"pay 999 to mallo";

fn inner(kind: &str, note: &[u8]) -> Vec<u8> {
    let pad = noise(200_000);
    match kind {
        "zip" => zip(&[
            M::file("pad", &pad),
            M::file("note", note),
            M::file("z", &pad),
        ]),
        "ar" => ar_gnu(&[(b"pad", &pad), (b"note", note), (b"z", &pad)]),
        "tar" => {
            let mut b = tar::Builder::new(Vec::new());
            for (name, data) in [("pad", &pad[..]), ("note", note), ("z", &pad)] {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                b.append_data(&mut h, name, data).unwrap();
            }
            b.into_inner().unwrap()
        }
        _ => unreachable!(),
    }
}

/// `outer` (a zip whose stored AES-256 member `c` holds `from`), changed
/// without the password so that it decrypts to `to`.
fn malleate(outer: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    assert_eq!(from.len(), to.len());
    let mut out = outer.to_vec();
    let at = data_range(outer, "c").start + 18;
    for (i, (a, b)) in from.iter().zip(to).enumerate() {
        out[at + i] ^= a ^ b;
    }
    out
}

fn deep(o: &Opened, scheme: &str, name: &str) -> VPath {
    nested(scheme, o.at("c")).join(name).unwrap()
}

// ------------------------------------------------------------ nested

#[tokio::test]
async fn a_tampered_archive_inside_an_aes_member_never_opens() {
    for kind in ["zip", "ar", "tar"] {
        for version in [1, 2] {
            let good = inner(kind, GOOD);
            let outer = zip(&[M::file("c", &good).aes(version)]);
            let o = Opened::unlocked(&outer);
            let mut v = Vec::new();
            let mut r = o.w.vfs.open_read(&deep(&o, kind, "note")).await.unwrap();
            r.read_to_end(&mut v).await.unwrap();
            assert_eq!(v, GOOD);

            let bad = malleate(&outer, &good, &inner(kind, EVIL));
            let o = Opened::unlocked(&bad);
            let e =
                o.w.vfs
                    .open_read(&deep(&o, kind, "note"))
                    .await
                    .err()
                    .unwrap_or_else(|| panic!("{kind} in AE-{version}: opened"));
            assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
            assert!(WrongPasswordOrDamaged::caused(&e), "{kind}: {e}");
            assert_eq!(e.path(), Some(&o.at("c")), "names the member");
            assert!(!o.cache.contains(o.root.mount()), "password dropped");
        }
    }
}

/// The outer archive is changed after the inner one was indexed and left:
/// nothing kept from the first visit may stand in for the check.
#[tokio::test]
async fn a_changed_container_is_checked_again() {
    // Times with nanoseconds are what make a cached index reusable; zip's
    // come from an NTFS field.
    let mut ntfs = vec![0u8; 4];
    ntfs.extend([1, 0, 24, 0]);
    ntfs.extend((116_444_736_000_000_000u64 + 12_345_678).to_le_bytes());
    ntfs.extend([0u8; 16]);
    // A cached zip index is re-checked by reading its end record, which
    // already notices; `ar` and `tar` ones are taken as they are.
    for kind in ["zip", "ar", "tar"] {
        let good = inner(kind, GOOD);
        let m = M::file("c", &good).with(|m| m.cd_extra = extra(0x000a, &ntfs));
        let outer = zip(&[m.aes(2)]);
        let o = Opened::unlocked(&outer);
        let note = deep(&o, kind, "note");
        drop(o.w.table.mount(note.mount(), "tab").await.unwrap());
        assert_eq!(o.w.table.cached_indexes(), 1, "{kind}: the outer one");
        let bad = malleate(&outer, &good, &inner(kind, EVIL));
        o.w.remote.put("/a/t.zip", &bad);
        let e = o.w.table.mount(note.mount(), "tab").await.expect_err(kind);
        assert!(WrongPasswordOrDamaged::caused(&e), "{kind}: {e}");
    }
}

#[tokio::test]
async fn checking_a_nested_archive_can_be_cancelled() {
    let big = zip(&[M::file("pad", noise(16 << 20))]);
    let o = Opened::unlocked(&zip(&[M::file("c", &big).aes(2)]));
    let options = MountOptions::default();
    let cancel = options.cancel.clone();
    let table = o.w.table.clone();
    let id = deep(&o, "zip", "pad").mount().clone();
    // One thread: `cancel` is only reached if the open yields.
    let open = tokio::spawn(async move { table.mount_with(&id, "tab", options).await });
    tokio::task::yield_now().await;
    cancel.cancel();
    let e = open.await.unwrap().expect_err("cancelled");
    assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
    assert!(
        o.cache.contains(o.root.mount()),
        "says nothing of the password"
    );
}

#[tokio::test]
async fn a_wrong_zipcrypto_password_is_found_out_before_a_nested_archive_is_parsed() {
    let o = Opened::new(&zip(&[M::file("c", ar_gnu(&[(b"f", b"x")])).zipcrypto()]));
    let f = deep(&o, "ar", "f");
    for i in 0..5000 {
        o.password(&format!("guess{i}"));
        let e = o.w.vfs.open_read(&f).await.err().unwrap();
        if e.kind() == ErrorKind::BadPassword {
            continue;
        }
        assert!(WrongPasswordOrDamaged::caused(&e), "{e}");
        assert!(!o.cache.contains(o.root.mount()));
        return;
    }
    panic!("no guess passed the 1-in-256 check");
}

/// The check comes before any lease on the nested mount exists: an unmount
/// must see it, and leaving the archive must end it.
#[tokio::test]
async fn checking_a_nested_archive_counts_as_busy() {
    let big = zip(&[M::file("pad", noise(16 << 20))]);
    let o = Opened::unlocked(&zip(&[M::file("c", &big).aes(2)]));
    let table = o.w.table.clone();
    let id = deep(&o, "zip", "pad").mount().clone();
    for cancelled in [true, false] {
        let options = MountOptions::default();
        let cancel = options.cancel.clone();
        let (t, i) = (table.clone(), id.clone());
        let open = tokio::spawn(async move { t.mount_with(&i, "tab", options).await });
        // One thread, and only the check yields again and again: once the
        // outer archive is open, that is where the open is.
        while table.live().is_empty() {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        let busy = table.busy();
        assert_eq!(busy.len(), 1, "{busy:?}");
        assert_eq!((&busy[0].id, busy[0].opens), (&id, 1));
        assert_eq!(table.live().len(), 1, "no lease on the inner one yet");
        if cancelled {
            cancel.cancel();
            // At the next chunk, not after the 60 or so that are left.
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(open.is_finished(), "read on after the cancel");
            let e = open.await.unwrap().expect_err("cancelled");
            assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
        } else {
            open.abort();
            assert!(open.await.unwrap_err().is_cancelled());
        }
        table.idle(|_| true).await;
        assert!(table.live().is_empty());
    }
}

#[tokio::test]
async fn retiring_a_confidential_mount_leaves_neither_index_nor_spill() {
    let c = zip(&[M::file("note", GOOD)]);
    for (what, m, spills) in [
        ("read in place", M::file("c", &c).aes(2), false),
        ("copied", M::file("c", &c).deflated().aes(2), true),
    ] {
        let o = Opened::unlocked(&zip(&[m]));
        let table = &o.w.table;
        let note = deep(&o, "zip", "note");
        // Retired from outside and by itself.
        for which in [o.root.mount(), note.mount()] {
            let old = table.mount(note.mount(), "tab").await.unwrap();
            let one = table.spill_bytes();
            assert_eq!(one > 0, spills, "{what}");
            assert!(table.retire(which), "{what}");
            let new = table.mount(note.mount(), "tab").await.unwrap();
            assert_eq!(table.spill_bytes(), 2 * one, "{what}");
            drop(old);
            assert_eq!(table.spill_bytes(), one, "{what}");
            assert_eq!(table.cached_indexes(), 0, "{what}: retired");
            drop(new);
            assert_eq!(table.spill_bytes(), 0, "{what}");
            assert_eq!(table.cached_indexes(), 1, "{what}: the outer one's");
            table.retire(o.root.mount());
            assert_eq!(table.cached_indexes(), 0, "{what}");
            assert!(table.live().is_empty());
        }
    }
}

/// A reader of the old mount finds its data damaged after the archive was
/// reopened with a password typed anew: that one stays.
#[tokio::test]
async fn a_retired_mounts_verdict_does_not_cost_the_new_password() {
    let d = noise(300_000);
    let good = zip(&[M::file("x", &d).aes(2)]);
    let mut bad = good.clone();
    bad[data_range(&good, "x").start + 1000] ^= 1;
    let o = Opened::unlocked(&bad);
    let table = &o.w.table;
    let old = table.mount(o.root.mount(), "tab").await.unwrap();
    let mut late = old.fs().open_read(&o.at("x")).await.unwrap();

    o.w.remote.put("/a/t.zip", &good);
    assert!(table.retire(o.root.mount()));
    o.password(PASSWORD);
    let _new = table.mount(o.root.mount(), "tab").await.unwrap();
    let e = late.read_to_end(&mut Vec::new()).await.unwrap_err();
    assert!(WrongPasswordOrDamaged::is(&e), "{e}");
    assert!(o.cache.contains(o.root.mount()), "the new one was dropped");
    assert_eq!(o.read("x").await.unwrap(), d);

    // The new mount's own verdict does cost it.
    o.w.remote.put("/a/t.zip", &bad);
    table.retire(o.root.mount());
    assert!(o.read("x").await.is_err());
    assert!(!o.cache.contains(o.root.mount()));
}

// ------------------------------------------------------------ changed while open

fn local(path: &std::path::Path) -> VPath {
    VPath::local(UnixPathBuf::from_os_lossy(path.as_os_str()).unwrap())
}

/// Rewrites `file` in place and puts its modification time back: only the
/// ctime tells. Again until the kernel's clock shows it.
fn rewrite_quietly(file: &std::path::Path, bytes: &[u8]) {
    use std::os::unix::fs::MetadataExt;
    let before = std::fs::metadata(file).unwrap();
    let ctime = |m: &std::fs::Metadata| (m.ctime(), m.ctime_nsec());
    loop {
        std::fs::write(file, bytes).unwrap();
        let f = std::fs::File::options().write(true).open(file).unwrap();
        f.set_modified(before.modified().unwrap()).unwrap();
        let now = std::fs::metadata(file).unwrap();
        assert_eq!((now.len(), now.ino()), (before.len(), before.ino()));
        assert_eq!(now.modified().unwrap(), before.modified().unwrap());
        if ctime(&now) != ctime(&before) {
            return;
        }
    }
}

/// What an archive inside an encrypted member of a *local* file notices
/// once it is open (the module docs of `zip/crypto.rs` say the same).
#[tokio::test(flavor = "multi_thread")]
async fn an_open_nested_archive_notices_a_quiet_rewrite_at_the_next_member() {
    for kind in ["zip", "ar", "tar"] {
        let good = inner(kind, GOOD);
        let outer = zip(&[M::file("c", &good).aes(2)]);
        let bad = malleate(&outer, &good, &inner(kind, EVIL));
        let o = Opened::unlocked(b"");
        let file = o.w.dir.path().join("t.zip");
        std::fs::write(&file, &outer).unwrap();
        let root = nested("zip", local(&file));
        let password = Secret::from_slice(PASSWORD.as_bytes());
        o.cache.set(root.mount(), password).unwrap();
        let note = nested(kind, root.join("c").unwrap()).join("note").unwrap();
        let tab = o.w.table.mount(note.mount(), "tab").await.unwrap();
        let mut open = tab.fs().open_read(&note).await.unwrap();

        rewrite_quietly(&file, &bad);
        let e = tab.fs().open_read(&note).await.err().expect(kind);
        assert_eq!(e.kind(), ErrorKind::Retryable, "{kind}: {e}");
        assert!(e.to_string().contains("the archive changed"), "{kind}: {e}");
        // The tree is the old one and answers without looking.
        assert!(tab.fs().stat(&note, false).await.is_ok());
        // Not looked at again: a stream that was open already.
        let mut v = Vec::new();
        let read = open.read_to_end(&mut v).await;
        if kind == "zip" {
            // Only its own CRC-32 stands in the way.
            assert!(read.is_err(), "{kind}");
        } else {
            read.unwrap();
            assert_eq!(v, EVIL, "{kind}: noticed; say so in the docs");
        }

        // Opened again, the check of the whole member finds it out.
        assert!(!o.w.table.refresh(&tab).await.unwrap(), "{kind}");
        let e = o.w.table.mount(note.mount(), "tab").await.expect_err(kind);
        assert!(WrongPasswordOrDamaged::caused(&e), "{kind}: {e}");
    }
}

/// One that was copied first goes on serving the copy that was checked.
#[tokio::test(flavor = "multi_thread")]
async fn a_copied_nested_archive_keeps_its_checked_bytes() {
    let good = inner("ar", GOOD);
    let outer = zip(&[M::file("c", &good).zipcrypto()]);
    let o = Opened::unlocked(b"");
    let file = o.w.dir.path().join("t.zip");
    std::fs::write(&file, &outer).unwrap();
    let root = nested("zip", local(&file));
    let password = Secret::from_slice(PASSWORD.as_bytes());
    o.cache.set(root.mount(), password).unwrap();
    let note = nested("ar", root.join("c").unwrap()).join("note").unwrap();
    let tab = o.w.table.mount(note.mount(), "tab").await.unwrap();
    let mut bad = outer.clone();
    bad[data_range(&outer, "c").start + 1000..][..5000].fill(0);
    rewrite_quietly(&file, &bad);
    let mut v = Vec::new();
    let mut r = tab.fs().open_read(&note).await.unwrap();
    r.read_to_end(&mut v).await.unwrap();
    assert_eq!(v, GOOD);
    assert!(!o.w.table.is_current(&tab).await.unwrap());
}

// ------------------------------------------------------------ rewinds

#[tokio::test]
async fn a_second_pass_is_checked_like_the_first() {
    let d = noise(200_000);
    let mut junk = deflate(b"payload");
    junk.extend([0u8; 40]);
    let junk = M::file("x", b"payload")
        .deflated()
        .with(|m| m.payload = Some(junk));
    for (what, m, at) in [
        ("stored AES", M::file("x", &d).aes(2), 5000),
        ("stored ZipCrypto", M::file("x", &d).zipcrypto(), 5000),
        ("stored plain", M::file("x", &d), 5000),
        // Only the code covers what follows the compressed stream.
        ("deflated AES", junk.aes(2), 18 + 20),
    ] {
        let z = zip(&[m]);
        let (o, live, _tab) = opened_live(&z).await;
        let mut r = o.open("x").await.unwrap();
        r.read_to_end(&mut Vec::new()).await.unwrap();
        // Unchanged: passes again, twice.
        for _ in 0..2 {
            r.seek(SeekFrom::Start(0)).await.unwrap();
            r.read_to_end(&mut Vec::new()).await.unwrap();
        }
        live.lock().unwrap().bytes[data_range(&z, "x").start + at] ^= 1;
        r.seek(SeekFrom::Start(0)).await.unwrap();
        assert!(r.read_to_end(&mut Vec::new()).await.is_err(), "{what}");
    }
}

// ------------------------------------------------------------ the end

#[tokio::test]
async fn the_last_bytes_of_an_encrypted_member_come_checked() {
    let d = noise(300_000);
    for (what, m) in [
        ("AES", M::file("x", &d).aes(2)),
        ("ZipCrypto", M::file("x", &d).zipcrypto()),
        ("deflated AES", M::file("x", &d).deflated().aes(2)),
    ] {
        let good = zip(&[m]);
        let tail = d.len() - 4;
        let o = Opened::unlocked(&good);
        let mut r = o.open("x").await.unwrap();
        let mut four = [0u8; 4];
        r.seek(SeekFrom::End(-4)).await.unwrap();
        r.read_exact(&mut four).await.unwrap();
        assert_eq!(four, d[tail..], "{what}");
        r.seek(SeekFrom::Start(10)).await.unwrap();
        r.read_exact(&mut four).await.unwrap();
        assert_eq!(four, d[10..14], "{what}");

        let mut bad = good.clone();
        bad[data_range(&good, "x").start + 100] ^= 1;
        let o = Opened::unlocked(&bad);
        let mut r = o.open("x").await.unwrap();
        r.seek(SeekFrom::End(-4)).await.unwrap();
        let e = r.read_exact(&mut four).await.expect_err(what);
        assert!(WrongPasswordOrDamaged::is(&e), "{what}: {e}");
    }
}

// ------------------------------------------------------------ yielding

/// Reads `name` to its end by hand; returns how often it yielded.
async fn yields(o: &Opened, name: &str) -> usize {
    let mut r = pin!(o.open(name).await.unwrap());
    let mut cx = Context::from_waker(Waker::noop());
    let mut b = [0u8; 4096];
    let mut n = 0;
    loop {
        let mut rb = ReadBuf::new(&mut b);
        match r.as_mut().poll_read(&mut cx, &mut rb) {
            Poll::Pending => n += 1,
            Poll::Ready(r) => {
                r.unwrap();
                if rb.filled().is_empty() {
                    return n;
                }
            }
        }
    }
}

#[tokio::test]
async fn input_that_yields_no_output_does_not_hold_the_thread() {
    const EMPTY: [u8; 5] = [0, 0, 0, 0xff, 0xff];
    const LAST: [u8; 5] = [1, 0, 0, 0xff, 0xff];
    let stored = [&[0, 7, 0, 0xf8, 0xff][..], b"payload"].concat();
    let filler = EMPTY.repeat(1 << 20);
    let member = |payload: Vec<u8>| {
        M::file("x", b"payload")
            .deflated()
            .with(|m| m.payload = Some(payload))
    };
    let before = member([&filler, &stored, &LAST[..]].concat());
    let after = member([&stored, &filler, &LAST[..]].concat());
    let trailing = member([&stored, &LAST[..], &filler].concat()).aes(2);
    for (what, m) in [
        ("empty blocks before the data", before),
        ("empty blocks after it", after),
        ("bytes after the stream", trailing),
    ] {
        let n = yields(&Opened::unlocked(&zip(&[m])), "x").await;
        assert!(n >= 4, "{what}: yielded {n} times over 5 MiB");
    }
}

// ------------------------------------------------------------ I/O errors

#[tokio::test]
async fn a_container_that_fails_does_not_cost_the_password() {
    let d = noise(300_000);
    for (what, m) in [
        ("AES", M::file("x", &d).aes(2)),
        ("deflated AES", M::file("x", &d).deflated().aes(1)),
        ("ZipCrypto", M::file("x", &d).zipcrypto()),
        (
            "deflated ZipCrypto",
            M::file("x", &d).deflated().zipcrypto(),
        ),
    ] {
        let z = zip(&[m]);
        for (fault, kind) in [
            // The file was cut short.
            (None, ErrorKind::Fatal),
            (Some(IoKind::TimedOut), ErrorKind::Retryable),
            (Some(IoKind::PermissionDenied), ErrorKind::Permission),
            // A layer below that found its own data corrupt.
            (Some(IoKind::InvalidData), ErrorKind::Fatal),
        ] {
            let (o, live, _tab) = opened_live(&z).await;
            let mut r = o.open("x").await.unwrap();
            live.lock().unwrap().fault = Some((200_000, fault));
            let e = r.read_to_end(&mut Vec::new()).await.unwrap_err();
            assert!(!WrongPasswordOrDamaged::is(&e), "{what}, {fault:?}: {e}");
            assert_eq!(ErrorKind::from_io_error(&e), kind, "{what}, {fault:?}");
            assert!(o.cache.contains(o.root.mount()), "{what}, {fault:?}");
            live.lock().unwrap().fault = None;
            assert_eq!(o.read("x").await.unwrap(), d, "{what}: works again");
        }
    }
}

// ------------------------------------------------------------ on disk

/// Everything under the spill root with bytes in it.
fn left_on_disk(o: &Opened) -> Vec<std::path::PathBuf> {
    fn walk(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            if e.path().is_dir() {
                walk(&e.path(), out);
            } else if e.metadata().unwrap().len() > 0 {
                out.push(e.path());
            }
        }
    }
    let mut out = Vec::new();
    walk(o.w.table.spill_root().unwrap(), &mut out);
    out
}

#[tokio::test]
async fn decrypted_copies_have_no_name_and_do_not_outlive_the_mount() {
    let deepest = zip(&[M::file("note", GOOD)]);
    // `c` is encrypted; `c2`, inside the archive in `c3`, is not itself.
    let mid = zip(&[M::file("c2", &deepest).deflated()]);
    let o = Opened::unlocked(&zip(&[
        M::file("c", &deepest).deflated().aes(2),
        M::file("c3", &mid).aes(2),
        M::file("plain", &deepest).deflated(),
    ]));
    let c2 = nested("zip", o.at("c3")).join("c2").unwrap();
    for container in [o.at("c"), c2] {
        let note = nested("zip", container).join("note").unwrap();
        let tab = o.w.table.mount(note.mount(), "tab").await.unwrap();
        assert!(o.w.table.spill_bytes() > 0, "a copy was needed");
        assert_eq!(left_on_disk(&o), Vec::<std::path::PathBuf>::new());
        let mut v = Vec::new();
        let mut r = o.w.vfs.open_read(&note).await.unwrap();
        r.read_to_end(&mut v).await.unwrap();
        assert_eq!(v, GOOD);
        drop((r, tab));
        assert_eq!(o.w.table.spill_bytes(), 0, "gone with the last lease");
    }
    // An unencrypted one may stay with its cached index.
    let note = nested("zip", o.at("plain"));
    drop(o.w.table.mount(note.mount(), "tab").await.unwrap());
    assert!(o.w.table.spill_bytes() > 0);
    assert_eq!(left_on_disk(&o), Vec::<std::path::PathBuf>::new());
}

/// The copies have no name, so what is left of one is an open descriptor:
/// none after the last lease, retired mounts and open readers included.
#[tokio::test]
async fn no_descriptor_of_a_decrypted_copy_outlives_the_last_lease() {
    let deepest = zip(&[M::file("note", GOOD)]);
    let o = Opened::unlocked(&zip(&[M::file("c", &deepest).deflated().aes(2)]));
    let spill = o.w.table.spill_root().unwrap().canonicalize().ok();
    let spill = spill.unwrap_or_else(|| o.w.dir.path().canonicalize().unwrap());
    // Files only: the table keeps a lock and folders of its own open.
    let copies = || -> Vec<std::path::PathBuf> {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter_map(|fd| {
                let to = std::fs::read_link(fd.path()).ok()?;
                let m = std::fs::metadata(fd.path()).ok()?;
                (to.starts_with(&spill) && m.is_file() && m.len() > 0).then_some(to)
            })
            .collect()
    };
    let note = nested("zip", o.at("c")).join("note").unwrap();
    for retired in [false, true] {
        let tab = o.w.table.mount(note.mount(), "tab").await.unwrap();
        let other = tab.clone();
        let mut r = o.w.vfs.open_read(&note).await.unwrap();
        let mut v = Vec::new();
        r.read_to_end(&mut v).await.unwrap();
        assert_eq!(v, GOOD);
        if retired {
            assert!(o.w.table.retire(note.mount()));
        }
        assert!(!copies().is_empty(), "a copy is in use");
        drop((r, tab));
        assert!(!copies().is_empty(), "still leased");
        drop(other);
        assert_eq!(copies(), Vec::<std::path::PathBuf>::new(), "{retired}");
        assert_eq!(o.w.table.spill_bytes(), 0);
    }
}

/// An index holds member names, and for a compressed tar pieces of the
/// decrypted data itself.
#[tokio::test]
async fn no_index_of_decrypted_content_outlives_the_mount() {
    use std::io::Write;
    let gz = |data: &[u8]| {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    };
    let tgz = gz(&inner("tar", GOOD));
    let o = Opened::unlocked(&zip(&[
        M::file("c.tar.gz", &tgz).aes(2),
        M::file("z.zip", zip(&[M::file("in.tar.gz", &tgz)])).zipcrypto(),
        M::file("plain.tar.gz", &tgz),
    ]));
    let deeper = nested("zip", o.at("z.zip")).join("in.tar.gz").unwrap();
    // The outer archive's own index holds nothing decrypted: it stays.
    for (container, left) in [
        (o.at("c.tar.gz"), 1),
        (deeper, 1),
        (o.at("plain.tar.gz"), 2),
    ] {
        let note = nested("tar", container).join("note").unwrap();
        let mut v = Vec::new();
        let mut r = o.w.vfs.open_read(&note).await.unwrap();
        r.read_to_end(&mut v).await.unwrap();
        assert_eq!(v, GOOD);
        drop(r);
        assert_eq!(o.w.table.live().len(), 0);
        assert_eq!(o.w.table.cached_indexes(), left, "{note:?}");
    }
}

// ------------------------------------------------------------ abandoned reads

type Reader = Box<dyn duet_vfs::AsyncReadSeek>;

/// `x` with a read reaching its end left waiting for the container
/// halfway through the bytes it skipped, then dropped.
async fn abandoned(z: &[u8], len: u64, plain: bool) -> (Opened, duet_vfs::MountLease, Reader) {
    let (o, live, tab) = opened_live(z).await;
    let mut r = o.open("x").await.unwrap();
    r.seek(SeekFrom::End(-4)).await.unwrap();
    let mut b = [0u8; 64];
    if plain {
        // Hands out its last bytes first; the read after them checks.
        r.read_exact(&mut b[..4]).await.unwrap();
    }
    live.lock().unwrap().stall = Some(data_range(z, "x").start as u64 + len / 2);
    let mut cx = Context::from_waker(Waker::noop());
    match Pin::new(&mut r).poll_read(&mut cx, &mut ReadBuf::new(&mut b)) {
        Poll::Pending => {}
        // Damaged data may not even decompress; that error stays.
        Poll::Ready(r) => assert!(r.is_err(), "answered without the data"),
    }
    live.lock().unwrap().stall = None;
    (o, tab, r)
}

#[tokio::test]
async fn a_seek_after_an_abandoned_read_works_and_proves_nothing() {
    let d = noise(300_000);
    let len = d.len() as u64;
    for (what, m) in [
        ("stored AES", M::file("x", &d).aes(2)),
        ("stored ZipCrypto", M::file("x", &d).zipcrypto()),
        ("stored plain", M::file("x", &d)),
        ("deflated AES", M::file("x", &d).deflated().aes(2)),
        (
            "deflated ZipCrypto",
            M::file("x", &d).deflated().zipcrypto(),
        ),
        ("deflated plain", M::file("x", &d).deflated()),
    ] {
        let good = zip(&[m]);
        let mut four = [0u8; 4];

        // Relative to where the caller is, not to where the check was.
        let (_o, _tab, mut r) = abandoned(&good, len, what == "stored plain").await;
        let at = r.stream_position().await.unwrap();
        assert!(at >= len - 4, "{what}: at {at}");
        assert_eq!(
            r.seek(SeekFrom::Current(-10)).await.unwrap(),
            at - 10,
            "{what}"
        );
        r.read_exact(&mut four).await.unwrap();
        assert_eq!(four, d[at as usize - 10..][..4], "{what}");
        // A seek that is refused changes nothing.
        assert!(r.seek(SeekFrom::Current(-(1 << 40))).await.is_err());
        assert_eq!(r.stream_position().await.unwrap(), at - 6, "{what}");
        for _ in 0..2 {
            let mut v = Vec::new();
            r.seek(SeekFrom::Start(0)).await.unwrap();
            r.read_to_end(&mut v).await.unwrap();
            assert!(v == d, "{what}: a full pass");
        }

        // Damaged behind and ahead of where the check had got to.
        for at in [100, 299_000] {
            let mut bad = good.clone();
            bad[data_range(&good, "x").start + at] ^= 1;
            for from in [0, 10, len / 2 + 5, len - 1] {
                let (_o, _tab, mut r) = abandoned(&bad, len, what == "stored plain").await;
                r.seek(SeekFrom::Start(from)).await.unwrap();
                let mut v = Vec::new();
                assert!(
                    r.read_to_end(&mut v).await.is_err(),
                    "{what}: byte {at} changed, read from {from}"
                );
            }
        }
    }
}

// ------------------------------------------------------------ sources

struct Fixed(&'static str);

#[async_trait]
impl SecretSource for Fixed {
    async fn secret(&self, _mount: &MountId, attempt: u32) -> Option<Secret> {
        (attempt == 0).then(|| Secret::from_slice(self.0.as_bytes()))
    }
}

#[tokio::test]
async fn a_mounts_own_secrets_win_over_the_tables() {
    let z = zip(&[M::file("x", b"data").aes(2)]);
    for (table, own, ok) in [("wrong", PASSWORD, true), (PASSWORD, "wrong", false)] {
        let o = Opened::new(&z);
        o.password(table);
        let options = MountOptions {
            secrets: Some(Arc::new(Fixed(own))),
            ..Default::default()
        };
        let _tab =
            o.w.table
                .mount_with(o.root.mount(), "tab", options)
                .await
                .unwrap();
        match o.open("x").await {
            Ok(_) => assert!(ok),
            Err(e) => {
                assert!(!ok);
                assert_eq!(e.kind(), ErrorKind::BadPassword);
            }
        }
    }
}
