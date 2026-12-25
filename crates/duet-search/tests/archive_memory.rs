// SPDX-License-Identifier: MIT
//! What a small archive with long names makes a search inside it keep
//! (T-6.1.11): the only test here, as it counts the program's memory.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use duet_archive::ArchiveLimits;
use duet_search::{ArchiveSearch, ContentSpec, SearchEvent, SearchSink, SearchSpec, run};
use duet_vfs::MountTableConfig;

struct Counting;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: hands everything to the system's allocator; counting does not
// allocate. (`realloc` is the provided one, which comes through here.)
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let now = NOW.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(now, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        NOW.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

const ENTRIES: usize = 4_000;

/// Entries without data, below folders whose path has 3,700 characters.
fn archive(kind: tar::EntryType) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    let folder = format!("{}/", "x".repeat(184)).repeat(20);
    for n in 0..ENTRIES {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(0);
        h.set_mode(0o755);
        tar.append_data(&mut h, format!("{folder}{n}.zip"), &[][..])
            .unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

#[test]
fn long_paths_are_not_kept_for_every_entry() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    // Files to read, archives to enter, and folders to list.
    for (kind, opens_all) in [
        (tar::EntryType::Regular, false),
        (tar::EntryType::Regular, true),
        (tar::EntryType::Directory, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tar.gz");
        let bytes = archive(kind);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&bytes)
            .unwrap();
        drop(bytes);
        let config = MountTableConfig {
            spill_root: Some(dir.path().join("mounts")),
            ..MountTableConfig::default()
        };
        let opens = move |name: &str| opens_all || name.ends_with(".tar.gz");
        let limits = ArchiveLimits::DEFAULT;
        let archives = ArchiveSearch::new(config, limits, rt.handle().clone(), opens).unwrap();
        let spec = SearchSpec {
            roots: vec![dir.path().into()],
            name: "*".into(),
            content: Some(ContentSpec {
                text: "needle".into(),
                ..ContentSpec::default()
            }),
            ..SearchSpec::default()
        };
        let compiled = spec.compile().unwrap().in_archives(archives);
        let sink: SearchSink = Arc::new(|event| {
            if let SearchEvent::Error { path, message } = event {
                panic!("{path:?}: {message}");
            }
        });
        let before = NOW.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let end = run(compiled, sink, Arc::default());
        assert!(end.entries > ENTRIES as u64, "{end:?}");
        let took = PEAK.load(Ordering::Relaxed) - before;
        eprintln!("{kind:?} {opens_all}: {} KiB", took >> 10);
        // With a path for each it would be 15 MB more.
        assert!(took < 6_000_000, "{kind:?} {opens_all}: {took}");
    }
}
