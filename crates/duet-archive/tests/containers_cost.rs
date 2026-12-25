// SPDX-License-Identifier: MIT
//! What listing large containers costs, and what hostile ones can make it
//! cost. One test, alone in its binary: it measures the whole process.

mod common;
mod iso_util;
mod tar_util;

use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

use common::*;
use duet_archive::ArchiveLimits;
use duet_types::{UnixPathBuf, VPath};
use iso_util::*;
use tar_util::{TarW, block, gz};

/// The process's counters, from now on.
struct Cost {
    read: u64,
    rss: u64,
    began: std::time::Instant,
}

impl Cost {
    fn field(file: &str, name: &str) -> u64 {
        let s = std::fs::read_to_string(format!("/proc/self/{file}")).unwrap();
        let line = s.lines().find(|l| l.starts_with(name)).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    fn start() -> Self {
        // 5: reset the peak.
        std::fs::write("/proc/self/clear_refs", "5").unwrap();
        Cost {
            read: Self::field("io", "rchar"),
            rss: Self::field("status", "VmRSS"),
            began: std::time::Instant::now(),
        }
    }

    /// Bytes read, and KiB of memory at most.
    fn end(self, what: &str) -> (u64, u64) {
        let read = Self::field("io", "rchar") - self.read;
        let memory = Self::field("status", "VmHWM").saturating_sub(self.rss);
        eprintln!(
            "{what}: {} KiB read, {} MiB of memory, {:?}",
            read >> 10,
            memory >> 10,
            self.began.elapsed()
        );
        (read, memory)
    }
}

async fn open(scheme: &str, file: &Path) -> Keep {
    let file = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
    keep(World::plain(), &nested(scheme, file)).await
}

/// 4 GiB of files; 20 000 of them. The directories are 3 MiB.
async fn a_4_gib_image(dir: &Path) {
    let n = 200u32;
    let size = (4u64 << 30) / 20_000;
    let data = 10_000;
    let nodes: Vec<N> = (0..100)
        .map(|d| {
            let files = (0..n).map(|f| {
                let at = data + (d * n + f) * (size as u32 / SECTOR as u32);
                N::raw(&format!("file {f}"), at, size as u32, 0)
            });
            N::dir(&format!("folder {d}"), files.collect())
        })
        .collect();
    let img = iso(Names::Rock, &nodes);
    assert!(img.len() < data as usize * SECTOR);
    let path = dir.join("big.iso");
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(&img).unwrap();
    f.set_len((4 << 30) + data as u64 * SECTOR as u64).unwrap();
    let cost = Cost::start();
    let k = open("iso", &path).await;
    let (read, memory) = cost.end("4 GiB image, 20 000 files");
    assert!(read < 2 * img.len() as u64 + (1 << 20), "{read} bytes");
    assert!(memory < 64 << 10, "{memory} KiB");
    assert_eq!(k.lease.hidden_members(), 0);
}

/// 1 GiB of files in an uncompressed `data.tar`: skipped through.
async fn a_1_gib_package(dir: &Path) {
    let mut control = TarW::new();
    let control = control.file("./control", b"Package: big\n").finish();
    let path = dir.join("big.deb");
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(b"!<arch>\n").unwrap();
    f.write_all(&header("debian-binary", "0")).unwrap();
    f.write_all(&header("control.tar", &control.len().to_string()))
        .unwrap();
    f.write_all(&control).unwrap();
    let (files, size) = (1000u64, 1u64 << 20);
    let len = files * (512 + size) + 1024;
    f.write_all(&header("data.tar", &len.to_string())).unwrap();
    let start = f.stream_position().unwrap();
    for i in 0..files {
        f.seek(SeekFrom::Start(start + i * (512 + size))).unwrap();
        let name = format!("./usr/f{i}");
        f.write_all(&block(name.as_bytes(), size, b'0', b""))
            .unwrap();
    }
    f.set_len(start + len).unwrap();
    let cost = Cost::start();
    let _k = open("deb", &path).await;
    // A buffer's worth per member.
    let (read, memory) = cost.end("1 GiB package, 1000 files, uncompressed");
    assert!(read < files * (70 << 10), "{read} bytes");
    assert!(memory < 64 << 10, "{memory} KiB");
}

/// A compressed `data.tar` is read once, and no more.
async fn a_compressed_package(dir: &Path) {
    let mut control = TarW::new();
    let control = gz(&control.file("./control", b"Package: big\n").finish());
    let mut data = TarW::new();
    for i in 0..100 {
        data.file(&format!("./f{i}"), &tar_util::pattern(1 << 20, i));
    }
    let data = gz(&data.finish());
    let bytes = ar_gnu(&[
        (b"debian-binary", b"2.0\n"),
        (b"control.tar.gz", &control),
        (b"data.tar.gz", &data),
    ]);
    // `ar_gnu` starts with a symbol table, which no package has.
    let bytes = [&bytes[..8], &bytes[8 + 60 + 4..]].concat();
    let path = dir.join("gz.deb");
    std::fs::write(&path, &bytes).unwrap();
    let cost = Cost::start();
    let _k = open("deb", &path).await;
    let (read, memory) = cost.end("100 MiB package, gzip");
    assert!(read < bytes.len() as u64 + (1 << 20), "{read} bytes");
    assert!(memory < 64 << 10, "{memory} KiB");
}

/// Directories of nothing but aliases, long names in continuation areas,
/// pieces by the thousand: bounded by the limits, whatever they repeat.
async fn hostile_images() {
    let limits = ArchiveLimits {
        max_members: 200_000,
        ..ArchiveLimits::DEFAULT
    };
    // Each directory lists a thousand moved ones, at the end of a long path.
    let long = "p".repeat(190);
    let mut n: Vec<N> = Vec::new();
    for level in 0..20 {
        let moved = (0..1000).map(|i| {
            let block = 1 << 20 | level << 10 | i;
            N::raw(&format!("m{i}"), block, 2048, 2).field(b"RE", &[])
        });
        n = moved.chain([N::dir(&long, n)]).collect();
    }
    let img = iso(Names::Rock, &n);
    let cost = Cost::start();
    let small_names = ArchiveLimits {
        max_name_bytes: 10 << 20,
        ..limits
    };
    let e = parse_with(&img, small_names).await.unwrap_err();
    let (_, memory) = cost.end("moved directories");
    assert!(e.message().contains("out of their place"), "{e}");
    assert!(memory < 64 << 10, "{memory} KiB");

    // One file in 150 000 pieces.
    let nodes: Vec<N> = (0..150_000u32)
        .map(|i| N::raw("F", 19 + i % 2, 1, if i == 149_999 { 0 } else { 0x80 }))
        .collect();
    let img = iso(Names::Plain, &nodes);
    let cost = Cost::start();
    let i = parse_with(&img, limits).await.unwrap();
    let (_, memory) = cost.end("a file in pieces");
    assert_eq!(i.total_size(), 150_000);
    assert!(memory < 64 << 10, "{memory} KiB");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_and_hostile_containers_stay_cheap() {
    let dir = tempfile::tempdir().unwrap();
    a_4_gib_image(dir.path()).await;
    a_1_gib_package(dir.path()).await;
    a_compressed_package(dir.path()).await;
    hostile_images().await;
}
