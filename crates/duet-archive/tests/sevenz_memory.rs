// SPDX-License-Identifier: MIT
//! Memory a hostile 7z can make Duet take. One test, alone in its binary:
//! it measures the whole process.

mod common;
mod sevenz_support;
mod tar_util;

use duet_archive::sevenz::MIN_CHARGE;
use sevenz_support::*;
use tar_util::pattern;
use tokio::io::AsyncReadExt;

/// The process's memory high-water mark, counted from now.
struct HighWater(u64);

impl HighWater {
    fn read(field: &str) -> u64 {
        let s = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = s.lines().find(|l| l.starts_with(field)).unwrap();
        line.split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u64>()
            .unwrap()
            << 10
    }

    fn start() -> Self {
        // 5: reset the peak.
        std::fs::write("/proc/self/clear_refs", "5").unwrap();
        HighWater(Self::read("VmRSS"))
    }

    fn grown(&self) -> u64 {
        Self::read("VmHWM").saturating_sub(self.0)
    }
}

async fn a_huge_declared_dictionary_costs_nothing() {
    let data = pattern(100_000, 1);
    // LZMA2's 4 GiB: the data is all a dictionary has to hold.
    let mut b = B::lzma2(vec![E::file("a", data.clone())]);
    b.props = vec![40];
    let raw = Raw::new(&sevenz(&[b])).await;
    let water = HighWater::start();
    assert!(raw.read("a").await == data);
    assert!(water.grown() < 64 << 20, "{} MiB", water.grown() >> 20);
    assert_eq!(raw.state.decoder_memory().peak(), MIN_CHARGE);

    // PPMd's model is as large as it says, whatever the data.
    let mut b = B::copy(vec![E::file("a", data)]);
    b.id = vec![3, 4, 1];
    b.props = vec![6, 0, 0, 0, 0xf0];
    let raw = Raw::new(&sevenz(&[b])).await;
    let water = HighWater::start();
    let e = raw.try_open("a").await.err().unwrap();
    assert!(e.message().contains("MiB of memory"), "{e}");
    assert!(water.grown() < 32 << 20);
    assert_eq!(raw.state.decoders_started(), 0);
}

/// A table of contents that unpacks to far more than it takes: names of
/// zeros, by LZMA2.
async fn a_huge_header_is_refused_early() {
    let mut b = B::copy(Vec::new());
    b.packed = lzma2(&vec![0u8; 700 << 20]);
    // Packed streams, folder and size, as in any header, after its own id.
    let mut h = vec![0x17, 0x06, 0, 1, 0x09, 0xff];
    h.extend((b.packed.len() as u64).to_le_bytes());
    h.extend([0, 0x07, 0x0b, 1, 0, 1, 0x21, 0x21, 1, 30, 0x0c, 0xff]);
    h.extend((700u64 << 20).to_le_bytes());
    h.extend([0, 0]);
    let bytes = container(&b.packed, &h);
    let water = HighWater::start();
    let e = index_error(&bytes).await;
    assert!(e.message().contains("MiB of memory"), "{e}");
    assert!(water.grown() < 64 << 20, "{} MiB", water.grown() >> 20);
}

async fn thousands_of_small_blocks_stay_small() {
    let members: Vec<_> = (0..4000)
        .map(|i| (format!("f{i}"), format!("contents of {i}").into_bytes()))
        .collect();
    let blocks: Vec<B> = members
        .iter()
        .map(|(n, d)| B::lzma2(vec![E::file(n, d.clone())]))
        .collect();
    let bytes = sevenz(&blocks);
    let water = HighWater::start();
    let raw = Raw::new(&bytes).await;
    // All open at once, each with a byte read, then finished.
    let mut open = Vec::new();
    for (name, _) in &members {
        open.push(raw.open(name).await);
    }
    for (r, (_, data)) in open.iter_mut().zip(&members) {
        let mut v = Vec::new();
        r.read_to_end(&mut v).await.unwrap();
        assert_eq!(&v, data);
    }
    assert!(water.grown() < 128 << 20, "{} MiB", water.grown() >> 20);
    assert_eq!(raw.state.idle_decoders(), 0, "their blocks are at an end");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hostile_archives_take_little_memory() {
    a_huge_declared_dictionary_costs_nothing().await;
    a_huge_header_is_refused_early().await;
    thousands_of_small_blocks_stay_small().await;
}
