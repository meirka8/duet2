// SPDX-License-Identifier: MIT
//! T-6.1.3 (decryption): encrypted zip members against archives made by
//! 7-Zip 26.06 (AE-2, all key sizes; ZipCrypto checked by CRC), libarchive
//! 3.8.11 (AE-1 for the larger members, AE-2 for the small ones) and
//! Info-ZIP 3.0 (ZipCrypto checked by time, data descriptors) in
//! `tests/fixtures/zip/encrypted/`; wrong passwords, tampering, truncation,
//! seeks and the session password cache. `zip_crypto_trust.rs` has nested
//! archives, changing and failing containers; `zip_secrecy.rs` the logs.

mod common;
mod zip_crypto_support;
mod zip_support;

use std::io::SeekFrom;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use async_trait::async_trait;
use common::*;
use duet_archive::zip::WrongPasswordOrDamaged;
use duet_types::{Caps, ErrorKind, MountId};
use duet_vfs::mount::{Secret, SecretSource};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use zip_crypto_support::*;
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
    let mut archives: Vec<(&str, Vec<u8>, &str)> =
        all().map(|f| (f, fixture(f), large(f))).collect();
    // Past the bytes one poll may skip, and the 16-bit block counter.
    let d: Vec<u8> = (0..700_000u32)
        .flat_map(|i| (i * 7).to_le_bytes())
        .collect();
    for (what, m) in [
        ("2.8 MB AES", M::file("big", &d).aes(2)),
        ("2.8 MB ZipCrypto", M::file("big", &d).zipcrypto()),
        ("2.8 MB deflated AES", M::file("big", &d).deflated().aes(1)),
    ] {
        archives.push((what, zip(&[m]), "big"));
    }
    for (f, bytes, name) in archives {
        let o = Opened::unlocked(&bytes);
        let want = o.read(name).await.unwrap();
        let len = want.len() as u64;
        let mut r = o.open(name).await.unwrap();
        // A fixed pseudo-random walk, past the end now and then.
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for i in 0..if len > 1 << 20 { 30 } else { 200 } {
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

/// Every way of reading `name` (one of `size` bytes) to its end fails.
async fn never_looks_complete(o: &Opened, name: &str, size: usize, what: &str) {
    for way in 0..3 {
        // The last failure dropped it.
        o.password(PASSWORD);
        let mut r = match o.open(name).await {
            // The salt or the verifier.
            Err(e) => {
                assert_eq!(e.kind(), ErrorKind::BadPassword, "{what}: {e}");
                return;
            }
            Ok(r) => r,
        };
        let e = match way {
            0 => r.read_to_end(&mut Vec::new()).await.unwrap_err(),
            // A reader that takes exactly the declared size.
            1 if size > 0 => r.read_exact(&mut vec![0u8; size]).await.unwrap_err(),
            1 => continue,
            // One that seeks to the last byte.
            _ => {
                r.seek(SeekFrom::Start(size.saturating_sub(1) as u64))
                    .await
                    .unwrap();
                r.read(&mut [0u8; 1]).await.unwrap_err()
            }
        };
        assert!(WrongPasswordOrDamaged::is(&e), "{what}: {e}");
        assert!(!o.cache.contains(o.root.mount()), "{what}");
    }
}

#[tokio::test]
async fn tampered_7zip_members_never_look_complete() {
    tampered_members_never_look_complete(&AES[..6]).await;
}

#[tokio::test]
async fn tampered_libarchive_members_never_look_complete() {
    tampered_members_never_look_complete(&AES[6..]).await;
}

async fn tampered_members_never_look_complete(fixtures: &[&str]) {
    for &f in fixtures {
        let good = fixture(f);
        // One archive per fixture: a copy of a member for every byte
        // changed in it.
        let mut copies = Vec::new();
        for (name, size) in [
            ("small.txt", 10),
            ("empty.txt", 0),
            (large(f), if f.contains("stored") { 5000 } else { 36_000 }),
        ] {
            if name == "empty.txt" && f.starts_with("libarchive") {
                // libarchive leaves empty members unencrypted.
                continue;
            }
            if name != large(f) && f.starts_with("7z") && !f.contains("stored") {
                // 7-Zip stores the small ones whatever it is asked: the
                // same members as in the `_stored` archive.
                continue;
            }
            let m = member_of(&good, name);
            let len = m.payload.as_ref().unwrap().len();
            // Every byte of a small member: salt, verifier, data, code. Of
            // a large one, some of each and the whole code.
            let step = if len < 60 { 1 } else { len / 15 };
            for at in (0..len - 10).step_by(step).chain(len - 10..len) {
                let mut m = m.clone();
                m.name = format!("{name}-{at}").into_bytes();
                m.payload.as_mut().unwrap()[at] ^= 0x10;
                copies.push((m, size));
            }
            // And one as it was, so a copy is known to read.
            copies.push((m, size));
        }
        let members: Vec<M> = copies.iter().map(|(m, _)| m.clone()).collect();
        let o = Opened::unlocked(&zip(&members));
        let _tab = o.w.table.mount(o.root.mount(), "tab").await.unwrap();
        for (m, size) in &copies {
            let name = std::str::from_utf8(&m.name).unwrap();
            if name.contains('-') {
                never_looks_complete(&o, name, *size, &format!("{f} {name}")).await;
            } else {
                o.password(PASSWORD);
                assert_eq!(o.read(name).await.unwrap().len(), *size);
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
    never_looks_complete(&Opened::unlocked(&bad), "x", 7, "junk").await;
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
    let (s, d, z) = (
        &b"stored contents"[..],
        &b"deflated deflated deflated"[..],
        &b"weak cipher"[..],
    );
    // One member each: a changed byte then costs one key derivation.
    for (want, m) in [
        (s, M::file("x", s).aes(2)),
        (d, M::file("x", d).deflated().aes(1)),
        (z, M::file("x", z).zipcrypto()),
    ] {
        let good = zip(&[m]);
        for at in 0..good.len() {
            for flip in [0x01, 0x80] {
                let mut bad = good.clone();
                bad[at] ^= flip;
                let o = Opened::unlocked(&bad);
                let Ok(mut r) = o.open("x").await else {
                    continue;
                };
                let mut got = Vec::new();
                if r.read_to_end(&mut got).await.is_ok() {
                    assert_eq!(got, want, "byte {at} ^ {flip:#x}");
                }
            }
        }
    }
}

/// One changed byte in the directory of an archive with several members:
/// no member reads as another one, also when the change makes its entry
/// point at another member's data.
#[tokio::test]
async fn no_directory_change_yields_another_members_data() {
    // Two members alike in all but name and contents: AE-2 has no CRC-32,
    // and one password opens both, so the data alone does not tell.
    let (a, b) = (vec![b'a'; 58], vec![b'b'; 58]);
    let c = b"weak cipher".to_vec();
    let good = zip(&[
        M::file("a", &a).aes(2),
        M::file("b", &b).aes(2),
        M::file("c", &c).deflated().zipcrypto(),
    ]);
    // `b`'s header is one bit away from `a`'s.
    let second = good
        .windows(5)
        .skip(4)
        .position(|w| w[..4] == *b"PK\x03\x04");
    assert_eq!(second.map(|n| n + 4), Some(0x80));
    assert_eq!(good[0x80 + 30], b'b');
    let directory = good
        .windows(4)
        .position(|w| w == b"PK\x01\x02")
        .expect("a directory");
    for at in directory..good.len() {
        for flip in [0x01, 0x80] {
            let mut bad = good.clone();
            bad[at] ^= flip;
            let o = Opened::unlocked(&bad);
            for (name, want) in [("a", &a), ("b", &b), ("c", &c)] {
                let Ok(mut r) = o.open(name).await else {
                    continue;
                };
                let mut got = Vec::new();
                if r.read_to_end(&mut got).await.is_ok() {
                    assert!(got == *want, "{name}: byte {at} ^ {flip:#x}");
                }
            }
        }
    }
}
