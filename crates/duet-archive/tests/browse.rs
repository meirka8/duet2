// SPDX-License-Identifier: MIT
//! What browsing asks of the framework beyond the filesystem itself
//! (Phase 6 plan B5): self-extracting archives are recognised by their
//! content, a mount says how many members it hides, and a slow open
//! reports how far it is.

mod common;
mod tar_util;
mod zip_support;

use common::*;
use duet_archive::Formats;
use duet_types::{Caps, VPath};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{MountOptions, OpenPhase, OpenProgress};
use tar_util::{Comp, TarW, compress, pattern};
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
