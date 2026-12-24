// SPDX-License-Identifier: MIT
//! T-6.1.3 (decryption): encrypted zip members against archives made by
//! 7-Zip 26.06 (AE-2, all key sizes; ZipCrypto checked by CRC), libarchive
//! 3.8.11 (AE-1 for the larger members, AE-2 for the small ones) and
//! Info-ZIP 3.0 (ZipCrypto checked by time, data descriptors) in
//! `tests/fixtures/zip/encrypted/`; wrong passwords, tampering, truncation,
//! seeks, the session password cache, and no password in any output.

mod common;
mod zip_support;

use std::io::{SeekFrom, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::*;
use duet_archive::zip::WrongPasswordOrDamaged;
use duet_types::{Caps, ErrorKind, MountId, VPath, VfsError};
use duet_vfs::mount::{PasswordCache, Secret, SecretSource};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use zip_support::*;

mod zip_aes {
    duet_vfs::read_only_conformance!(super::ZipBackend::Aes);
}

mod zip_zipcrypto {
    duet_vfs::read_only_conformance!(super::ZipBackend::ZipCrypto);
}

const AES: [&str; 10] = [
    "7z_aes128.zip",
    "7z_aes128_stored.zip",
    "7z_aes192.zip",
    "7z_aes192_stored.zip",
    "7z_aes256.zip",
    "7z_aes256_stored.zip",
    "libarchive_aes128.zip",
    "libarchive_aes128_stored.zip",
    "libarchive_aes256.zip",
    "libarchive_aes256_stored.zip",
];
const ZIPCRYPTO: [&str; 4] = [
    "7z_zipcrypto.zip",
    "7z_zipcrypto_stored.zip",
    "infozip_zipcrypto.zip",
    "infozip_zipcrypto_stored.zip",
];

fn all() -> impl Iterator<Item = &'static str> {
    AES.into_iter().chain(ZIPCRYPTO)
}

fn fixture(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/zip/encrypted")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn big_text() -> Vec<u8> {
    b"compressible line\n".repeat(2000)
}

/// The larger member of a fixture, and its CRC-32 (of `mid.bin`, as
/// Info-ZIP recorded it).
fn large(fixture: &str) -> &'static str {
    if fixture.contains("stored") {
        "mid.bin"
    } else {
        "big.txt"
    }
}

/// One archive in a world with a password cache.
struct Opened {
    w: World,
    cache: PasswordCache,
    root: VPath,
}

impl Opened {
    fn new(bytes: &[u8]) -> Opened {
        let w = World::plain();
        let cache = PasswordCache::new();
        w.table.set_secret_source(Some(Arc::new(cache.clone())));
        w.remote.put("/a/t.zip", bytes);
        Opened {
            w,
            cache,
            root: nested("zip", vp("sftp://host/a/t.zip")),
        }
    }

    fn unlocked(bytes: &[u8]) -> Opened {
        let o = Self::new(bytes);
        o.password(PASSWORD);
        o
    }

    fn password(&self, p: &str) {
        self.cache
            .set(self.root.mount(), Secret::from_slice(p.as_bytes()))
            .unwrap();
    }

    fn at(&self, name: &str) -> VPath {
        self.root.join(name).unwrap()
    }

    async fn open(&self, name: &str) -> duet_types::Result<Box<dyn duet_vfs::AsyncReadSeek>> {
        self.w.vfs.open_read(&self.at(name)).await
    }

    async fn open_err(&self, name: &str) -> Box<VfsError> {
        self.open(name).await.err().expect("must not open")
    }

    async fn read(&self, name: &str) -> std::io::Result<Vec<u8>> {
        let mut r = self
            .open(name)
            .await
            .unwrap_or_else(|e| panic!("opening {name}: {e}"));
        let mut v = Vec::new();
        r.read_to_end(&mut v).await?;
        Ok(v)
    }
}

/// Where `name`'s data (encryption header included) is in `zip`.
fn data_range(zip: &[u8], name: &str) -> std::ops::Range<usize> {
    let le16 = |at: usize| usize::from(u16::from_le_bytes([zip[at], zip[at + 1]]));
    let le32 = |at: usize| le16(at) | le16(at + 2) << 16;
    let mut at = zip
        .windows(4)
        .position(|w| w == b"PK\x01\x02")
        .expect("a directory");
    loop {
        assert_eq!(&zip[at..at + 4], b"PK\x01\x02", "no member {name}");
        let n = le16(at + 28);
        if &zip[at + 46..at + 46 + n] == name.as_bytes() {
            let (csize, local) = (le32(at + 20), le32(at + 42));
            let start = local + 30 + le16(local + 26) + le16(local + 28);
            return start..start + csize;
        }
        at += 46 + n + le16(at + 30) + le16(at + 32);
    }
}

// ------------------------------------------------------------ reading

#[tokio::test]
async fn archives_from_real_tools_decrypt() {
    for f in all() {
        let o = Opened::unlocked(&fixture(f));
        assert_eq!(o.read("small.txt").await.unwrap(), b"hello zip\n", "{f}");
        assert_eq!(o.read("empty.txt").await.unwrap(), b"", "{f}");
        let big = o.read(large(f)).await.unwrap();
        if f.contains("stored") {
            assert_eq!(big.len(), 5000, "{f}");
            // From the unencrypted CRC-32 field Info-ZIP wrote.
            assert_eq!(crc32fast::hash(&big), mid_crc(), "{f}");
        } else {
            assert_eq!(big, big_text(), "{f}");
        }
    }
}

/// `mid.bin`'s CRC-32 as the Info-ZIP archive's directory states it.
fn mid_crc() -> u32 {
    let z = fixture("infozip_zipcrypto_stored.zip");
    let at = z.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    assert_eq!(&z[at + 46..at + 53], b"mid.bin");
    u32::from_le_bytes(z[at + 16..at + 20].try_into().unwrap())
}

#[tokio::test]
async fn a_password_that_is_not_ascii_is_utf8() {
    let o = Opened::new(&fixture("libarchive_utf8_password.zip"));
    o.password("пароль-é");
    assert_eq!(o.read("small.txt").await.unwrap(), b"hello zip\n");
}

#[tokio::test]
async fn ae1_checks_the_crc_and_ae2_does_not_use_it() {
    let d = b"some data";
    let z = zip(&[
        M::file("ae1", d).aes(1),
        M::file("ae1-bad", d).aes(1).with(|m| {
            m.crc = Some(1);
            m.local_crc = Some(1);
        }),
        M::file("ae2", d).aes(2).with(|m| {
            m.crc = Some(1);
            m.local_crc = Some(1);
        }),
        M::file("ae2-deflated", d).deflated().aes(2),
        M::file("zc-time", d)
            .with(|m| m.descriptor = true)
            .zipcrypto(),
    ]);
    let o = Opened::unlocked(&z);
    for ok in ["ae1", "ae2", "ae2-deflated", "zc-time"] {
        assert_eq!(o.read(ok).await.unwrap(), d, "{ok}");
    }
    let e = o.read("ae1-bad").await.unwrap_err();
    assert!(WrongPasswordOrDamaged::is(&e), "{e}");
}

#[tokio::test]
async fn an_archive_inside_an_encrypted_member_opens_with_the_outer_password() {
    let inner = zip(&[M::file("deep.txt", b"deep")]);
    for m in [
        M::file("inner.zip", &inner).aes(2),
        M::file("inner.zip", &inner).deflated().aes(1),
        M::file("inner.zip", &inner).zipcrypto(),
    ] {
        let o = Opened::new(&zip(&[m]));
        let deep = nested("zip", o.at("inner.zip")).join("deep.txt").unwrap();
        let err = o.w.vfs.open_read(&deep).await.err().unwrap();
        assert_eq!(err.kind(), ErrorKind::NeedsPassword);
        assert_eq!(
            err.path().unwrap().mount(),
            o.root.mount(),
            "the error names the mount the password is for"
        );
        o.password(PASSWORD);
        let mut s = String::new();
        let mut r = o.w.vfs.open_read(&deep).await.unwrap();
        r.read_to_string(&mut s).await.unwrap();
        assert_eq!(s, "deep");
    }
}

// ------------------------------------------------------------ seeking

#[tokio::test]
async fn seeks_agree_with_a_sequential_read() {
    for f in all() {
        let o = Opened::unlocked(&fixture(f));
        let name = large(f);
        let want = o.read(name).await.unwrap();
        let len = want.len() as u64;
        let mut r = o.open(name).await.unwrap();
        // A fixed pseudo-random walk, past the end now and then.
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for i in 0..200 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let to = x % (len + len / 10);
            let n = (x >> 40) as usize % 700 + 1;
            assert_eq!(r.seek(SeekFrom::Start(to)).await.unwrap(), to);
            let mut got = vec![0u8; n];
            let mut have = 0;
            while have < n {
                match r.read(&mut got[have..]).await.unwrap() {
                    0 => break,
                    k => have += k,
                }
            }
            let from = (to as usize).min(want.len());
            let upto = (from + n).min(want.len());
            assert_eq!(got[..have], want[from..upto], "{f}: step {i}, {n} at {to}");
        }
        r.seek(SeekFrom::Start(0)).await.unwrap();
        let mut again = Vec::new();
        r.read_to_end(&mut again).await.unwrap();
        assert_eq!(again, want, "{f}");
    }
}

#[tokio::test]
async fn a_stored_aes_member_seeks_without_reading_from_the_start() {
    let good = fixture("7z_aes256_stored.zip");
    let want = Opened::unlocked(&good).read("mid.bin").await.unwrap();
    // Damage near the start: only a read of that part, or one that reaches
    // the end (and so authenticates everything), can notice.
    let mut bad = good.clone();
    bad[data_range(&good, "mid.bin").start + 18 + 40] ^= 1;
    let o = Opened::unlocked(&bad);
    assert_eq!(
        o.w.table
            .mount(o.root.mount(), "tab")
            .await
            .unwrap()
            .fs()
            .caps_for(&o.at("mid.bin")),
        Caps::CHEAP_STAT | Caps::RANDOM_READ | Caps::CHEAP_SEEK
    );
    let mut r = o.open("mid.bin").await.unwrap();
    r.seek(SeekFrom::Start(4801)).await.unwrap();
    let mut b = [0u8; 100];
    r.read_exact(&mut b).await.unwrap();
    assert_eq!(b, want[4801..4901]);
    let e = r.read_to_end(&mut Vec::new()).await.unwrap_err();
    assert!(WrongPasswordOrDamaged::is(&e), "a seek hides nothing: {e}");
}

// ------------------------------------------------------------ passwords

#[tokio::test]
async fn missing_and_wrong_passwords_are_told_apart() {
    for f in all() {
        let o = Opened::new(&fixture(f));
        let _tab = o.w.table.mount(o.root.mount(), "tab").await.unwrap();
        let e = o.open_err("small.txt").await;
        assert_eq!(e.kind(), ErrorKind::NeedsPassword, "{f}: {e}");
        assert_eq!(e.path(), Some(&o.at("small.txt")));
        // ZipCrypto lets 1 wrong password in 256 through: not this one,
        // for these files.
        o.password("wrong-one");
        let e = o.open_err("small.txt").await;
        assert_eq!(e.kind(), ErrorKind::BadPassword, "{f}: {e}");
        assert_eq!(e.path(), Some(&o.at("small.txt")));
        assert!(!format!("{e} {e:?}").contains("wrong-one"));
        // The same live mount takes the corrected password.
        o.password(PASSWORD);
        assert_eq!(o.read("small.txt").await.unwrap(), b"hello zip\n", "{f}");
        o.cache.clear();
        let e = o.open_err("small.txt").await;
        assert_eq!(e.kind(), ErrorKind::NeedsPassword, "{f}: {e}");
    }
}

#[tokio::test]
async fn a_wrong_password_that_passes_zipcryptos_check_is_caught_and_dropped() {
    for f in ZIPCRYPTO {
        for name in ["small.txt", large(f)] {
            let o = Opened::new(&fixture(f));
            let _tab = o.w.table.mount(o.root.mount(), "tab").await.unwrap();
            let mut passed = 0;
            for i in 0..2000 {
                o.password(&format!("guess{i}"));
                let Ok(mut r) = o.open(name).await else {
                    continue;
                };
                passed += 1;
                let e = r.read_to_end(&mut Vec::new()).await.unwrap_err();
                assert!(WrongPasswordOrDamaged::is(&e), "{f}: {e}");
                assert_eq!(e.to_string(), "wrong password or damaged file");
                assert!(!o.cache.contains(o.root.mount()), "{f}: still cached");
                assert_eq!(o.open_err(name).await.kind(), ErrorKind::NeedsPassword);
                // Sticky.
                assert!(r.read(&mut [0u8; 1]).await.is_err());
            }
            assert!(passed > 0, "{f}: none of 2000 passed the 1-in-256 check");
        }
    }
}

#[tokio::test]
async fn a_late_failure_keeps_a_newer_password() {
    let mut z = fixture("7z_aes128_stored.zip");
    let at = data_range(&z, "mid.bin").start + 100;
    z[at] ^= 1;
    let o = Opened::unlocked(&z);
    let mut r = o.open("mid.bin").await.unwrap();
    o.password(PASSWORD);
    assert!(r.read_to_end(&mut Vec::new()).await.is_err());
    assert!(o.cache.contains(o.root.mount()));
}

#[tokio::test]
async fn shutdown_forgets_the_passwords() {
    let o = Opened::unlocked(&fixture("7z_aes128.zip"));
    let _tab = o.w.table.mount(o.root.mount(), "tab").await.unwrap();
    o.w.table.shutdown();
    assert!(!o.cache.contains(o.root.mount()));
    assert_eq!(
        o.open_err("small.txt").await.kind(),
        ErrorKind::NeedsPassword
    );
}

/// Always answers, always wrong; counts how often it was asked.
struct Stubborn(AtomicU32);

#[async_trait]
impl SecretSource for Stubborn {
    async fn secret(&self, _mount: &MountId, attempt: u32) -> Option<Secret> {
        assert_eq!(self.0.fetch_add(1, Ordering::SeqCst), attempt);
        Some(Secret::from_slice(b"nope"))
    }
}

#[tokio::test]
async fn a_source_that_never_gives_up_is_cut_off() {
    let o = Opened::new(&fixture("7z_aes128.zip"));
    let s = Arc::new(Stubborn(AtomicU32::new(0)));
    o.w.table.set_secret_source(Some(s.clone()));
    assert_eq!(o.open_err("small.txt").await.kind(), ErrorKind::BadPassword);
    assert_eq!(s.0.load(Ordering::SeqCst), 8);
}

// ------------------------------------------------------------ hostile

/// Every way of reading `name` to its end fails.
async fn never_looks_complete(bytes: &[u8], name: &str, size: usize, what: &str) {
    let o = Opened::unlocked(bytes);
    let mut r = match o.open(name).await {
        // The salt or the verifier.
        Err(e) => {
            assert_eq!(e.kind(), ErrorKind::BadPassword, "{what}: {e}");
            return;
        }
        Ok(r) => r,
    };
    let e = r.read_to_end(&mut Vec::new()).await.unwrap_err();
    assert!(WrongPasswordOrDamaged::is(&e), "{what}: {e}");
    assert!(!o.cache.contains(o.root.mount()), "{what}");
    if size > 0 {
        // A reader that takes exactly the declared size.
        let o = Opened::unlocked(bytes);
        let mut r = o.open(name).await.unwrap();
        let e = r.read_exact(&mut vec![0u8; size]).await.unwrap_err();
        assert!(WrongPasswordOrDamaged::is(&e), "{what}: {e}");
    }
    // One that seeks to the last byte.
    let o = Opened::unlocked(bytes);
    let mut r = o.open(name).await.unwrap();
    r.seek(SeekFrom::Start(size.saturating_sub(1) as u64))
        .await
        .unwrap();
    assert!(r.read_to_end(&mut Vec::new()).await.is_err(), "{what}");
}

#[tokio::test]
async fn tampered_aes_members_never_look_complete() {
    for f in AES {
        let good = fixture(f);
        for (name, size) in [
            ("small.txt", 10),
            ("empty.txt", 0),
            (large(f), if f.contains("stored") { 5000 } else { 36_000 }),
        ] {
            if name == "empty.txt" && f.starts_with("libarchive") {
                // libarchive leaves empty members unencrypted.
                continue;
            }
            let range = data_range(&good, name);
            let step = (range.len() / 60).max(1);
            // Every byte of a small member: salt, verifier, data, code.
            for at in range.clone().step_by(step).chain([range.end - 1]) {
                let mut bad = good.clone();
                bad[at] ^= 0x10;
                never_looks_complete(&bad, name, size, &format!("{f} {name} byte {at}")).await;
            }
        }
    }
}

#[tokio::test]
async fn a_truncated_authentication_code_fails() {
    let d = vec![5u8; 300];
    for deflated in [false, true] {
        for cut in [1usize, 5, 10] {
            let mut m = M::file("x", &d);
            if deflated {
                m = m.deflated();
            }
            let mut m = m.aes(2);
            let p = m.payload.as_mut().unwrap();
            p.truncate(p.len() - cut);
            let o = Opened::unlocked(&zip(&[m]));
            if deflated {
                // The sizes cannot tell; the code does.
                let e = o.read("x").await.unwrap_err();
                assert!(WrongPasswordOrDamaged::is(&e), "{cut}: {e}");
            } else {
                let e = o.open_err("x").await;
                assert_eq!(e.kind(), ErrorKind::Fatal, "{cut}: {e}");
                assert!(e.to_string().contains("sizes disagree"), "{e}");
            }
        }
    }
}

#[tokio::test]
async fn bytes_after_the_compressed_stream_are_authenticated_too() {
    let mut inner = deflate(b"payload");
    inner.extend_from_slice(b"junk");
    let m = M::file("x", b"payload")
        .deflated()
        .with(|m| m.payload = Some(inner))
        .aes(2);
    let good = zip(&[m]);
    assert_eq!(Opened::unlocked(&good).read("x").await.unwrap(), b"payload");
    let mut bad = good.clone();
    let at = data_range(&good, "x").end - 11;
    bad[at] ^= 1;
    never_looks_complete(&bad, "x", 7, "junk").await;
}

#[tokio::test]
async fn members_no_password_can_open_are_refused_without_asking() {
    let short = |n: usize| move |m: &mut M| m.payload = Some(vec![0; n]);
    let z = zip(&[
        // PKWARE strong encryption (bit 6).
        M::file("strong", b"xx").with(|m| m.flags = 1 | 1 << 6),
        // AES with no extra field, an unknown key size, a cut-off field.
        M::file("nofield", b"xx").with(|m| {
            m.method = 99;
            m.flags = 1;
        }),
        M::file("badsize", b"xx").with(|m| {
            m.method = 99;
            m.flags = 1;
            m.cd_extra = aes_field(2, 9, 0);
        }),
        M::file("cutfield", b"xx").with(|m| {
            m.method = 99;
            m.flags = 1;
            m.cd_extra = extra(0x9901, &[2, 0, b'A', b'E', 3]);
        }),
        // A method Duet does not decompress, and AES inside AES.
        M::file("bzip2", b"xx").with(|m| {
            m.method = 99;
            m.flags = 1;
            m.cd_extra = aes_field(2, 3, 12);
        }),
        M::file("aesaes", b"xx").with(|m| {
            m.method = 99;
            m.flags = 1;
            m.cd_extra = aes_field(2, 3, 99);
        }),
        // Too short for the salt, verifier and code; for the header.
        M::file("shortaes", b"xx").aes(2).with(short(27)),
        M::file("noaes", b"").aes(2).with(short(0)),
        M::file("shortzc", b"xx").zipcrypto().with(short(11)),
    ]);
    let o = Opened::new(&z);
    for (name, needle) in [
        ("strong", "PKWARE strong encryption, which is not supported"),
        ("nofield", "key size is missing"),
        ("badsize", "key size is missing or unknown"),
        ("cutfield", "key size is missing"),
        ("bzip2", "bzip2 is not supported"),
        ("aesaes", "AES is not supported"),
        ("shortaes", "too few"),
        ("noaes", "too few"),
        ("shortzc", "too few"),
    ] {
        let e = o.open_err(name).await;
        assert_eq!(e.kind(), ErrorKind::Fatal, "{name}: {e}");
        assert!(e.to_string().contains(needle), "{name}: {e}");
    }
    let tab = o.w.table.mount(o.root.mount(), "tab").await.unwrap();
    assert_eq!(tab.fs().caps_for(&o.at("strong")), Caps::CHEAP_STAT);
}

/// One changed byte anywhere in an archive: no panic, and an AES member
/// that still reads to its end reads as it was written.
#[tokio::test]
async fn no_single_byte_change_yields_other_data() {
    let good = zip(&[
        M::file("s", b"stored contents").aes(2),
        M::file("d", b"deflated deflated deflated")
            .deflated()
            .aes(1),
        M::file("z", b"weak cipher").zipcrypto(),
    ]);
    for at in 0..good.len() {
        for flip in [0x01, 0x80] {
            let mut bad = good.clone();
            bad[at] ^= flip;
            let o = Opened::unlocked(&bad);
            if o.w.table.mount(o.root.mount(), "tab").await.is_err() {
                continue;
            }
            for (name, want) in [
                ("s", &b"stored contents"[..]),
                ("d", b"deflated deflated deflated"),
                ("z", b"weak cipher"),
            ] {
                o.password(PASSWORD);
                let Ok(mut r) = o.open(name).await else {
                    continue;
                };
                let mut got = Vec::new();
                if r.read_to_end(&mut got).await.is_ok() {
                    assert_eq!(got, want, "{name}, byte {at} ^ {flip:#x}");
                }
            }
        }
    }
}

// ------------------------------------------------------------ secrecy

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn no_password_in_logs_debug_output_or_errors() {
    let log = Log::default();
    let sink = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)
        .with_writer(move || sink.clone())
        .finish();
    let mut shown = String::new();
    // Current-thread runtime, so everything logs through `subscriber`.
    tracing::subscriber::with_default(subscriber, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for f in ["7z_aes256_stored.zip", "7z_zipcrypto_stored.zip"] {
                let mut z = fixture(f);
                let at = data_range(&z, "mid.bin").end - 20;
                z[at] ^= 1;
                let o = Opened::new(&z);
                o.password("hunter2-wrong");
                let e = o.open_err("small.txt").await;
                shown += &format!("{e} {e:?}");
                o.password(PASSWORD);
                o.read("small.txt").await.unwrap();
                shown += &format!("{:?} {:?}", o.cache, o.w.table);
                let options = duet_vfs::mount::MountOptions {
                    secrets: Some(Arc::new(o.cache.clone())),
                    ..Default::default()
                };
                shown += &format!("{options:?} {:?}", Secret::from_slice(b"hunter2-wrong"));
                let e = o.read("mid.bin").await.unwrap_err();
                shown += &format!("{e} {e:?}");
            }
        });
    });
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("password dropped"), "the log was captured");
    for text in [&log, &shown] {
        assert!(!text.contains("hunter2"), "{text}");
        // As a byte list, too.
        assert!(!text.contains("104, 117, 110, 116"), "{text}");
        // "wrong password or damaged" is the message, not the secret.
        let rest = text
            .replace("wrong password or damaged", "")
            .replace("password dropped", "")
            .replace("PasswordCache", "")
            .replace("BadPassword", "")
            .replace("the password is wrong", "")
            .replace("the password does not open", "");
        assert!(!rest.contains(PASSWORD), "{rest}");
    }
}
