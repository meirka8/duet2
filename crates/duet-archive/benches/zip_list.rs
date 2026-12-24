// SPDX-License-Identifier: MIT
//! T-6.1.3 AC: "a 100k-member zip lists in ≤ 500 ms".
//!
//! What is timed, per iteration: opening the archive through a fresh mount
//! table (so the table's index cache is cold: end record, central
//! directory streamed, every member through the sanitiser into the index)
//! plus listing its root through the router (`Vfs::read_dir`, every chunk
//! collected), on a zip on the local disk (`LocalFs`, page cache warm).
//!
//! - `flat`: 100 000 files in the root, so the listing is 100 000 entries
//!   (the worst case for the listing half);
//! - `tree`: 100 000 files in 100 directories of 1000 (the root lists 100;
//!   the index builds 100 directory maps);
//! - `links`: 100 000 symbolic links in the root (not in the AC: the cost
//!   of a link-heavy archive, whose targets are read while parsing);
//! - `infozip`: what a real archive looks like -- 100 000 files under
//!   ~60-byte paths (`project-root/src/module-NNN/submodule-NN/...`),
//!   Info-ZIP's 0x5455 and 0x7875 extra fields in both headers, a zip64
//!   end record; the root lists one directory, the index builds 1000.
//!
//! Run with `cargo bench -p duet-archive --bench zip_list`.

use std::sync::Arc;
use std::time::Duration;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use duet_archive::{ArchiveLimits, register_builtin};
use duet_types::{MountId, Scheme, UnixPathBuf, VPath};
use duet_vfs::{FileSystem, ListOpts, LocalFs, MountTable, MountTableConfig, Vfs};
use futures_util::StreamExt;

const MEMBERS: usize = 100_000;

/// How the bench archive is written.
#[derive(Clone, Copy, PartialEq)]
enum Style {
    /// Bare headers, the classic end record (count wrapped).
    Bare,
    /// Every member a link to `t`.
    Links,
    /// What Info-ZIP 3.0 writes on Linux: an extended timestamp (0x5455)
    /// and Unix UID/GID (0x7875) in both headers, and a zip64 end record.
    InfoZip,
}

/// A zip of stored members named by `name`: empty files, or symbolic
/// links to `t`.
fn zip(name: impl Fn(usize) -> String, style: Style) -> Vec<u8> {
    let links = style == Style::Links;
    let ux: &[u8] = &[0x75, 0x78, 11, 0, 1, 4, 0xe8, 3, 0, 0, 4, 0xe8, 3, 0, 0];
    let (local_extra, cd_extra) = if style == Style::InfoZip {
        let mut l = vec![0x55, 0x54, 9, 0, 3];
        l.extend_from_slice(&1_700_000_000u32.to_le_bytes());
        l.extend_from_slice(&1_700_000_100u32.to_le_bytes());
        l.extend_from_slice(ux);
        let mut c = vec![0x55, 0x54, 5, 0, 3];
        c.extend_from_slice(&1_700_000_000u32.to_le_bytes());
        c.extend_from_slice(ux);
        (l, c)
    } else {
        (Vec::new(), Vec::new())
    };
    let (data, mode): (&[u8], u32) = if links {
        (b"t", 0o120_777)
    } else {
        (b"", 0o100_644)
    };
    let crc = crc32fast::hash(data);
    let mut sizes = Vec::new();
    sizes.extend_from_slice(&crc.to_le_bytes());
    sizes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    sizes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for i in 0..MEMBERS {
        let n = name(i);
        let off = out.len() as u32;
        let p = |v: &mut Vec<u8>, b: &[u8]| v.extend_from_slice(b);
        p(&mut out, &0x0403_4b50u32.to_le_bytes());
        p(&mut out, &20u16.to_le_bytes());
        p(&mut out, &[0; 4]); // flags, method
        p(&mut out, &[0; 4]); // time, date
        p(&mut out, &sizes);
        p(&mut out, &(n.len() as u16).to_le_bytes());
        p(&mut out, &(local_extra.len() as u16).to_le_bytes());
        p(&mut out, n.as_bytes());
        p(&mut out, &local_extra);
        p(&mut out, data);
        p(&mut cd, &0x0201_4b50u32.to_le_bytes());
        p(&mut cd, &((3u16 << 8) | 30).to_le_bytes());
        p(&mut cd, &20u16.to_le_bytes());
        p(&mut cd, &[0; 4]);
        p(&mut cd, &0x5021u16.to_le_bytes()); // 10:01:02
        p(&mut cd, &0x5822u16.to_le_bytes()); // 2024-01-02
        p(&mut cd, &sizes);
        p(&mut cd, &(n.len() as u16).to_le_bytes());
        p(&mut cd, &(cd_extra.len() as u16).to_le_bytes());
        p(&mut cd, &[0; 6]); // comment, disk, internal
        p(&mut cd, &(mode << 16).to_le_bytes());
        p(&mut cd, &off.to_le_bytes());
        p(&mut cd, n.as_bytes());
        p(&mut cd, &cd_extra);
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&cd);
    if style == Style::InfoZip {
        let z64 = out.len() as u64;
        out.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        out.extend_from_slice(&44u64.to_le_bytes());
        out.extend_from_slice(&((3u16 << 8) | 30).to_le_bytes());
        out.extend_from_slice(&45u16.to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&(MEMBERS as u64).to_le_bytes());
        out.extend_from_slice(&(MEMBERS as u64).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u64).to_le_bytes());
        out.extend_from_slice(&u64::from(cd_off).to_le_bytes());
        out.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&z64.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
    }
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    // 100 000 does not fit the classic 16-bit count: write it wrapped, as
    // writers without zip64 do (the reader accepts the wrap).
    let n = if style == Style::InfoZip {
        u16::MAX
    } else {
        (MEMBERS % 65_536) as u16
    };
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn root_of(file: &std::path::Path) -> VPath {
    let container = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
    VPath::new(
        MountId::Nested {
            scheme: Scheme::new("zip").unwrap(),
            parent: Arc::new(container),
        },
        UnixPathBuf::root(),
    )
}

fn table() -> (MountTable, Arc<dyn FileSystem>) {
    let table = MountTable::new(MountTableConfig::default());
    table.register_root(MountId::local(), Arc::new(LocalFs));
    register_builtin(&table, ArchiveLimits::DEFAULT).unwrap();
    let vfs: Arc<dyn FileSystem> = Arc::new(Vfs::new(table.clone()));
    (table, vfs)
}

async fn mount_and_list(table: &MountTable, vfs: &Arc<dyn FileSystem>, root: &VPath) -> usize {
    let _lease = table.mount(root.mount(), "bench").await.unwrap();
    let mut s = vfs.read_dir(root, ListOpts::full());
    let mut n = 0;
    while let Some(chunk) = s.next().await {
        n += chunk.unwrap().len();
    }
    n
}

fn bench(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            "flat",
            MEMBERS,
            zip(|i| format!("file-{i:06}.txt"), Style::Bare),
        ),
        (
            "tree",
            100,
            zip(
                |i| format!("dir-{:03}/file-{i:06}.txt", i % 100),
                Style::Bare,
            ),
        ),
        // Every member a link: each target is read while parsing (through
        // the read-ahead window), and resolved by the index.
        (
            "links",
            MEMBERS,
            zip(|i| format!("link-{i:06}"), Style::Links),
        ),
        // A source tree as Info-ZIP writes it: ~60-byte paths four levels
        // deep, both extra fields, zip64 end record. The root lists one
        // directory.
        (
            "infozip",
            1,
            zip(
                |i| {
                    format!(
                        "project-root/src/module-{:03}/submodule-{:02}/source-file-{i:06}.rs",
                        i % 100,
                        (i / 100) % 10
                    )
                },
                Style::InfoZip,
            ),
        ),
    ];
    let mut group = c.benchmark_group("zip_100k_mount_and_list_root");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(10));
    for (label, expect, bytes) in cases {
        let file = dir.path().join(format!("{label}.zip"));
        std::fs::write(&file, &bytes).unwrap();
        let root = root_of(&file);
        group.bench_function(label, |b| {
            b.iter_batched(
                table,
                |(table, vfs)| {
                    let n = rt.block_on(mount_and_list(&table, &vfs, &root));
                    assert_eq!(n, expect);
                    // Dropped outside the timing: tearing down the index.
                    (table, vfs)
                },
                BatchSize::PerIteration,
            )
        });
    }
    group.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
