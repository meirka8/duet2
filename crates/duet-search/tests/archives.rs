// SPDX-License-Identifier: MIT
//! Searching inside archives (T-6.1.11).

use std::collections::HashSet;
use std::io::{Cursor, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use duet_archive::{ArchiveLimits, Formats};
use duet_search::{
    ArchiveSearch, ContentSpec, HitLimits, KindFilter, SearchEvent, SearchHit, SearchProgress,
    SearchSink, SearchSpec, SkippedArchive, run, start,
};
use duet_types::{Caps, ErrorKind, MetaPatch, Metadata, MountId, Result, Scheme, VPath};
use duet_vfs::mount::{CacheDirProblem, CacheDirRefused};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    LocalFs, Mode, MountTable, MountTableConfig, RemoveKind, RenameFlags, Vfs, VolumeStats,
    WriteOpts,
};
use futures_core::stream::BoxStream;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncSeek, ReadBuf};
use tokio::runtime::Runtime;

// ------------------------------------------------------------ archives

struct Member<'a> {
    name: &'a str,
    data: &'a [u8],
    encrypted: bool,
    crc: Option<u32>,
    mode: u32,
}

fn file<'a>(name: &'a str, data: &'a [u8]) -> Member<'a> {
    Member {
        name,
        data,
        encrypted: false,
        crc: None,
        mode: 0o100_644,
    }
}

/// A zip of stored members, dated 2024-01-01.
fn zip_of(members: &[Member]) -> Vec<u8> {
    let (mut out, mut dir) = (Vec::new(), Vec::new());
    for m in members {
        let at = out.len() as u32;
        let mut common = Vec::new();
        common.extend(u16::from(m.encrypted).to_le_bytes());
        common.extend(0u16.to_le_bytes()); // stored
        common.extend(0u16.to_le_bytes());
        common.extend(((44u16 << 9) | (1 << 5) | 1).to_le_bytes());
        common.extend(m.crc.unwrap_or(crc32fast::hash(m.data)).to_le_bytes());
        common.extend((m.data.len() as u32).to_le_bytes());
        // An encrypted one's data begins with 12 bytes of its encryption.
        let size = m.data.len() - if m.encrypted { 12 } else { 0 };
        common.extend((size as u32).to_le_bytes());
        common.extend((m.name.len() as u16).to_le_bytes());
        common.extend(0u16.to_le_bytes());
        out.extend(b"PK\x03\x04\x14\x00");
        out.extend(&common);
        out.extend(m.name.as_bytes());
        out.extend(m.data);
        dir.extend(b"PK\x01\x02\x1e\x03\x14\x00");
        dir.extend(&common);
        dir.extend([0; 6]);
        dir.extend((m.mode << 16).to_le_bytes());
        dir.extend(at.to_le_bytes());
        dir.extend(m.name.as_bytes());
    }
    let n = (members.len() as u16).to_le_bytes();
    let at = out.len() as u32;
    out.extend(&dir);
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend(n);
    out.extend(n);
    out.extend((dir.len() as u32).to_le_bytes());
    out.extend(at.to_le_bytes());
    out.extend([0; 2]);
    out
}

fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let members: Vec<Member> = files.iter().map(|(n, d)| file(n, d)).collect();
    zip_of(&members)
}

fn tar_gz(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for (name, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, name, data.as_slice()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// One solid block.
fn sevenz(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};
    let mut w = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    let level = sevenz_rust2::encoder_options::Lzma2Options::from_level(1);
    w.set_content_methods(vec![level.into()]);
    let entries = files.iter().map(|(n, _)| ArchiveEntry::new_file(n));
    let data = files
        .iter()
        .map(|(_, d)| SourceReader::new(Cursor::new(d.clone())));
    w.push_archive_entries(entries.collect(), data.collect())
        .unwrap();
    w.finish().unwrap().into_inner()
}

/// A cabinet of one stored file, without the optional checksum.
fn cab(name: &str, data: &[u8]) -> Vec<u8> {
    let size = data.len() as u16;
    let data_at = 36 + 8 + 16 + name.len() as u32 + 1;
    let mut out = b"MSCF\0\0\0\0".to_vec();
    out.extend((data_at + 8 + data.len() as u32).to_le_bytes());
    out.extend([0; 4]);
    out.extend(44u32.to_le_bytes());
    // Version 1.3, one folder, one file.
    out.extend([0, 0, 0, 0, 3, 1, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
    out.extend(data_at.to_le_bytes());
    out.extend([1, 0, 0, 0]);
    out.extend(u32::from(size).to_le_bytes());
    out.extend([0; 6]);
    out.extend(((44u16 << 9) | (1 << 5) | 1).to_le_bytes());
    out.extend([0, 0, 0x20, 0]);
    out.extend(name.as_bytes());
    out.extend([0; 5]);
    out.extend(size.to_le_bytes());
    out.extend(size.to_le_bytes());
    out.extend(data);
    out
}

/// A package of one file, not compressed.
fn rpm(name: &str, data: &[u8]) -> Vec<u8> {
    let table = |values: &[(u32, &str)]| {
        let (mut index, mut store) = (Vec::new(), Vec::new());
        for (tag, text) in values {
            for n in [*tag, 6, store.len() as u32, 1] {
                index.extend(n.to_be_bytes());
            }
            store.extend(text.as_bytes());
            store.push(0);
        }
        let mut out = vec![0x8e, 0xad, 0xe8, 1, 0, 0, 0, 0];
        out.extend((values.len() as u32).to_be_bytes());
        out.extend((store.len() as u32).to_be_bytes());
        [out, index, store].concat()
    };
    let mut out = vec![0; 96];
    out[..5].copy_from_slice(&[0xed, 0xab, 0xee, 0xdb, 3]);
    out.extend(table(&[(1002, "none")]));
    out.resize(out.len().next_multiple_of(8), 0);
    out.extend(table(&[(1000, "demo"), (1124, "cpio")]));
    let mut cpio = Vec::new();
    for (name, mode, data) in [(name, 0o100_644, data), ("TRAILER!!!", 0, b"")] {
        cpio.extend(b"070701");
        let (size, len) = (data.len(), name.len() + 1);
        for n in [1, mode, 0, 0, 1, 1_700_000_000, size, 0, 0, 0, 0, len, 0] {
            cpio.extend(format!("{n:08x}").bytes());
        }
        cpio.extend(name.as_bytes());
        cpio.push(0);
        cpio.resize(cpio.len().next_multiple_of(4), 0);
        cpio.extend(data);
        cpio.resize(cpio.len().next_multiple_of(4), 0);
    }
    out.extend(cpio);
    out
}

/// RAR 5 without a file in it.
fn rar() -> Vec<u8> {
    let mut out = b"Rar!\x1a\x07\x01\0".to_vec();
    for header in [[3, 1, 0, 0], [3, 5, 0, 0]] {
        out.extend(crc32fast::hash(&header).to_le_bytes());
        out.extend(header);
    }
    out
}

/// Bytes that do not compress.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let next = |_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 32) as u8
    };
    (0..len).map(next).collect()
}

// ------------------------------------------------------------ the search

struct World {
    dir: tempfile::TempDir,
    rt: Option<Runtime>,
    limits: ArchiveLimits,
}

impl Drop for World {
    fn drop(&mut self) {
        // One of the tests leaves a read that never ends.
        self.rt.take().unwrap().shutdown_background();
    }
}

struct Outcome {
    hits: Vec<SearchHit>,
    skipped: Vec<SkippedArchive>,
    progress: SearchProgress,
    root: PathBuf,
}

impl Outcome {
    fn names(&self) -> Vec<String> {
        let name = |h: &SearchHit| duet_search::relative_name(&self.root, &h.shown());
        let mut names: Vec<String> = self.hits.iter().map(name).collect();
        names.sort();
        names
    }

    /// Path, reason, and whether it was searched in part.
    fn skips(&self) -> Vec<(String, ErrorKind, bool)> {
        let skip = |s: &SkippedArchive| {
            let name = duet_search::relative_name(&self.root, &s.path);
            (name, s.reason, s.partly)
        };
        let mut skips: Vec<_> = self.skipped.iter().map(skip).collect();
        skips.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(skips.len() as u64, self.progress.archives_skipped);
        skips
    }
}

fn opens(name: &str) -> bool {
    assert!(name != "panic.zip", "a bug in a parser");
    [".zip", ".tar.gz", ".7z"].iter().any(|e| name.ends_with(e))
}

impl World {
    fn new() -> World {
        World {
            dir: tempfile::tempdir().unwrap(),
            rt: Some(
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap(),
            ),
            limits: ArchiveLimits::DEFAULT,
        }
    }

    fn rt(&self) -> &Runtime {
        self.rt.as_ref().unwrap()
    }

    /// The folder searched.
    fn root(&self) -> PathBuf {
        self.dir.path().join("tree")
    }

    fn put(&self, name: &str, data: &[u8]) -> PathBuf {
        let path = self.root().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(data)
            .unwrap();
        path
    }

    fn archives(&self) -> ArchiveSearch {
        self.archives_that(opens)
    }

    fn archives_that(&self, opens: impl Fn(&str) -> bool + Send + Sync + 'static) -> ArchiveSearch {
        self.archives_with(self.dir.path().join("mounts"), opens)
    }

    /// `copies`: the folder for temporary copies.
    fn archives_with(
        &self,
        copies: PathBuf,
        opens: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> ArchiveSearch {
        let config = MountTableConfig {
            spill_root: Some(copies),
            ..MountTableConfig::default()
        };
        ArchiveSearch::new(config, self.limits, self.rt().handle().clone(), opens).unwrap()
    }

    /// A table as the panels have it.
    fn panels(&self) -> MountTable {
        let config = MountTableConfig {
            spill_root: Some(self.dir.path().join("mounts")),
            ..MountTableConfig::default()
        };
        let table = MountTable::with_runtime(config, self.rt().handle().clone());
        table.register_root(MountId::local(), Arc::new(LocalFs));
        let formats = Formats::builtin();
        formats.register_all(&table, self.limits).unwrap();
        table
    }

    fn spec(&self, name: &str, content: Option<&str>) -> SearchSpec {
        SearchSpec {
            roots: vec![self.root()],
            name: name.into(),
            content: content.map(|text| ContentSpec {
                text: text.into(),
                ..ContentSpec::default()
            }),
            ..SearchSpec::default()
        }
    }

    fn search(&self, spec: SearchSpec) -> Outcome {
        self.search_with(spec, self.archives())
    }

    fn search_with(&self, spec: SearchSpec, archives: ArchiveSearch) -> Outcome {
        let table = archives.table().clone();
        assert_eq!(table.config().index_cache, 0);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sent = events.clone();
        let sink: SearchSink = Arc::new(move |event| sent.lock().unwrap().push(event));
        let compiled = spec.compile().unwrap().in_archives(archives);
        let progress = run(compiled, sink, Arc::default());
        assert_eq!(table.live(), [], "every archive is given back");
        assert_eq!(progress.archive, None);
        let (mut hits, mut skipped) = (Vec::new(), Vec::new());
        for event in std::mem::take(&mut *events.lock().unwrap()) {
            match event {
                SearchEvent::Hits(batch) => hits.extend(batch),
                SearchEvent::ArchiveSkipped(s) => skipped.push(s),
                SearchEvent::Error { path, message } => panic!("{path:?}: {message}"),
                SearchEvent::Progress(_) | SearchEvent::Finished { .. } => {}
            }
        }
        assert_eq!(hits.len() as u64, progress.hits);
        Outcome {
            hits,
            skipped,
            progress,
            root: spec.roots[0].clone(),
        }
    }
}

/// `at` in the archive `file`, the way a panel names it.
fn nested(scheme: &str, container: VPath, at: &str) -> VPath {
    let mount = MountId::Nested {
        scheme: Scheme::new(scheme).unwrap(),
        parent: Arc::new(container),
    };
    VPath::new(mount, at.parse().unwrap())
}

fn local(path: &Path) -> VPath {
    VPath::local(path.to_str().unwrap().parse().unwrap())
}

// ------------------------------------------------------------ tests

#[test]
fn archives_are_searched_when_asked_for() {
    let w = World::new();
    let archive = w.put(
        "a.zip",
        &zip(&[("docs/x.txt", b"needle"), ("y.txt", b"hay")]),
    );
    w.put("x.txt", b"a needle");

    let spec = w.spec("*.txt", Some("needle"));
    let sink: SearchSink = Arc::new(|_| {});
    let progress = run(spec.clone().compile().unwrap(), sink, Arc::default());
    assert_eq!((progress.hits, progress.archives), (1, 0), "off by default");

    let found = w.search(spec);
    assert_eq!(found.names(), ["a.zip/docs/x.txt", "x.txt"]);
    assert_eq!(found.skips(), []);
    assert_eq!(found.progress.archives, 1);
    let inside = found
        .hits
        .iter()
        .find(|h| h.in_archive().is_some())
        .unwrap();
    let at = nested("zip", local(&archive), "/docs/x.txt");
    assert_eq!(inside.in_archive(), Some(&at));
    assert_eq!(inside.metadata.size, 6);
    // And it is there for whoever goes to it.
    let meta = w
        .rt()
        .block_on(Vfs::new(w.panels()).stat(&at, false))
        .unwrap();
    assert_eq!(meta.size, 6);

    // By name alone, folders too.
    assert_eq!(
        w.search(w.spec("docs a.zip", None)).names(),
        ["a.zip", "a.zip/docs"]
    );
}

#[test]
fn the_filters_apply_inside_archives() {
    let w = World::new();
    let members = [
        file("keep/a.txt", b"needle"),
        file("skip/b.txt", b"needle"),
        file(".hidden/c.txt", b"needle"),
        file(".d.txt", b"needle"),
        file("big.txt", b"needle, and more"),
        Member {
            mode: 0o120_777,
            ..file("link.txt", b"keep/a.txt")
        },
    ];
    w.put("sub/a.zip", &zip_of(&members));
    let all = w.spec("*.txt", None);
    let names = |spec: SearchSpec| {
        let mut names = w.search(spec).names();
        names
            .iter_mut()
            .for_each(|n| *n = n.replace("sub/a.zip/", ""));
        names.sort();
        names
    };
    let content = |spec: &SearchSpec| SearchSpec {
        content: w.spec("", Some("needle")).content,
        ..spec.clone()
    };
    let every = [
        ".d.txt",
        ".hidden/c.txt",
        "big.txt",
        "keep/a.txt",
        "link.txt",
        "skip/b.txt",
    ];
    assert_eq!(names(all.clone()), every);
    let links = SearchSpec {
        follow_symlinks: true,
        ..content(&all)
    };
    let read = [
        ".d.txt",
        ".hidden/c.txt",
        "big.txt",
        "keep/a.txt",
        "skip/b.txt",
    ];
    assert_eq!(names(links), read, "a link is not read");
    let narrow = SearchSpec {
        name: "*.txt | skip/".into(),
        include_hidden: false,
        size_max: Some(10),
        ..all.clone()
    };
    assert_eq!(names(narrow.clone()), ["keep/a.txt", "link.txt"]);
    assert_eq!(names(content(&narrow)), ["keep/a.txt"]);
    let day = 86_400;
    let new_year = 1_704_067_200;
    let dated = |after, before| SearchSpec {
        modified_after: after,
        modified_before: before,
        ..all.clone()
    };
    assert_eq!(
        names(dated(Some(new_year - day), Some(new_year + day))),
        every
    );
    assert!(names(dated(Some(new_year + day), None)).is_empty());
    assert!(names(dated(None, Some(new_year - day))).is_empty());
    let folders = SearchSpec {
        name: "*".into(),
        kind: KindFilter::DirsOnly,
        ..all.clone()
    };
    assert_eq!(names(folders), [".hidden", "keep", "skip", "sub"]);
    // The depth is that of folders on disk: an archive is searched whole.
    let depth = |max_depth| SearchSpec {
        max_depth,
        ..all.clone()
    };
    assert_eq!(names(depth(Some(1))), every);
    assert!(names(depth(Some(0))).is_empty());
}

#[test]
fn archives_in_archives_up_to_the_nesting_limit() {
    let w = World::new();
    let mut bytes = zip(&[("deep.txt", b"needle")]);
    for level in (1..=6).rev() {
        let inner = format!("{level}.zip");
        bytes = zip(&[("here.txt", b"needle"), (&inner, &bytes)]);
    }
    w.put("0.zip", &bytes);
    let found = w.search(w.spec("*.txt", Some("needle")));
    assert_eq!(
        found.names(),
        [
            "0.zip/1.zip/2.zip/3.zip/4.zip/here.txt",
            "0.zip/1.zip/2.zip/3.zip/here.txt",
            "0.zip/1.zip/2.zip/here.txt",
            "0.zip/1.zip/here.txt",
            "0.zip/here.txt",
        ]
    );
    let at = "0.zip/1.zip/2.zip/3.zip/4.zip/5.zip".to_string();
    assert_eq!(found.skips(), [(at, ErrorKind::Fatal, false)]);
    assert!(found.skipped[0].message.contains("6 levels deep"));
    let deepest = found
        .hits
        .iter()
        .max_by_key(|h| h.shown().as_os_str().len())
        .unwrap();
    assert_eq!(deepest.in_archive().unwrap().mount().depth(), 5);
}

/// Stored in the opposite order of their names, so that reading them by
/// name would unpack the archive once per file.
#[test]
fn a_solid_archive_is_unpacked_once_and_once_more_for_archives_in_it() {
    let inner = tar_gz(&[("in.txt".into(), b"needle".to_vec())]);
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for n in (0..40).rev() {
        let mut data = noise(100_000, n);
        data.extend(b"\nneedle\n");
        files.push((format!("{n:02}.txt"), data));
        files.push((format!("{n:02}.tar.gz"), inner.clone()));
    }
    for (name, bytes) in [("s.tar.gz", tar_gz(&files)), ("s.7z", sevenz(&files))] {
        let w = World::new();
        w.put(name, &bytes);
        let archives = w.archives();
        let watched = Watched::new(u64::MAX);
        archives
            .table()
            .register_root(MountId::local(), watched.clone());
        let found = w.search_with(w.spec("*.txt", Some("needle")), archives);
        assert_eq!(found.names().len(), 80, "{name}");
        assert_eq!(found.skips(), [], "{name}");
        let passes = watched.read.load(Ordering::SeqCst) as f64 / bytes.len() as f64;
        // One more for a tar's list.
        assert!(passes < 3.6, "{name}: read {passes:.1} times");
    }
}

#[test]
fn what_cannot_be_searched_is_named_and_the_rest_is_searched() {
    let w = World::new();
    let good = zip(&[("n.txt", b"needle")]);
    w.put("good1.zip", &good);
    w.put("good2.zip", &good);
    w.put("cut.zip", &good[..good.len() - 30]);
    w.put("not-one.zip", b"just text");
    w.put("empty.zip", b"");
    w.put("cut.tar.gz", &{
        let mut gz = tar_gz(&[("n.txt".into(), noise(100_000, 1))]);
        gz.truncate(gz.len() / 2);
        gz
    });
    let secret = Member {
        encrypted: true,
        ..file("secret.txt", b"needle needle needle")
    };
    w.put(
        "locked.zip",
        &zip_of(&[secret, file("open.txt", b"needle")]),
    );
    let broken = Member {
        crc: Some(1),
        ..file("broken.txt", b"hay")
    };
    w.put(
        "broken.zip",
        &zip_of(&[broken, file("fine.txt", b"needle")]),
    );
    // What tries to get out is not there, for a panel neither; that is
    // said.
    w.put(
        "hostile.zip",
        &zip(&[
            ("../../out.txt", b"needle"),
            ("/etc/abs.txt", b"needle"),
            ("ok.txt", b"needle"),
        ]),
    );
    let found = w.search(w.spec("*.txt", Some("needle")));
    assert_eq!(
        found.names(),
        [
            "broken.zip/fine.txt",
            "good1.zip/n.txt",
            "good2.zip/n.txt",
            "hostile.zip/ok.txt",
            "locked.zip/open.txt",
        ]
    );
    let skip = |name: &str, reason, partly| (name.to_string(), reason, partly);
    assert_eq!(
        found.skips(),
        [
            skip("broken.zip", ErrorKind::Fatal, true),
            skip("cut.tar.gz", ErrorKind::Fatal, false),
            skip("cut.zip", ErrorKind::Fatal, false),
            skip("empty.zip", ErrorKind::Fatal, false),
            skip("hostile.zip", ErrorKind::Fatal, true),
            skip("locked.zip", ErrorKind::NeedsPassword, true),
            skip("not-one.zip", ErrorKind::Fatal, false),
        ]
    );
    assert!(found.skipped.iter().all(|s| !s.message.is_empty()));
    let hostile = |s: &&SkippedArchive| s.path.ends_with("hostile.zip");
    let hostile = found.skipped.iter().find(hostile).unwrap();
    let words = "2 entries not shown (unsafe or duplicate names)";
    assert_eq!(hostile.message, words);
    // Names are no secret there: nothing is left out of a search for them.
    let found = w.search(w.spec("secret.txt broken.txt", None));
    assert_eq!(
        found.names(),
        ["broken.zip/broken.txt", "locked.zip/secret.txt"]
    );
    assert_eq!(found.progress.archives_skipped, 5);
}

/// Where others can change the folder for temporary copies, an archive that
/// needs one is not searched, and the folder is named as the reason.
#[test]
fn a_folder_for_copies_that_others_can_change_is_named() {
    use std::os::unix::fs::PermissionsExt as _;
    let w = World::new();
    let inner = zip(&[("in.txt", b"needle")]);
    w.put("a.tar.gz", &tar_gz(&[("inner.zip".into(), inner)]));
    w.put("b.zip", &zip(&[("n.txt", b"needle")]));
    let open = w.dir.path().canonicalize().unwrap().join("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
    let archives = w.archives_with(open.join("mounts"), opens);
    let found = w.search_with(w.spec("*.txt", Some("needle")), archives);
    assert_eq!(found.names(), ["b.zip/n.txt"]);
    assert_eq!(found.skipped.len(), 1, "{:?}", found.skipped);
    let skipped = &found.skipped[0];
    assert!(skipped.path.starts_with(w.root().join("a.tar.gz")));
    assert_eq!(skipped.reason, ErrorKind::Permission);
    let refused = CacheDirRefused {
        dir: open,
        problem: CacheDirProblem::OthersCanChangeIt,
    };
    assert_eq!(skipped.cache_dir, Some(refused));
}

/// Each damaged file may cost a pass over the archive.
#[test]
fn an_archive_with_many_damaged_files_is_given_up() {
    let w = World::new();
    let names: Vec<String> = (0..100).map(|n| format!("{n}.txt")).collect();
    let data = noise(100_000, 1);
    let members: Vec<Member> = names
        .iter()
        .map(|name| Member {
            crc: Some(1),
            ..file(name, &data)
        })
        .collect();
    w.put("a.zip", &zip_of(&members));
    let archives = w.archives();
    let watched = Watched::new(u64::MAX);
    archives
        .table()
        .register_root(MountId::local(), watched.clone());
    let found = w.search_with(w.spec("*.txt", Some("needle")), archives);
    assert_eq!(found.skips(), [("a.zip".into(), ErrorKind::Fatal, true)]);
    let read = watched.read.load(Ordering::SeqCst);
    assert!(read < 3_000_000, "{read} of 10,000,000");
}

/// Many archives, each within every limit, in one of some kilobytes.
#[test]
fn archives_in_an_archive_have_a_limit_together() {
    let mut w = World::new();
    w.limits.ratio_floor = 1 << 20;
    w.limits.max_ratio = 100;
    let zeros = vec![0; 900_000];
    let inner = tar_gz(&[("zeros.txt".into(), zeros.clone())]);
    let many = |n: usize, inner: &Vec<u8>| {
        let many = (0..n).map(|n| (format!("{n:02}.tar.gz"), inner.clone()));
        tar_gz(&many.collect::<Vec<_>>())
    };
    let bomb = many(100, &inner);
    assert!(bomb.len() < 20_000);
    w.put("bomb.tar.gz", &bomb);
    w.put("good.zip", &zip(&[("n.txt", b"needle")]));
    // It is up to the floor, not to the ratio.
    w.put("small.tar.gz", &inner);
    let content = w.spec("*.txt", Some("needle"));
    let found = w.search(content.clone());
    assert_eq!(found.names(), ["good.zip/n.txt"]);
    let skip = ("bomb.tar.gz".to_string(), ErrorKind::Fatal, true);
    assert_eq!(found.skips(), std::slice::from_ref(&skip));
    assert!(found.skipped[0].message.contains("unpacks to more than"));
    // Not even the first file is read to its end, after so many heads.
    let read = found.progress.bytes - 900_000;
    assert!(read < 900_000, "{read}");

    // By name nothing is read but the archives themselves: their number
    // counts,
    w.limits.max_nodes = 150;
    let found = w.search(w.spec("*.txt", None));
    assert_eq!(found.skips(), std::slice::from_ref(&skip));
    assert!(found.skipped[0].message.contains("too many entries"));
    assert_eq!(found.progress.archives, 2 + 51 + 1);
    w.limits.max_nodes = ArchiveLimits::DEFAULT.max_nodes;

    // and what they unpack to.
    let inner = tar_gz(&[("zeros.zip".into(), zip(&[("zeros.txt", &zeros)]))]);
    w.put("bomb.tar.gz", &many(20, &inner));
    let found = w.search(w.spec("*.txt", None));
    assert_eq!(found.skips(), std::slice::from_ref(&skip));
    assert!(found.skipped[0].message.contains("unpacks to more than"));

    // Reported once, also when something else was wrong before.
    let broken = Member {
        crc: Some(1),
        ..file("a.txt", b"hay")
    };
    let small = tar_gz(&[("zeros.txt".into(), zeros.clone())]);
    let two = [broken, file("x.tar.gz", &small), file("y.tar.gz", &small)];
    w.put("bomb.tar.gz", &zip_of(&two));
    let found = w.search(content.clone());
    assert_eq!(found.skips(), std::slice::from_ref(&skip));
    assert!(found.skipped[0].message.contains("unpacks to more than"));

    // A total is a total.
    w.put("bomb.tar.gz", &many(20, &inner));
    w.limits.max_ratio = 10_000;
    w.limits.max_total_size = 2 << 20;
    let found = w.search(content);
    assert_eq!(found.skips(), [skip]);
    assert!(found.skipped[0].message.contains("more than 2 MiB"));
}

/// The name says only that it is one.
#[test]
fn the_content_decides_what_kind_of_archive_it_is() {
    let w = World::new();
    let other = sevenz(&[("n.txt".into(), b"needle".to_vec())]);
    w.put("a.zip", &other);
    w.put("b.zip", &zip(&[("c.zip", &other)]));
    for mask in ["n.txt", "*"] {
        let found = w.search(w.spec(mask, Some("needle")));
        assert_eq!(found.skips(), []);
        let inside = |n: &&String| n.ends_with("n.txt");
        assert_eq!(found.names().iter().filter(inside).count(), 2, "{mask}");
    }
}

#[test]
fn an_excluded_archive_is_not_entered() {
    let w = World::new();
    let old = zip(&[("n.txt", b"needle")]);
    let both: [(&str, &[u8]); 2] = [("old.zip", &old), ("new.zip", &old)];
    w.put("old.zip", &old);
    w.put("a.zip", &zip(&both));
    for (mask, old_too) in [
        ("*.txt", true),
        ("*.txt | old", false),
        ("*.txt | old.zip", false),
        ("*.txt | OLD.zip/ d/", false),
        // A folder is named in full.
        ("*.txt | old/", true),
    ] {
        for content in [None, Some("needle")] {
            let found = w.search(w.spec(mask, content));
            let mut names = vec!["a.zip/new.zip/n.txt"];
            if old_too {
                names.extend(["a.zip/old.zip/n.txt", "old.zip/n.txt"]);
            }
            assert_eq!(found.names(), names, "{mask}");
            assert_eq!(found.skips(), []);
            assert_eq!(found.progress.archives, names.len() as u64 + 1);
        }
    }
}

/// Each deletes the other when it is looked into.
#[test]
fn an_archive_that_is_gone_is_no_news() {
    let w = World::new();
    let inner = zip(&[("n.txt", b"needle")]);
    let mut paths = Vec::new();
    for name in ["a", "b"] {
        let inside = format!("in-{name}.zip");
        paths.push(w.put(&format!("{name}.zip"), &zip(&[(&inside, &inner)])));
    }
    let archives = w.archives_that(move |name| {
        match name {
            "in-a.zip" => std::fs::remove_file(&paths[1]).unwrap(),
            "in-b.zip" => std::fs::remove_file(&paths[0]).unwrap(),
            _ => {}
        }
        opens(name)
    });
    let found = w.search_with(w.spec("*.txt", Some("needle")), archives);
    assert_eq!(found.names().len(), 1);
    assert_eq!(found.skips(), []);
    assert_eq!(found.progress.archives, 2);
    assert_eq!(found.progress.archives_waiting, 0);
}

#[test]
fn a_skipped_archive_says_where_it_is() {
    let w = World::new();
    let broken = Member {
        crc: Some(1),
        ..file("n.txt", b"hay")
    };
    let partly = zip_of(&[broken]);
    let outer = w.put(
        "a.zip",
        &zip(&[("d/bad.zip", b"no archive"), ("d/partly.zip", &partly)]),
    );
    w.put("bad.zip", b"no archive");
    let mut found = w.search(w.spec("*.txt", Some("needle")));
    found.skipped.sort_by(|a, b| a.path.cmp(&b.path));
    let at = |path| Some(nested("zip", local(&outer), path));
    let places: Vec<_> = found.skipped.iter().map(|s| s.in_archive.clone()).collect();
    assert_eq!(places, [at("/d/bad.zip"), at("/d/partly.zip"), None]);
}

/// Its temporary folder is removed by the runtime.
#[test]
fn a_search_dropped_on_the_ui_thread_does_not_block_it() {
    let mut w = World::new();
    w.rt = Some(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap(),
    );
    // A copy of the inner one is made: its list is at its end.
    let inner = zip(&[("n.txt", b"needle")]);
    w.put("a.7z", &sevenz(&[("b.zip".into(), inner)]));
    let archives = w.archives();
    let found = w.search_with(w.spec("*.txt", Some("needle")), archives.clone());
    assert_eq!(found.names(), ["a.7z/b.zip/n.txt"]);
    let mounts = w.dir.path().join("mounts");
    let left = || std::fs::read_dir(&mounts).unwrap().count();
    assert!(left() > 0);
    let (go, wait) = mpsc::channel::<()>();
    w.rt().spawn_blocking(move || wait.recv());
    std::thread::spawn(move || {
        duet_vfs::local::mark_ui_thread();
        drop(archives);
    })
    .join()
    .unwrap();
    assert!(left() > 0, "it was done on the spot");
    go.send(()).unwrap();
    // The only thread there is does one thing after the other.
    w.rt().block_on(w.rt().spawn_blocking(|| {})).unwrap();
    assert_eq!(left(), 0);
}

#[test]
fn cabinets_and_packages_if_the_caller_says_so() {
    let w = World::new();
    w.put("a.cab", &cab("in/a.txt", b"a needle"));
    w.put("b.rpm", &rpm("./usr/share/b.txt", b"b needle"));
    let search = |opens: fn(&str) -> bool| {
        let spec = w.spec("*.txt", Some("needle"));
        w.search_with(spec, w.archives_that(opens))
    };
    // As Enter does: a package is launched.
    let found = search(|name| name.ends_with(".cab"));
    assert_eq!(found.names(), ["a.cab/in/a.txt"]);
    assert_eq!((found.skips(), found.progress.archives), (vec![], 1));

    let found = search(|name| name.ends_with(".cab") || name.ends_with(".rpm"));
    assert_eq!(found.names(), ["a.cab/in/a.txt", "b.rpm/usr/share/b.txt"]);
    assert_eq!((found.skips(), found.progress.archives), (vec![], 2));
    let schemes = found.hits.iter().map(|h| {
        let at = h.in_archive().unwrap().mount().clone();
        let MountId::Nested { scheme, .. } = at else {
            panic!("{at:?}")
        };
        scheme.as_str().to_owned()
    });
    assert_eq!(schemes.collect::<HashSet<_>>().len(), 2);
}

/// RAR is unpacked by programs, and those run only for a format that is
/// registered. Once it is, this has to become a test of what they may do.
#[test]
fn no_program_is_started_for_a_search() {
    let formats = Formats::builtin();
    assert!(!formats.schemes().contains(&"rar"));
    let w = World::new();
    w.put("a.rar", &rar());
    let found = w.search_with(w.spec("*.txt", Some("x")), w.archives_that(|_| true));
    let skips = found.skips();
    assert!(
        matches!(&skips[..], [(name, _, false)] if name == "a.rar"),
        "{skips:?}"
    );
}

#[test]
fn an_archive_with_two_names_is_searched_once() {
    let w = World::new();
    let first = w.put("a/one.zip", &zip(&[("n.txt", b"needle")]));
    std::fs::create_dir_all(w.root().join("b")).unwrap();
    std::fs::hard_link(&first, w.root().join("b/two.zip")).unwrap();
    std::os::unix::fs::symlink(&first, w.root().join("b/link.zip")).unwrap();
    for follow_symlinks in [false, true] {
        let spec = SearchSpec {
            roots: vec![w.root(), w.root().join("b")],
            follow_symlinks,
            ..w.spec("n.txt", Some("needle"))
        };
        let found = w.search(spec);
        assert_eq!(found.hits.len(), 1, "{:?}", found.names());
        assert_eq!(found.progress.archives, 1);
    }
}

/// `opens` decides by the name; `.deb` and `.jar` are for others to open.
#[test]
fn no_other_file_is_looked_into() {
    let w = World::new();
    let archive = zip(&[("n.txt", b"needle")]);
    w.put("app.jar", &archive);
    w.put("data", &archive);
    w.put("a.zip", &zip(&[("app.jar", &archive), ("b.zip", &archive)]));
    let found = w.search(w.spec("n.txt", Some("needle")));
    assert_eq!(found.names(), ["a.zip/b.zip/n.txt"]);
    assert_eq!(found.skips(), []);
}

#[test]
fn paths_that_are_not_what_their_text_says() {
    let w = World::new();
    w.put("real/deep/x", b"");
    let archive = w.put("real/a.zip", &zip(&[("n.txt", b"needle")]));
    std::os::unix::fs::symlink(w.root().join("real/deep"), w.root().join("link")).unwrap();
    // The folder `real`, not `tree`.
    let spec = SearchSpec {
        roots: vec![w.root().join("link/..")],
        ..w.spec("n.txt", Some("needle"))
    };
    let found = w.search(spec);
    assert_eq!(found.names(), ["a.zip/n.txt"]);
    let at = nested("zip", local(&archive), "/n.txt");
    assert_eq!(found.hits[0].in_archive(), Some(&at));

    let name = std::ffi::OsStr::from_bytes(b"\xff.zip");
    std::fs::copy(&archive, w.root().join(name)).unwrap();
    let found = w.search(w.spec("n.txt", None));
    assert_eq!(found.names(), ["real/a.zip/n.txt"]);
    assert_eq!(found.skipped.len(), 1);
    assert!(found.skipped[0].message.contains("not valid UTF-8"));
}

/// A 7z of one file whose decoder would need 512 MiB.
fn greedy_7z(name: &str, data: &[u8]) -> Vec<u8> {
    let len = |n: usize| u8::try_from(n).ok().filter(|n| *n < 0x80).unwrap();
    // Packed with less; the header is what counts.
    let mut w = sevenz_rust2::ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    let ppmd = sevenz_rust2::encoder_options::PpmdOptions::from_order_memory_size(6, 1 << 20);
    w.set_content_methods(vec![ppmd.into()]);
    let entry = sevenz_rust2::ArchiveEntry::new_file(name);
    w.push_archive_entry(entry, Some(Cursor::new(data)))
        .unwrap();
    let small = w.finish().unwrap().into_inner();
    let none = sevenz_rust2::Password::empty();
    let read = sevenz_rust2::Archive::read(&mut Cursor::new(&small), &none).unwrap();
    let packed = &small[32..][..read.pack_sizes()[0] as usize];
    let utf16: Vec<u8> = name
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut header = vec![1, 4, 6, 0, 1, 9, len(packed.len()), 0];
    // One block of one coder: PPMd of order 6, with that much memory.
    header.extend([7, 0x0b, 1, 0, 1, 0x23, 3, 4, 1, 5, 6]);
    header.extend((512u32 << 20).to_le_bytes());
    header.extend([0x0c, len(data.len()), 0, 8, 0x0d, 1, 9, 0x0a, 1]);
    header.extend(crc32fast::hash(data).to_le_bytes());
    header.extend([0, 0, 5, 1, 0x11, len(utf16.len() + 1), 0]);
    header.extend(utf16);
    header.extend([0, 0]);
    let mut start = (packed.len() as u64).to_le_bytes().to_vec();
    start.extend((header.len() as u64).to_le_bytes());
    start.extend(crc32fast::hash(&header).to_le_bytes());
    let mut out = b"7z\xbc\xaf\x27\x1c\0\x04".to_vec();
    out.extend(crc32fast::hash(&start).to_le_bytes());
    out.extend(start);
    out.extend(packed);
    out.extend(header);
    out
}

/// A panel may have that much, and does.
#[test]
fn a_search_does_not_take_the_memory_of_panels() {
    let w = World::new();
    let path = w.put("a.7z", &greedy_7z("n.txt", b"needle"));
    let found = w.search(w.spec("n.txt", Some("needle")));
    assert_eq!(found.skips(), [("a.7z".into(), ErrorKind::Memory, true)]);
    let message = &found.skipped[0].message;
    assert!(message.contains("a search through archives"), "{message}");

    let panels = w.panels();
    let at = nested("sevenz", local(&path), "/n.txt");
    let read = w.rt().block_on(async {
        let mut data = String::new();
        let mut file = Vfs::new(panels).open_read(&at).await.unwrap();
        file.read_to_string(&mut data).await.unwrap();
        data
    });
    assert_eq!(read, "needle");
}

#[test]
fn a_panels_archives_stay_open_and_cached() {
    let w = World::new();
    let archive = |n: usize| zip(&[(&format!("{n}.txt"), b"needle")]);
    let paths: Vec<_> = (0..60)
        .map(|n| w.put(&format!("{n}.zip"), &archive(n)))
        .collect();
    let panels = w.panels();
    let mount = |n: usize| nested("zip", local(&paths[n]), "/").mount().clone();
    let shown = w.rt().block_on(panels.mount(&mount(0), "tab")).unwrap();
    drop(w.rt().block_on(panels.mount(&mount(1), "tab")).unwrap());
    assert_eq!(panels.cached_indexes(), 1);

    let archives = w.archives();
    let watched = Watched::new(u64::MAX);
    archives
        .table()
        .register_root(MountId::local(), watched.clone());
    let found = w.search_with(w.spec("*.txt", Some("needle")), archives);
    assert_eq!((found.hits.len(), found.progress.archives), (60, 60));
    let most = watched.open.lock().unwrap().most;
    assert_eq!(most, 1, "one archive at a time");
    assert!(w.rt().block_on(panels.is_current(&shown)).unwrap());
    assert_eq!(panels.live().len(), 1);
    assert_eq!(panels.cached_indexes(), 1);
}

#[test]
fn a_panic_costs_one_archive() {
    let w = World::new();
    let good = zip(&[("n.txt", b"needle")]);
    w.put("a.zip", &zip(&[("panic.zip", &good)]));
    w.put("b.zip", &good);
    let found = w.search(w.spec("n.txt", Some("needle")));
    assert_eq!(found.names(), ["b.zip/n.txt"]);
    assert_eq!(found.skips(), [("a.zip".into(), ErrorKind::Fatal, true)]);
}

/// In an archive as on disk; and it does not count as cancelled.
#[test]
fn a_search_ends_when_it_has_found_enough() {
    let w = World::new();
    let names: Vec<String> = (0..5000).map(|n| format!("{n}.txt")).collect();
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (&**n, &b"x"[..])).collect();
    w.put("in/a.zip", &zip(&files));
    for name in &names[..2000] {
        w.put(&format!("on/{name}"), b"x");
    }
    let find = |folder: &str, limits: HitLimits| {
        let spec = SearchSpec {
            roots: vec![w.root().join(folder)],
            ..w.spec("*.txt", None)
        };
        let compiled = spec.compile().unwrap().in_archives(w.archives());
        let sent = Arc::new(AtomicU64::new(0));
        let sink: SearchSink = Arc::new({
            let sent = sent.clone();
            move |event| match event {
                SearchEvent::Hits(hits) => {
                    sent.fetch_add(hits.len() as u64, Ordering::SeqCst);
                }
                SearchEvent::Finished { cancelled, .. } => assert!(!cancelled),
                SearchEvent::ArchiveSkipped(s) => panic!("{s:?}"),
                _ => {}
            }
        });
        let end = run(compiled.with_limits(limits), sink, Arc::default());
        assert_eq!(sent.load(Ordering::SeqCst), end.hits);
        end
    };
    let all = HitLimits::DEFAULT;
    for (folder, there) in [("in", 5000), ("on", 2000)] {
        let end = find(folder, all);
        assert_eq!((end.hits, end.more), (there, false));
        let end = find(
            folder,
            HitLimits {
                count: there,
                ..all
            },
        );
        assert_eq!((end.hits, end.more), (there, false), "exactly as many");
        let end = find(folder, HitLimits { count: 100, ..all });
        assert_eq!((end.hits, end.more), (100, true));
        let end = find(
            folder,
            HitLimits {
                bytes: 100_000,
                ..all
            },
        );
        assert!(end.more && (100..1000).contains(&end.hits), "{}", end.hits);
    }
    assert!(find("in", HitLimits { count: 100, ..all }).entries < 5000);
}

/// All hits in an archive share its path, and it is charged with the first
/// of them.
#[test]
fn the_paths_of_inner_archives_count_as_found() {
    let w = World::new();
    let folder = format!("{}/", "x".repeat(184)).repeat(20);
    for (files, hits) in [(1, 150..300), (10, 1000..2000)] {
        let names: Vec<String> = (0..files).map(|n| format!("{n}.txt")).collect();
        let inner: Vec<(&str, &[u8])> = names.iter().map(|n| (&**n, &b"x"[..])).collect();
        let inner = zip(&inner);
        let many = (0..500).map(|n| (format!("{folder}{n}.zip"), inner.clone()));
        w.put("a.tar.gz", &tar_gz(&many.collect::<Vec<_>>()));
        let compiled = w.spec("?.txt", None).compile().unwrap();
        let compiled = compiled.in_archives(w.archives()).with_limits(HitLimits {
            bytes: 1_000_000,
            ..HitLimits::DEFAULT
        });
        let end = run(compiled, Arc::new(|_| {}), Arc::default());
        assert!(
            end.more && hits.contains(&end.hits),
            "{files}: {}",
            end.hits
        );
    }

    // One without a hit is not kept.
    let mut many: Vec<_> = (0..500)
        .map(|n| (format!("{folder}{n}.zip"), zip(&[("other", b"x")])))
        .collect();
    many.push(("last.zip".into(), zip(&[("1.txt", b"x")])));
    w.put("a.tar.gz", &tar_gz(&many));
    let compiled = w.spec("?.txt", None).compile().unwrap();
    let compiled = compiled.in_archives(w.archives()).with_limits(HitLimits {
        bytes: 1_000_000,
        ..HitLimits::DEFAULT
    });
    let end = run(compiled, Arc::new(|_| {}), Arc::default());
    assert_eq!((end.hits, end.more), (1, false));
}

/// The outer archive's path is there once for all in it.
#[test]
fn hits_share_the_paths_of_outer_archives() {
    let w = World::new();
    let inner = zip(&[("1.txt", b"x")]);
    w.put("a.zip", &zip(&[("b.zip", &inner), ("c.zip", &inner)]));
    let found = w.search(w.spec("?.txt", None));
    let outer = |hit: &SearchHit| {
        let MountId::Nested { parent, .. } = hit.in_archive().unwrap().mount().clone() else {
            panic!("{hit:?}")
        };
        let MountId::Nested { parent, .. } = parent.mount().clone() else {
            panic!("{hit:?}")
        };
        parent
    };
    let [a, b] = &found.hits[..] else {
        panic!("{:?}", found.names())
    };
    assert!(Arc::ptr_eq(&outer(a), &outer(b)));
}

/// Archives on disk with one hit each: their path is kept three times.
#[test]
fn the_paths_of_archives_on_disk_count_as_found() {
    let w = World::new();
    let folder = format!("{}/", "x".repeat(199)).repeat(17);
    let archive = zip(&[("1.txt", b"x")]);
    for n in 0..300 {
        w.put(&format!("{folder}{n}.zip"), &archive);
    }
    let compiled = w.spec("?.txt", None).compile().unwrap();
    let compiled = compiled.in_archives(w.archives()).with_limits(HitLimits {
        bytes: 1_000_000,
        ..HitLimits::DEFAULT
    });
    let end = run(compiled, Arc::new(|_| {}), Arc::default());
    assert!(end.more && (70..100).contains(&end.hits), "{}", end.hits);
}

/// Of a file on disk that takes minutes to read. The others are held back
/// until that has begun.
#[test]
fn a_full_search_leaves_the_files_being_read() {
    let w = World::new();
    let large = w.put("a/large.txt", b"");
    let large = std::fs::File::options().write(true).open(large).unwrap();
    large.set_len(1 << 40).unwrap();
    for n in 0..5 {
        w.put(&format!("b/{n}.txt"), b"needle");
    }
    let reading = Arc::new(AtomicBool::new(false));
    let archives = w.archives_that({
        let reading = reading.clone();
        move |name| {
            let begun = Instant::now();
            while name != "large.txt" && !reading.load(Ordering::SeqCst) {
                assert!(begun.elapsed() < Duration::from_secs(60));
                std::thread::yield_now();
            }
            false
        }
    });
    let mut spec = w.spec("*.txt", Some("needle"));
    spec.content.as_mut().unwrap().skip_binary = false;
    let compiled = spec.compile().unwrap().in_archives(archives);
    let compiled = compiled.with_limits(HitLimits {
        count: 1,
        ..HitLimits::DEFAULT
    });
    let sink: SearchSink = Arc::new(move |event| {
        if let SearchEvent::Progress(p) = event {
            reading.fetch_or(p.bytes > 0, Ordering::SeqCst);
        }
    });
    let end = run(compiled, sink, Arc::default());
    assert_eq!((end.hits, end.more), (1, true));
    assert!((1..1 << 40).contains(&end.bytes), "{}", end.bytes);
}

/// The archive does not answer, and enough is found elsewhere meanwhile.
#[test]
fn a_full_search_does_not_wait_for_an_archive() {
    let w = World::new();
    w.put("a/a.zip", &zip(&[("big.txt", &noise(4 << 20, 7))]));
    for n in 0..5 {
        w.put(&format!("b/{n}.txt"), b"needle");
    }
    let watched = Watched::new(1 << 20);
    let stuck = watched.stuck.clone();
    let archives = w.archives_that(move |name| {
        let begun = Instant::now();
        while name.ends_with(".txt") && name != "big.txt" && !stuck.load(Ordering::SeqCst) {
            assert!(begun.elapsed() < Duration::from_secs(60));
            std::thread::yield_now();
        }
        opens(name)
    });
    archives.table().register_root(MountId::local(), watched);
    let compiled = w.spec("*.txt", Some("needle")).compile().unwrap();
    let compiled = compiled.in_archives(archives).with_limits(HitLimits {
        count: 1,
        ..HitLimits::DEFAULT
    });
    let end = run(compiled, Arc::new(|_| {}), Arc::default());
    assert_eq!((end.hits, end.more), (1, true));
}

/// By another with the same names in it, after the first hit. What is found
/// is from the first one, and the change is reported.
#[test]
fn an_archive_replaced_while_it_is_searched() {
    let large = noise(400_000, 3);
    let with_needle = [&large[..], b"\nneedle\n"].concat();
    type Files<'a> = [(&'a str, &'a [u8]); 3];
    let one: Files = [("a.txt", b"needle"), ("b.txt", &large), ("c.txt", b"hay")];
    let two: Files = [
        ("a.txt", b"needle"),
        ("b.txt", &with_needle),
        ("c.txt", b"needle"),
    ];
    let owned = |files: Files| files.map(|(n, d)| (n.to_string(), d.to_vec()));
    for (name, one, two) in [
        ("a.zip", zip(&one), zip(&two)),
        ("a.tar.gz", tar_gz(&owned(one)), tar_gz(&owned(two))),
        ("a.7z", sevenz(&owned(one)), sevenz(&owned(two))),
    ] {
        let w = World::new();
        let path = w.put(name, &one);
        let new = w.dir.path().join("new");
        std::fs::write(&new, &two).unwrap();
        let mut spec = w.spec("*.txt", Some("needle"));
        spec.content.as_mut().unwrap().skip_binary = false;
        let found = Arc::new(Mutex::new((Vec::new(), Vec::new())));
        let sink: SearchSink = Arc::new({
            let (found, path) = (found.clone(), path.clone());
            move |event| {
                let mut found = found.lock().unwrap();
                match event {
                    SearchEvent::Hits(hits) => {
                        if found.0.is_empty() {
                            std::fs::rename(&new, &path).unwrap();
                        }
                        found.0.extend(hits);
                    }
                    SearchEvent::ArchiveSkipped(s) => found.1.push(s),
                    _ => {}
                }
            }
        });
        let compiled = spec.compile().unwrap().in_archives(w.archives());
        run(compiled, sink, Arc::default());
        let (hits, skipped) = std::mem::take(&mut *found.lock().unwrap());
        let hits: Vec<_> = hits.iter().map(|h| h.shown().into_owned()).collect();
        assert_eq!(hits, [path.join("a.txt")]);
        let [s] = &skipped[..] else {
            panic!("{name}: {skipped:?}")
        };
        assert_eq!((s.reason, s.partly), (ErrorKind::Retryable, true), "{s:?}");
    }
}

/// The folder wins, whichever comes first, and the file is reported.
#[test]
fn a_file_and_a_folder_of_the_same_name() {
    let (file, inside) = (("x.txt", &b"needle"[..]), ("x.txt/n.txt", &b"needle"[..]));
    for files in [[file, inside], [inside, file]] {
        let w = World::new();
        w.put("a.zip", &zip(&files));
        let found = w.search(w.spec("*.txt", Some("needle")));
        assert_eq!(found.names(), ["a.zip/x.txt/n.txt"]);
        assert_eq!(found.skips(), [("a.zip".into(), ErrorKind::Fatal, true)]);
        let words = "1 entry not shown (unsafe or duplicate name)";
        assert_eq!(found.skipped[0].message, words);
    }
}

/// Listed as a file, it is a pipe by the time it is opened: nobody writes
/// into it.
#[test]
fn a_pipe_in_the_place_of_an_archive_does_not_hold_the_search_up() {
    let w = World::new();
    let inner = zip(&[("n.txt", b"needle")]);
    let mut paths = Vec::new();
    for name in ["a", "b"] {
        let inside = format!("in-{name}.zip");
        paths.push(w.put(&format!("{name}.zip"), &zip(&[(&inside, &inner)])));
    }
    let archives = w.archives_that(move |name| {
        let other = match name {
            "in-a.zip" => &paths[1],
            "in-b.zip" => &paths[0],
            _ => return opens(name),
        };
        std::fs::remove_file(other).unwrap();
        let mode = rustix::fs::Mode::RWXU;
        rustix::fs::mknodat(rustix::fs::CWD, other, rustix::fs::FileType::Fifo, mode, 0).unwrap();
        true
    });
    let found = w.search_with(w.spec("*.txt", Some("needle")), archives);
    assert_eq!(found.names().len(), 1);
    let skips = found.skips();
    assert!(
        matches!(skips[..], [(_, ErrorKind::Fatal, false)]),
        "{skips:?}"
    );
}

/// Of a drive that is gone, for instance.
#[test]
fn another_search_does_not_wait_for_one_that_hangs() {
    let w = World::new();
    w.put("a.zip", &zip(&[("n.txt", b"needle")]));
    let archives = w.archives();
    let watched = Watched::new(0);
    archives
        .table()
        .register_root(MountId::local(), watched.clone());
    let compiled = w.spec("*.txt", Some("needle")).compile().unwrap();
    let (tx, hangs) = mpsc::channel();
    let tx = Mutex::new(tx);
    let sink: SearchSink = Arc::new(move |event| match event {
        SearchEvent::Progress(p) if p.archive.is_some() => {
            let _ = tx.lock().unwrap().send(());
        }
        SearchEvent::Finished { .. } => panic!("it should hang"),
        _ => {}
    });
    let old = start(compiled.in_archives(archives), sink);
    hangs.recv_timeout(Duration::from_secs(60)).unwrap();
    let found = w.search(w.spec("*.txt", Some("needle")));
    assert_eq!(found.names(), ["a.zip/n.txt"]);
    assert!(!old.is_cancelled());
    // It ends unheard.
    std::mem::forget(old);
}

/// None of the three can be read.
#[test]
fn the_progress_says_how_many_archives_wait() {
    let w = World::new();
    for name in ["a.zip", "b.zip", "c.zip"] {
        w.put(name, &zip(&[("n.txt", b"needle")]));
    }
    let archives = w.archives();
    archives
        .table()
        .register_root(MountId::local(), Watched::new(0));
    let compiled = w.spec("*.txt", None).compile().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let waiting = Arc::new(AtomicU64::new(u64::MAX));
    let sink: SearchSink = Arc::new({
        let (cancel, waiting) = (cancel.clone(), waiting.clone());
        move |event| {
            if let SearchEvent::Progress(p) = event
                && p.archive.is_some()
            {
                waiting.store(p.archives_waiting, Ordering::SeqCst);
                cancel.store(true, Ordering::Relaxed);
            }
        }
    });
    let end = run(compiled.in_archives(archives), sink, cancel);
    assert_eq!(waiting.load(Ordering::SeqCst), 2);
    assert_eq!(end.archives_waiting, 0);
}

/// While its archive is being opened, or read, and does not answer.
#[test]
fn cancelling_does_not_wait_for_the_archive() {
    let files = [("big.txt".to_string(), noise(4 << 20, 7))];
    let stored = zip(&[("a big.txt", b"needle"), ("big.txt", &files[0].1)]);
    // The zip's list is at its end: 1 MiB is in the middle of the file.
    for (name, bytes) in [("a.tar.gz", tar_gz(&files)), ("a.zip", stored)] {
        let w = World::new();
        let path = w.put(name, &bytes);
        w.put("z.zip", &zip(&[("big.txt", b"needle")]));
        let archives = w.archives();
        let watched = Watched::new(1 << 20);
        archives
            .table()
            .register_root(MountId::local(), watched.clone());
        let table = archives.table().clone();
        let spec = w.spec("big.txt", Some("needle"));
        let compiled = spec.compile().unwrap().in_archives(archives);
        let (tx, events) = mpsc::channel();
        let tx = Mutex::new(tx);
        let sink: SearchSink = Arc::new(move |event| {
            let _ = tx.lock().unwrap().send(event);
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let search = std::thread::spawn({
            let cancel = cancel.clone();
            move || run(compiled, sink, cancel)
        });
        // `z.zip` may come first.
        let mut hits = Vec::new();
        loop {
            match events.recv_timeout(Duration::from_secs(60)).unwrap() {
                SearchEvent::Progress(p)
                    if p.archive.as_deref() == Some(&path)
                        && watched.read.load(Ordering::SeqCst) >= 1 << 20 =>
                {
                    break;
                }
                SearchEvent::Finished { .. } => panic!("{name}: it should hang"),
                SearchEvent::Hits(batch) => hits.extend(batch),
                _ => {}
            }
        }
        // What was found before does not wait for the file being read.
        let before = path.join("a big.txt");
        let is_there = hits.iter().any(|h| h.shown() == before);
        assert_eq!(is_there, name == "a.zip");
        let asked = Instant::now();
        cancel.store(true, Ordering::Relaxed);
        search.join().unwrap();
        assert!(asked.elapsed() < Duration::from_secs(5), "{name}");
        assert_eq!(table.live(), [], "{name}");
        let last = events.try_iter().last().unwrap();
        assert!(matches!(
            last,
            SearchEvent::Finished {
                cancelled: true,
                ..
            }
        ));
    }
}

// ------------------------------------------------------------ a slow disk

/// The local disk, counting what is read. A file that has given out
/// `stop_at` bytes gives no more, and no answer.
struct Watched {
    read: Arc<AtomicU64>,
    open: Arc<Mutex<Open>>,
    stop_at: u64,
    /// Somebody waits for an answer that does not come.
    stuck: Arc<AtomicBool>,
}

/// Files open for reading, and the most different ones at a time.
#[derive(Default)]
struct Open {
    files: Vec<VPath>,
    most: usize,
}

impl Watched {
    fn new(stop_at: u64) -> Arc<Self> {
        Arc::new(Watched {
            read: Arc::default(),
            open: Arc::default(),
            stop_at,
            stuck: Arc::default(),
        })
    }
}

struct WatchedReader {
    inner: Box<dyn AsyncReadSeek>,
    read: Arc<AtomicU64>,
    left: u64,
    stuck: Arc<AtomicBool>,
    path: VPath,
    open: Arc<Mutex<Open>>,
}

impl Drop for WatchedReader {
    fn drop(&mut self) {
        let mut open = self.open.lock().unwrap();
        let at = open.files.iter().position(|p| *p == self.path).unwrap();
        open.files.swap_remove(at);
    }
}

impl AsyncRead for WatchedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.left == 0 {
            self.stuck.store(true, Ordering::SeqCst);
            return Poll::Pending;
        }
        let before = buf.filled().len();
        let done = Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = (buf.filled().len() - before) as u64;
        self.left = self.left.saturating_sub(n);
        self.read.fetch_add(n, Ordering::SeqCst);
        done
    }
}

impl AsyncSeek for WatchedReader {
    fn start_seek(mut self: Pin<&mut Self>, p: std::io::SeekFrom) -> std::io::Result<()> {
        Pin::new(&mut self.inner).start_seek(p)
    }

    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
        Pin::new(&mut self.inner).poll_complete(cx)
    }
}

#[async_trait::async_trait]
impl FileSystem for Watched {
    fn scheme(&self) -> &'static str {
        LocalFs.scheme()
    }
    fn caps(&self) -> Caps {
        LocalFs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, o: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        LocalFs.read_dir(p, o)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        LocalFs.stat(p, follow).await
    }
    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        let inner = LocalFs.open_read(p).await?;
        {
            let mut open = self.open.lock().unwrap();
            open.files.push(p.clone());
            let files: HashSet<_> = open.files.iter().collect();
            open.most = open.most.max(files.len());
        }
        Ok(Box::new(WatchedReader {
            inner,
            path: p.clone(),
            open: self.open.clone(),
            read: self.read.clone(),
            left: self.stop_at,
            stuck: self.stuck.clone(),
        }))
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        LocalFs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, m: Option<Mode>) -> Result<()> {
        LocalFs.create_dir(p, m).await
    }
    async fn remove(&self, p: &VPath, k: RemoveKind) -> Result<()> {
        LocalFs.remove(p, k).await
    }
    async fn rename(&self, a: &VPath, b: &VPath, f: RenameFlags) -> Result<()> {
        LocalFs.rename(a, b, f).await
    }
    async fn link(&self, a: &VPath, b: &VPath) -> Result<()> {
        LocalFs.link(a, b).await
    }
    async fn symlink(&self, t: &str, p: &VPath) -> Result<()> {
        LocalFs.symlink(t, p).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        LocalFs.set_meta(p, m).await
    }
    fn watch(&self, _: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        unimplemented!()
    }
    async fn server_side_copy(
        &self,
        a: &VPath,
        b: &VPath,
        f: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        LocalFs.server_side_copy(a, b, f).await
    }
}
