//! T-6.1.4's AC: "Random access into a 2 GB `.tar.zst` does not
//! re-decompress from the start after the index is built".
//!
//! Generates a multi-frame `.tar.zst` (2 GiB of tar stream by default,
//! 512 members of 4 MiB, zstd level 1 in 8 MiB frames, about 2:1
//! compressible data) in a temp dir, indexes it once through the real
//! `tar:` provider over `LocalFs` (timed and printed), then measures:
//!
//! - `last_member_4MiB`: reading the whole last member (the worst case for
//!   a decoder that starts at the beginning);
//! - `seek_64KiB_near_end`: a 64 KiB read in the middle of a member near
//!   the end.
//!
//! After the timed runs it prints the bytes decompressed per read (the
//! seek index's counter) and fails if a read decompressed more than the
//! member plus two frames, i.e. if it started from anywhere but the
//! nearest frame.
//!
//! Then the same tar as a **single frame** (what `tar --zstd` writes),
//! indexed with the spill cache on (a scratch area in the temp dir):
//! index time with and without the tail ring, then
//!
//! - `solid_last_member_4MiB`: the last member, from the tail ring;
//! - `solid_middle_member_reread_4MiB`: a member in the middle read again
//!   (and seeked in backwards) after a first read, from its member spill.
//!
//! The first read of that middle member (decoded from the start of the
//! stream) is timed once and printed.
//!
//! `DUET_BENCH_TAR_MIB=<n>` changes the size (e.g. 256 for a quick run).
//! Not part of the CI bench gate (generation writes ~1 GiB).

use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use criterion::{Criterion, criterion_group, criterion_main};
use duet_archive::ArchiveFormat;
use duet_archive::tar::{TarFormat, seek_index_of};
use duet_archive::{ArchiveLimits, ArchiveProvider};
use duet_types::{MountId, Scheme, UnixPathBuf, VPath};
use duet_vfs::mount::{MountOptions, MountSource, ScratchSpace};
use duet_vfs::{FileSystem, LocalFs, TypedProvider};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const MEMBER: usize = 4 << 20;
const FRAME: usize = 8 << 20;

fn header(name: &str, size: u64) -> [u8; 512] {
    let mut b = [0u8; 512];
    b[..name.len()].copy_from_slice(name.as_bytes());
    b[100..107].copy_from_slice(b"0000644");
    b[108..115].copy_from_slice(b"0001750");
    b[116..123].copy_from_slice(b"0001750");
    b[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
    b[136..147].copy_from_slice(b"14524770000");
    b[156] = b'0';
    b[257..263].copy_from_slice(b"ustar\0");
    b[263..265].copy_from_slice(b"00");
    b[148..156].copy_from_slice(b"        ");
    let sum: u64 = b.iter().map(|&c| u64::from(c)).sum();
    b[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    b
}

fn member_data(i: usize) -> Vec<u8> {
    let mut x = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut v = Vec::with_capacity(MEMBER);
    while v.len() < MEMBER {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let b = x.to_le_bytes();
        v.extend_from_slice(&b[..4]);
        v.extend_from_slice(&[b[4] & 0x0f; 4]);
    }
    v
}

/// Writes the tar stream to `out` as zstd frames of `FRAME` bytes.
struct Frames<W: Write> {
    out: W,
    pending: Vec<u8>,
    compressed: u64,
}

impl<W: Write> Frames<W> {
    fn write(&mut self, data: &[u8]) {
        self.pending.extend_from_slice(data);
        while self.pending.len() >= FRAME {
            let rest = self.pending.split_off(FRAME);
            self.flush_frame();
            self.pending = rest;
        }
    }

    fn flush_frame(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let f = zstd::bulk::compress(&self.pending, 1).unwrap();
        self.compressed += f.len() as u64;
        self.out.write_all(&f).unwrap();
        self.pending.clear();
    }
}

/// The same tar stream as one zstd frame.
fn generate_solid(path: &std::path::Path, members: usize) {
    let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut e = zstd::stream::Encoder::new(file, 1).unwrap();
    for i in 0..members {
        e.write_all(&header(&format!("m{i:05}"), MEMBER as u64))
            .unwrap();
        e.write_all(&member_data(i)).unwrap();
    }
    e.write_all(&[0u8; 1024]).unwrap();
    e.finish().unwrap().flush().unwrap();
}

fn generate(path: &std::path::Path, members: usize) {
    let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut w = Frames {
        out: file,
        pending: Vec::new(),
        compressed: 0,
    };
    for i in 0..members {
        w.write(&header(&format!("m{i:05}"), MEMBER as u64));
        w.write(&member_data(i));
    }
    w.write(&[0u8; 1024]);
    w.flush_frame();
    w.out.flush().unwrap();
}

fn bench_tar_seek(c: &mut Criterion) {
    let mib: usize = std::env::var("DUET_BENCH_TAR_MIB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2048);
    let members = (mib << 20) / (MEMBER + 512);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.tar.zst");
    let started = Instant::now();
    generate(&path, members);
    let size = std::fs::metadata(&path).unwrap().len();
    eprintln!(
        "tar_seek: {members} members, {} MiB of tar in {} MiB of zstd, generated in {:?}",
        (members * (MEMBER + 512)) >> 20,
        size >> 20,
        started.elapsed()
    );

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let container = VPath::local(UnixPathBuf::from_os_lossy(path.as_os_str()).unwrap());
    let id = MountId::Nested {
        scheme: Scheme::new("tar").unwrap(),
        parent: Arc::new(container.clone()),
    };
    let src = MountSource {
        id: id.clone(),
        fs: Arc::new(LocalFs),
        path: container,
        size,
        spilled: false,
        confidential: false,
        options: MountOptions::default(),
    };
    let provider = ArchiveProvider::new(TarFormat::default(), ArchiveLimits::DEFAULT);
    let started = Instant::now();
    let index = rt
        .block_on(TypedProvider::open_index(&provider, &src))
        .unwrap();
    let indexed = started.elapsed();
    let seek = seek_index_of(&index).unwrap();
    let points = seek.index().unwrap().points.len();
    eprintln!("tar_seek: index built in {indexed:?} ({points} checkpoints)");
    let fs: Arc<dyn FileSystem> = TypedProvider::instantiate(&provider, src, index).unwrap();
    let root = VPath::new(id, UnixPathBuf::root());
    let last = root.join(&format!("m{:05}", members - 1)).unwrap();
    let near_end = root.join(&format!("m{:05}", members - 3)).unwrap();

    let mut g = c.benchmark_group("tar_seek");
    g.sample_size(20).measurement_time(Duration::from_secs(10));
    g.bench_function("last_member_4MiB", |b| {
        b.iter(|| {
            rt.block_on(async {
                let mut r = fs.open_read(&last).await.unwrap();
                let mut v = Vec::with_capacity(MEMBER);
                r.read_to_end(&mut v).await.unwrap();
                assert_eq!(v.len(), MEMBER);
            })
        })
    });
    g.bench_function("seek_64KiB_near_end", |b| {
        b.iter(|| {
            rt.block_on(async {
                let mut r = fs.open_read(&near_end).await.unwrap();
                r.seek(std::io::SeekFrom::Start((MEMBER / 2) as u64))
                    .await
                    .unwrap();
                let mut v = vec![0u8; 64 * 1024];
                r.read_exact(&mut v).await.unwrap();
            })
        })
    });
    g.finish();

    // The AC itself: one more read, counted.
    let before = seek.decoded_bytes();
    let data = rt.block_on(async {
        let mut r = fs.open_read(&last).await.unwrap();
        let mut v = Vec::new();
        r.read_to_end(&mut v).await.unwrap();
        v
    });
    let decoded = seek.decoded_bytes() - before;
    assert!(data == member_data(members - 1), "wrong bytes");
    eprintln!(
        "tar_seek: reading the last member decompressed {decoded} bytes ({} MiB) of a {} MiB stream",
        decoded >> 20,
        (members * (MEMBER + 512)) >> 20
    );
    assert!(
        decoded <= (MEMBER + 2 * FRAME) as u64,
        "random access decompressed {decoded} bytes: it did not start at a nearby frame"
    );
}

fn bench_solid(c: &mut Criterion) {
    let mib: usize = std::env::var("DUET_BENCH_TAR_MIB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2048);
    let members = (mib << 20) / (MEMBER + 512);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("solid.tar.zst");
    let started = Instant::now();
    generate_solid(&path, members);
    let size = std::fs::metadata(&path).unwrap().len();
    eprintln!(
        "tar_seek solid: one zstd frame, {} MiB, generated in {:?}",
        size >> 20,
        started.elapsed()
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let container = VPath::local(UnixPathBuf::from_os_lossy(path.as_os_str()).unwrap());
    let id = MountId::Nested {
        scheme: Scheme::new("tar").unwrap(),
        parent: Arc::new(container.clone()),
    };
    let mut src = MountSource {
        id: id.clone(),
        fs: Arc::new(LocalFs),
        path: container,
        size,
        spilled: false,
        confidential: false,
        options: MountOptions::default(),
    };
    let fmt = TarFormat::default();
    let provider = ArchiveProvider::new(fmt, ArchiveLimits::DEFAULT);
    let started = Instant::now();
    rt.block_on(TypedProvider::open_index(&provider, &src))
        .unwrap();
    eprintln!(
        "tar_seek solid: index built without a ring in {:?}",
        started.elapsed()
    );
    src.options.scratch = Some(ScratchSpace::standalone(dir.path().join("mounts"), None));
    let started = Instant::now();
    let index = rt
        .block_on(TypedProvider::open_index(&provider, &src))
        .unwrap();
    let seek = seek_index_of(&index).unwrap();
    eprintln!(
        "tar_seek solid: index built with the tail ring in {:?} (ring {:?})",
        started.elapsed(),
        seek.ring().map(|r| r.range())
    );
    let state = fmt.mount_state(&src, &index).unwrap();
    let open = |n: usize| {
        let p = UnixPathBuf::new(&format!("/m{n:05}")).unwrap();
        let id = index.lookup(&p, true).unwrap();
        index.file(id).unwrap()
    };
    let read = |n: usize, seek_back: bool| {
        rt.block_on(async {
            let mut r = fmt.open_member(&src, &state, open(n)).await.unwrap();
            let mut v = Vec::with_capacity(MEMBER);
            r.read_to_end(&mut v).await.unwrap();
            assert_eq!(v.len(), MEMBER);
            if seek_back {
                r.seek(std::io::SeekFrom::Start(1000)).await.unwrap();
                let mut b = [0u8; 4096];
                r.read_exact(&mut b).await.unwrap();
            }
        })
    };
    let middle = members / 2;
    let before = seek.decoded_bytes();
    let started = Instant::now();
    read(middle, false);
    eprintln!(
        "tar_seek solid: first read of the middle member: {:?}, {} MiB decompressed",
        started.elapsed(),
        (seek.decoded_bytes() - before) >> 20
    );
    let mut g = c.benchmark_group("tar_seek");
    g.sample_size(20).measurement_time(Duration::from_secs(10));
    g.bench_function("solid_last_member_4MiB", |b| {
        b.iter(|| read(members - 1, false))
    });
    g.bench_function("solid_middle_member_reread_4MiB", |b| {
        b.iter(|| read(middle, true))
    });
    g.finish();
    let before = seek.decoded_bytes();
    read(members - 1, true);
    read(middle, true);
    let decoded = seek.decoded_bytes() - before;
    eprintln!("tar_seek solid: last member and middle re-read decompressed {decoded} bytes");
    assert_eq!(decoded, 0, "the spill cache did not serve them");
}

criterion_group!(benches, bench_tar_seek, bench_solid);
criterion_main!(benches);
