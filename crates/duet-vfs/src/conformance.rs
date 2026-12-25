// SPDX-License-Identifier: MIT
//! The read-only VFS conformance suite (T-3.1.8, moved here for T-6.1.2).
//!
//! Every backend must pass it: local, `MemFs`, the router, each archive
//! format (`duet-archive`), later each remote. It checks the read side of
//! the [`FileSystem`] contract (listing, `stat`, reading and seeking,
//! symlinks, unicode and long names) and capability honesty for what a
//! read-only backend claims: a backend that claims no write capability must
//! refuse every mutation, and one that does not claim `RANDOM_READ` is not
//! asked to seek. The write side stays in `duet-vfs`'s own
//! `tests/vfs_conformance.rs` until T-6.1.12 extends it to write-capable
//! archive backends.
//!
//! A backend joins by implementing [`ReadOnlyBackend`] -- given a [`Tree`],
//! produce a mounted filesystem whose root directory holds exactly that
//! tree -- and invoking [`read_only_conformance!`](crate::read_only_conformance)
//! inside a test module:
//!
//! ```ignore
//! mod ar_local {
//!     duet_vfs::read_only_conformance!(super::ArBackend::Local);
//! }
//! ```
//!
//! The macro expands to one `#[tokio::test]` per check, so the calling crate
//! needs `tokio` with the `macros`, `rt` and `rt-multi-thread` features
//! among its dev-dependencies (each test runs on a two-worker runtime).

use std::any::Any;
use std::sync::Arc;

use async_trait::async_trait;
use duet_types::{Caps, EntryKind, ErrorKind, MetaPatch, Result, VPath, VfsError};
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::{DirEntry, FileSystem, ListOpts, RemoveKind, RenameFlags, WriteOpts, Writers};

/// One entry of a fixture tree. Paths are relative to the fixture root,
/// `/`-separated, without a leading `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeEntry {
    File {
        path: String,
        contents: Vec<u8>,
    },
    /// A directory. Backends without explicit directories (`ar`) may make
    /// it implicit; the suite only uses directories that have content.
    Dir {
        path: String,
    },
    /// A symbolic link at `path` to `target`, a path relative to the
    /// fixture root. Backends write it in whatever form resolves to that
    /// entry (an absolute host path, an absolute in-archive path).
    Symlink {
        path: String,
        target: String,
    },
}

impl TreeEntry {
    pub fn path(&self) -> &str {
        match self {
            TreeEntry::File { path, .. }
            | TreeEntry::Dir { path }
            | TreeEntry::Symlink { path, .. } => path,
        }
    }
}

/// The contents a fixture root starts with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tree {
    pub entries: Vec<TreeEntry>,
}

impl Tree {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a file. Missing parent directories are implied.
    pub fn file(mut self, path: &str, contents: &[u8]) -> Self {
        self.entries.push(TreeEntry::File {
            path: path.to_string(),
            contents: contents.to_vec(),
        });
        self
    }

    pub fn dir(mut self, path: &str) -> Self {
        self.entries.push(TreeEntry::Dir {
            path: path.to_string(),
        });
        self
    }

    pub fn symlink(mut self, path: &str, target: &str) -> Self {
        self.entries.push(TreeEntry::Symlink {
            path: path.to_string(),
            target: target.to_string(),
        });
        self
    }

    /// Every directory the tree needs: the explicit ones and every parent
    /// of an entry, parents before children.
    pub fn all_dirs(&self) -> Vec<String> {
        let mut dirs = std::collections::BTreeSet::new();
        for e in &self.entries {
            let p = e.path();
            let mut acc = String::new();
            let comps: Vec<&str> = p.split('/').collect();
            let upto = if matches!(e, TreeEntry::Dir { .. }) {
                comps.len()
            } else {
                comps.len() - 1
            };
            for c in &comps[..upto] {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(c);
                dirs.insert(acc.clone());
            }
        }
        let mut v: Vec<String> = dirs.into_iter().collect();
        v.sort_by_key(|d| d.matches('/').count());
        v
    }
}

/// What a backend can represent, so the suite skips checks it cannot set
/// up rather than failing them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Features {
    /// The backend stores symbolic links (pair `false` with the macro's
    /// `no_symlinks` arm).
    pub symlinks: bool,
    /// The backend stores directories of their own, empty ones included
    /// (`ar` only has the directories its member paths imply).
    pub explicit_dirs: bool,
    /// Capabilities the backend must claim for a file in the tree.
    pub expected_caps: Caps,
}

/// A mounted fixture: the filesystem, the directory holding the tree, and
/// whatever must stay alive while the test runs (temp dirs, mount leases).
pub struct Mounted {
    pub fs: Arc<dyn FileSystem>,
    pub root: VPath,
    pub keep: Box<dyn Any + Send + Sync>,
}

impl Mounted {
    pub fn path(&self, rel: &str) -> VPath {
        let mut p = self.root.clone();
        for c in rel.split('/') {
            p = p.join(c).expect("valid path component");
        }
        p
    }
}

/// A backend under test.
#[async_trait]
pub trait ReadOnlyBackend: Send + Sync {
    fn features(&self) -> Features;
    /// A fresh filesystem whose root directory holds exactly `tree`.
    async fn build(&self, tree: &Tree) -> Mounted;
}

// ------------------------------------------------------------ helpers

async fn list(m: &Mounted, p: &VPath, opts: ListOpts) -> Vec<DirEntry> {
    let mut stream = m.fs.read_dir(p, opts);
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend(chunk.expect("read_dir chunk should succeed"));
    }
    out
}

async fn first_list_error(m: &Mounted, p: &VPath) -> Box<VfsError> {
    let mut stream = m.fs.read_dir(p, ListOpts::names_only());
    while let Some(chunk) = stream.next().await {
        if let Err(e) = chunk {
            return e;
        }
    }
    panic!("read_dir of {p} should have failed");
}

async fn read_all(m: &Mounted, p: &VPath) -> Vec<u8> {
    let mut r = m.fs.open_read(p).await.expect("open_read should succeed");
    let mut buf = Vec::new();
    r.read_to_end(&mut buf).await.expect("read to end");
    buf
}

fn expect_err<T>(r: Result<T>) -> Box<VfsError> {
    match r {
        Ok(_) => panic!("expected Err, got Ok"),
        Err(e) => e,
    }
}

fn names(entries: &[DirEntry]) -> Vec<String> {
    let mut v: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
    v.sort();
    v
}

/// Deterministic, non-repeating-looking bytes.
fn pattern(len: usize) -> Vec<u8> {
    let mut x: u32 = 0x9e37_79b9;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect()
}

/// Capabilities that imply the backend can change something.
const WRITE_CAPS: Caps = Caps::RANDOM_WRITE
    .union(Caps::RENAME)
    .union(Caps::ATOMIC_REPLACE)
    .union(Caps::HARDLINK)
    .union(Caps::APPEND_RESUME)
    .union(Caps::REFLINK);

fn skip(why: &str) {
    eprintln!("skipped: {why}");
}

// ------------------------------------------------------------ listing

pub async fn list_empty_directory_yields_nothing(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new()).await;
    assert!(list(&m, &m.root, ListOpts::names_only()).await.is_empty());
}

pub async fn list_single_file(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("a.txt", b"hi")).await;
    let entries = list(&m, &m.root, ListOpts::names_only()).await;
    assert_eq!(names(&entries), vec!["a.txt"]);
}

pub async fn list_multiple_files_all_present(b: &dyn ReadOnlyBackend) {
    let tree = Tree::new()
        .file("a.txt", b"x")
        .file("b.txt", b"x")
        .file("c.txt", b"x");
    let m = b.build(&tree).await;
    let entries = list(&m, &m.root, ListOpts::names_only()).await;
    assert_eq!(names(&entries), vec!["a.txt", "b.txt", "c.txt"]);
}

pub async fn list_includes_subdirectories(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("subdir/inner", b"x")).await;
    let entries = list(&m, &m.root, ListOpts::full()).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "subdir");
    assert_eq!(entries[0].metadata.kind, EntryKind::Directory);
    if b.features().explicit_dirs {
        let m = b.build(&Tree::new().dir("empty").file("f", b"")).await;
        let entries = list(&m, &m.root, ListOpts::full()).await;
        let empty = entries
            .iter()
            .find(|e| e.name == "empty")
            .expect("empty dir listed");
        assert_eq!(empty.metadata.kind, EntryKind::Directory);
        assert!(
            list(&m, &m.path("empty"), ListOpts::names_only())
                .await
                .is_empty()
        );
    }
}

pub async fn list_includes_hidden_dotfiles(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file(".hidden", b"x")).await;
    let entries = list(&m, &m.root, ListOpts::names_only()).await;
    assert_eq!(names(&entries), vec![".hidden"]);
}

pub async fn list_names_only_still_reports_a_kind(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("a.txt", b"x")).await;
    let entries = list(&m, &m.root, ListOpts::names_only()).await;
    assert_eq!(entries[0].metadata.kind, EntryKind::File);
}

pub async fn list_full_reports_size(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("a.txt", b"hello world")).await;
    let entries = list(&m, &m.root, ListOpts::full()).await;
    assert_eq!(entries[0].metadata.size, 11);
}

pub async fn list_many_entries_all_arrive_across_chunks(b: &dyn ReadOnlyBackend) {
    let mut tree = Tree::new();
    for i in 0..500 {
        tree = tree.file(&format!("f{i:04}.txt"), b"x");
    }
    let m = b.build(&tree).await;
    let entries = list(&m, &m.root, ListOpts::names_only()).await;
    assert_eq!(entries.len(), 500);
    let mut unique = names(&entries);
    unique.dedup();
    assert_eq!(unique.len(), 500, "no entry listed twice");
}

pub async fn list_nested_directory_shows_only_its_children(b: &dyn ReadOnlyBackend) {
    let tree = Tree::new()
        .file("top.txt", b"x")
        .file("d/one", b"1")
        .file("d/two", b"2")
        .file("d/sub/deep", b"3");
    let m = b.build(&tree).await;
    let entries = list(&m, &m.path("d"), ListOpts::full()).await;
    assert_eq!(names(&entries), vec!["one", "sub", "two"]);
    let sub = entries.iter().find(|e| e.name == "sub").unwrap();
    assert_eq!(sub.metadata.kind, EntryKind::Directory);
}

pub async fn list_nonexistent_directory_errors_not_found(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new()).await;
    let err = first_list_error(&m, &m.path("does-not-exist")).await;
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

pub async fn list_a_file_not_a_directory_errors_conflict(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("a.txt", b"x")).await;
    let err = first_list_error(&m, &m.path("a.txt")).await;
    assert_eq!(err.kind(), ErrorKind::Conflict);
}

pub async fn list_entries_agree_with_stat(b: &dyn ReadOnlyBackend) {
    let tree = Tree::new().file("a", b"12345").file("d/x", b"y");
    let m = b.build(&tree).await;
    for e in list(&m, &m.root, ListOpts::full()).await {
        let s = m.fs.stat(&m.path(&e.name), false).await.unwrap();
        assert_eq!(s.kind, e.metadata.kind, "{}", e.name);
        if s.kind == EntryKind::File {
            assert_eq!(s.size, e.metadata.size, "{}", e.name);
        }
    }
}

// ------------------------------------------------------------ metadata

pub async fn stat_reports_correct_size(b: &dyn ReadOnlyBackend) {
    let m = b
        .build(&Tree::new().file("a.txt", b"exactly16bytes!!"))
        .await;
    let meta = m.fs.stat(&m.path("a.txt"), false).await.unwrap();
    assert_eq!(meta.size, 16);
}

pub async fn stat_reports_file_kind(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("a.txt", b"x")).await;
    let meta = m.fs.stat(&m.path("a.txt"), false).await.unwrap();
    assert_eq!(meta.kind, EntryKind::File);
}

pub async fn stat_reports_directory_kind(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("d/x", b"x")).await;
    let meta = m.fs.stat(&m.path("d"), false).await.unwrap();
    assert_eq!(meta.kind, EntryKind::Directory);
}

pub async fn stat_root_is_a_directory(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("a", b"x")).await;
    let meta = m.fs.stat(&m.root, false).await.unwrap();
    assert_eq!(meta.kind, EntryKind::Directory);
}

pub async fn stat_nonexistent_path_is_not_found(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new()).await;
    let err = m.fs.stat(&m.path("nope"), false).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

pub async fn stat_missing_child_of_a_directory_is_not_found(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("d/x", b"x")).await;
    let err = m.fs.stat(&m.path("d/nope"), false).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

pub async fn volume_stats_on_nonexistent_path_is_not_found(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new()).await;
    let err =
        m.fs.volume_stats(&m.path("does-not-exist"))
            .await
            .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

pub async fn set_meta_empty_patch_is_a_harmless_no_op(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("a.txt", b"x")).await;
    let p = m.path("a.txt");
    let before = m.fs.stat(&p, false).await.unwrap();
    m.fs.set_meta(&p, &MetaPatch::default()).await.unwrap();
    let after = m.fs.stat(&p, false).await.unwrap();
    assert_eq!(before.mode, after.mode);
    assert_eq!(before.size, after.size);
}

pub async fn directory_size_is_a_defined_value_not_a_hard_error(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("d/x", b"x")).await;
    let meta = m.fs.stat(&m.path("d"), false).await.unwrap();
    let _ = meta.size;
}

// ------------------------------------------------------------ reading

pub async fn open_read_returns_exact_contents(b: &dyn ReadOnlyBackend) {
    let tree = Tree::new()
        .file("empty", b"")
        .file("one", b"1")
        .file("odd", b"odd")
        .file("d/nested.txt", b"nested contents");
    let m = b.build(&tree).await;
    assert_eq!(read_all(&m, &m.path("empty")).await, b"");
    assert_eq!(read_all(&m, &m.path("one")).await, b"1");
    assert_eq!(read_all(&m, &m.path("odd")).await, b"odd");
    assert_eq!(
        read_all(&m, &m.path("d/nested.txt")).await,
        b"nested contents"
    );
}

pub async fn open_read_large_file_in_small_reads(b: &dyn ReadOnlyBackend) {
    let data = pattern(1024 * 1024 + 3);
    let m = b
        .build(&Tree::new().file("big.bin", &data).file("z", b"tail"))
        .await;
    let mut r = m.fs.open_read(&m.path("big.bin")).await.unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 4093];
    loop {
        let n = r.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
    }
    assert_eq!(got.len(), data.len());
    assert!(got == data, "contents differ");
    // The neighbour is untouched by reading past its predecessor.
    assert_eq!(read_all(&m, &m.path("z")).await, b"tail");
}

pub async fn open_read_nonexistent_is_not_found(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new()).await;
    let err = expect_err(m.fs.open_read(&m.path("nope")).await);
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

pub async fn open_read_on_a_directory_is_conflict_not_a_hang(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("d/x", b"x")).await;
    let err = expect_err(m.fs.open_read(&m.path("d")).await);
    assert_eq!(err.kind(), ErrorKind::Conflict);
    // `open_regular` takes a file and nothing else.
    assert!(m.fs.open_regular(&m.path("d")).await.unwrap().is_none());
    let mut r = m.fs.open_regular(&m.path("d/x")).await.unwrap().unwrap();
    let mut v = Vec::new();
    r.read_to_end(&mut v).await.unwrap();
    assert_eq!(v, b"x");
    let err = expect_err(m.fs.open_regular(&m.path("nope")).await);
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

/// The metadata that comes with an open file is that of the file, and a
/// link's or a folder's is not handed out for one.
pub async fn an_open_file_says_which_it_is(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("d/x", b"four")).await;
    let p = m.path("d/x");
    let (mut r, meta) = m.fs.open_regular_with_metadata(&p).await.unwrap().unwrap();
    let there = m.fs.stat(&p, true).await.unwrap();
    let which = |m: &duet_types::Metadata| (m.kind, m.size, m.modified, m.dev, m.ino);
    assert_eq!(which(&meta), which(&there));
    let fresh = m.fs.stat_fresh(&p).await.unwrap();
    assert_eq!(which(&fresh), which(&there));
    assert_eq!(fresh.changed, there.changed);
    let mut v = Vec::new();
    r.read_to_end(&mut v).await.unwrap();
    assert_eq!(v, b"four");
    let d = m.fs.open_regular_with_metadata(&m.path("d")).await;
    assert!(d.unwrap().is_none());
    let err = expect_err(m.fs.open_regular_with_metadata(&m.path("nope")).await);
    assert_eq!(err.kind(), ErrorKind::NotFound);
    let err = expect_err(m.fs.stat_fresh(&m.path("nope")).await);
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

/// What a job asks for each file before it copies any.
pub async fn traits_and_read_order_hold_still(b: &dyn ReadOnlyBackend) {
    let tree = Tree::new()
        .file("b", b"bbbb")
        .file("a", b"aaaa")
        .file("d/x", b"four");
    let m = b.build(&tree).await;
    let places = || ["a", "b", "d/x"].map(|n| m.fs.read_locality(&m.path(n)));
    let before = places();
    for n in ["d/x", "a", "b"] {
        let t = m.fs.content_traits(&m.path(n));
        // An archive's members were somebody else's files.
        assert_eq!(t.foreign_metadata, m.root.mount().is_nested(), "{n}");
        assert!(!t.encrypted || (t.confidential && t.checked_at_end), "{n}");
        read_all(&m, &m.path(n)).await;
        assert_eq!(m.fs.content_traits(&m.path(n)), t, "{n}, once read");
    }
    let folder = m.fs.content_traits(&m.path("d"));
    assert_eq!(folder.foreign_metadata, m.root.mount().is_nested());
    assert!(!folder.encrypted, "there is nothing to read");
    if m.root.mount().is_nested() {
        // Nobody is told that a file nobody knows is harmless.
        let missing = m.fs.content_traits(&m.path("nope"));
        assert_eq!(missing, crate::ContentTraits::UNKNOWN);
    }
    assert_eq!(places(), before);
    let distinct: std::collections::BTreeSet<_> = before.iter().flatten().collect();
    assert!(distinct.is_empty() || distinct.len() == 3, "{before:?}");
}

/// Nobody writes to it: a backend may not know, but may not say otherwise,
/// and a hold is on the file it was asked for.
pub async fn a_file_nobody_writes_to_has_no_writers(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("d/x", b"x")).await;
    let p = m.path("d/x");
    match m.fs.hold_off_writers(&p).await.unwrap() {
        Writers::Present => panic!("a writer that is not there"),
        Writers::Unknown | Writers::Unsupported => {}
        Writers::HeldOff(hold) => {
            assert!(hold.is_undisturbed());
            assert_eq!(hold.entry(), m.fs.entry_identity(&p).await.unwrap());
            assert_eq!(read_all(&m, &p).await, b"x");
            assert!(hold.is_undisturbed());
        }
    }
    let folder = m.fs.hold_off_writers(&m.path("d")).await.unwrap();
    assert!(matches!(folder, Writers::Unknown | Writers::Unsupported));
}

pub async fn concurrent_readers_are_independent(b: &dyn ReadOnlyBackend) {
    let m = b
        .build(&Tree::new().file("a", b"aaaa").file("b", b"bbbb"))
        .await;
    let mut ra = m.fs.open_read(&m.path("a")).await.unwrap();
    let mut rb = m.fs.open_read(&m.path("b")).await.unwrap();
    let mut x = [0u8; 2];
    ra.read_exact(&mut x).await.unwrap();
    assert_eq!(&x, b"aa");
    rb.read_exact(&mut x).await.unwrap();
    assert_eq!(&x, b"bb");
    ra.read_exact(&mut x).await.unwrap();
    assert_eq!(&x, b"aa");
}

pub async fn caps_random_read_is_honest(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("a.txt", b"0123456789")).await;
    let caps = m.fs.caps_for(&m.path("a.txt"));
    let expected = b.features().expected_caps;
    assert!(
        caps.contains(expected),
        "claims {caps:?}, expected at least {expected:?}"
    );
    if !caps.contains(Caps::RANDOM_READ) {
        return skip("RANDOM_READ not claimed");
    }
    let mut r = m.fs.open_read(&m.path("a.txt")).await.unwrap();
    r.seek(std::io::SeekFrom::Start(5))
        .await
        .expect("RANDOM_READ claimed but seek failed");
    let mut buf = Vec::new();
    r.read_to_end(&mut buf).await.unwrap();
    assert_eq!(buf, b"56789");
    // Backwards, relative, and from the end.
    let pos = r.seek(std::io::SeekFrom::Current(-7)).await.unwrap();
    assert_eq!(pos, 3);
    let mut two = [0u8; 2];
    r.read_exact(&mut two).await.unwrap();
    assert_eq!(&two, b"34");
    let pos = r.seek(std::io::SeekFrom::End(-1)).await.unwrap();
    assert_eq!(pos, 9);
    let mut one = Vec::new();
    r.read_to_end(&mut one).await.unwrap();
    assert_eq!(one, b"9");
    // Past the end: reads return nothing, not a neighbour's bytes.
    r.seek(std::io::SeekFrom::Start(100)).await.unwrap();
    let mut rest = Vec::new();
    r.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());
    // Before the start is an error, not a wrap-around.
    assert!(r.seek(std::io::SeekFrom::Current(-1000)).await.is_err());
}

// ------------------------------------------------------------ names

pub async fn unicode_filenames_list_and_stat(b: &dyn ReadOnlyBackend) {
    let a = "héllo-wörld-日本語-🎉.txt";
    let c = "日本語ファイル.txt";
    let m = b.build(&Tree::new().file(a, b"x").file(c, b"data")).await;
    let entries = list(&m, &m.root, ListOpts::names_only()).await;
    let mut expect = vec![a.to_string(), c.to_string()];
    expect.sort();
    assert_eq!(names(&entries), expect);
    assert_eq!(m.fs.stat(&m.path(c), false).await.unwrap().size, 4);
}

pub async fn long_filename_255_bytes_lists_and_reads(b: &dyn ReadOnlyBackend) {
    let name: String = "a".repeat(251) + ".txt";
    assert_eq!(name.len(), 255);
    let m = b.build(&Tree::new().file(&name, b"long")).await;
    let entries = list(&m, &m.root, ListOpts::names_only()).await;
    assert_eq!(names(&entries), vec![name.clone()]);
    assert_eq!(read_all(&m, &m.path(&name)).await, b"long");
}

pub async fn names_with_spaces_and_punctuation_survive(b: &dyn ReadOnlyBackend) {
    let n = "a b  #1 [x] (y) 'q' ~ & %20.txt";
    let m = b.build(&Tree::new().file(n, b"x")).await;
    let entries = list(&m, &m.root, ListOpts::names_only()).await;
    assert_eq!(names(&entries), vec![n.to_string()]);
}

pub async fn deeply_nested_unicode_path_round_trips(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new().file("目录/子目录/f", b"x")).await;
    let entries = list(&m, &m.path("目录/子目录"), ListOpts::names_only()).await;
    assert_eq!(names(&entries), vec!["f"]);
}

// ------------------------------------------------------------ symlinks

fn symlink_tree() -> Tree {
    Tree::new()
        .file("target.txt", b"hello")
        .file("realdir/inside", b"in")
        .symlink("link", "target.txt")
        .symlink("link-to-dir", "realdir")
        .symlink("broken", "does-not-exist")
}

pub async fn stat_symlink_no_follow_reports_symlink_kind(b: &dyn ReadOnlyBackend) {
    if !b.features().symlinks {
        return skip("backend stores no symlinks");
    }
    let m = b.build(&symlink_tree()).await;
    let meta = m.fs.stat(&m.path("link"), false).await.unwrap();
    assert_eq!(meta.kind, EntryKind::Symlink);
}

pub async fn stat_symlink_follow_reports_target_kind(b: &dyn ReadOnlyBackend) {
    if !b.features().symlinks {
        return skip("backend stores no symlinks");
    }
    let m = b.build(&symlink_tree()).await;
    let meta = m.fs.stat(&m.path("link"), true).await.unwrap();
    assert_eq!(meta.kind, EntryKind::File);
    assert_eq!(meta.size, 5);
}

pub async fn stat_broken_symlink_no_follow_still_reports_symlink_kind(b: &dyn ReadOnlyBackend) {
    if !b.features().symlinks {
        return skip("backend stores no symlinks");
    }
    let m = b.build(&symlink_tree()).await;
    let meta = m.fs.stat(&m.path("broken"), false).await.unwrap();
    assert_eq!(meta.kind, EntryKind::Symlink);
}

pub async fn stat_broken_symlink_follow_is_not_found(b: &dyn ReadOnlyBackend) {
    if !b.features().symlinks {
        return skip("backend stores no symlinks");
    }
    let m = b.build(&symlink_tree()).await;
    let err = m.fs.stat(&m.path("broken"), true).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

pub async fn list_dir_containing_a_symlink_reports_symlink_kind_by_default(
    b: &dyn ReadOnlyBackend,
) {
    if !b.features().symlinks {
        return skip("backend stores no symlinks");
    }
    let m = b.build(&symlink_tree()).await;
    let entries = list(&m, &m.root, ListOpts::full()).await;
    let link = entries.iter().find(|e| e.name == "link").unwrap();
    assert_eq!(link.metadata.kind, EntryKind::Symlink);
}

pub async fn read_dir_following_symlinks_reports_target_kind(b: &dyn ReadOnlyBackend) {
    if !b.features().symlinks {
        return skip("backend stores no symlinks");
    }
    let m = b.build(&symlink_tree()).await;
    let entries = list(&m, &m.root, ListOpts::full().following_symlinks()).await;
    let link = entries.iter().find(|e| e.name == "link-to-dir").unwrap();
    assert_eq!(link.metadata.kind, EntryKind::Directory);
}

pub async fn open_read_follows_a_symlink(b: &dyn ReadOnlyBackend) {
    if !b.features().symlinks {
        return skip("backend stores no symlinks");
    }
    let m = b.build(&symlink_tree()).await;
    assert_eq!(read_all(&m, &m.path("link")).await, b"hello");
    assert_eq!(read_all(&m, &m.path("link-to-dir/inside")).await, b"in");
    let err = expect_err(m.fs.open_read(&m.path("broken")).await);
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

// ------------------------------------------------------------ honesty

pub async fn caps_watch_absent_or_honest(b: &dyn ReadOnlyBackend) {
    let m = b.build(&Tree::new()).await;
    let result = m.fs.watch(&m.root);
    if m.fs.caps_for(&m.root).contains(Caps::WATCH) {
        assert!(result.is_ok(), "WATCH claimed but watch() failed");
    } else {
        assert_eq!(expect_err(result).kind(), ErrorKind::Fatal);
    }
}

/// A backend that claims no write capability refuses every mutation with
/// an error and leaves the tree as it was; one that claims some is
/// exercised by the write-side suite instead.
pub async fn read_only_backend_refuses_every_mutation(b: &dyn ReadOnlyBackend) {
    let m = b
        .build(&Tree::new().file("a.txt", b"keep").file("d/x", b"y"))
        .await;
    let caps = m.fs.caps_for(&m.root);
    if caps.intersects(WRITE_CAPS) {
        return skip("backend claims write capabilities");
    }
    let a = m.path("a.txt");
    let d = m.path("d");
    let new = m.path("new.txt");
    // Refused for a reason other than "missing": these paths exist.
    fn refused<T>(what: &str, r: Result<T>) {
        let e = expect_err(r);
        assert_ne!(e.kind(), ErrorKind::NotFound, "{what}: {e}");
    }
    assert!(
        m.fs.open_write(&new, WriteOpts::create_new())
            .await
            .is_err()
    );
    refused(
        "overwrite",
        m.fs.open_write(&a, WriteOpts::overwrite()).await,
    );
    assert!(m.fs.create_dir(&m.path("nd"), None).await.is_err());
    refused("remove file", m.fs.remove(&a, RemoveKind::File).await);
    refused("remove tree", m.fs.remove(&d, RemoveKind::Recursive).await);
    refused("rename", m.fs.rename(&a, &new, RenameFlags::empty()).await);
    refused("link", m.fs.link(&a, &new).await);
    assert!(m.fs.symlink("a.txt", &new).await.is_err());
    refused(
        "chmod",
        m.fs.set_meta(&a, &MetaPatch::default().with_mode(0o600))
            .await,
    );
    let outcome = m.fs.server_side_copy(&a, &new, &|_| false).await;
    assert!(
        matches!(outcome, Ok(crate::CopyOutcome::Unsupported) | Err(_)),
        "a read-only backend copied a file"
    );
    // Nothing changed.
    assert_eq!(read_all(&m, &a).await, b"keep");
    assert_eq!(read_all(&m, &m.path("d/x")).await, b"y");
    assert_eq!(
        m.fs.stat(&new, false).await.unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        names(&list(&m, &m.root, ListOpts::names_only()).await),
        vec!["a.txt", "d"]
    );
}

/// Every check above, in the order the macro emits them.
pub const READ_ONLY_CHECKS: &[&str] = &[
    "list_empty_directory_yields_nothing",
    "list_single_file",
    "list_multiple_files_all_present",
    "list_includes_subdirectories",
    "list_includes_hidden_dotfiles",
    "list_names_only_still_reports_a_kind",
    "list_full_reports_size",
    "list_many_entries_all_arrive_across_chunks",
    "list_nested_directory_shows_only_its_children",
    "list_nonexistent_directory_errors_not_found",
    "list_a_file_not_a_directory_errors_conflict",
    "list_entries_agree_with_stat",
    "stat_reports_correct_size",
    "stat_reports_file_kind",
    "stat_reports_directory_kind",
    "stat_root_is_a_directory",
    "stat_nonexistent_path_is_not_found",
    "stat_missing_child_of_a_directory_is_not_found",
    "volume_stats_on_nonexistent_path_is_not_found",
    "set_meta_empty_patch_is_a_harmless_no_op",
    "directory_size_is_a_defined_value_not_a_hard_error",
    "open_read_returns_exact_contents",
    "open_read_large_file_in_small_reads",
    "open_read_nonexistent_is_not_found",
    "open_read_on_a_directory_is_conflict_not_a_hang",
    "an_open_file_says_which_it_is",
    "traits_and_read_order_hold_still",
    "concurrent_readers_are_independent",
    "caps_random_read_is_honest",
    "unicode_filenames_list_and_stat",
    "long_filename_255_bytes_lists_and_reads",
    "names_with_spaces_and_punctuation_survive",
    "a_file_nobody_writes_to_has_no_writers",
    "deeply_nested_unicode_path_round_trips",
    "stat_symlink_no_follow_reports_symlink_kind",
    "stat_symlink_follow_reports_target_kind",
    "stat_broken_symlink_no_follow_still_reports_symlink_kind",
    "stat_broken_symlink_follow_is_not_found",
    "list_dir_containing_a_symlink_reports_symlink_kind_by_default",
    "read_dir_following_symlinks_reports_target_kind",
    "open_read_follows_a_symlink",
    "caps_watch_absent_or_honest",
    "read_only_backend_refuses_every_mutation",
];

/// Emits one `#[tokio::test]` per read-only check, each building its
/// fixture from `$backend` (an expression of a type implementing
/// [`ReadOnlyBackend`], evaluated once per test).
///
/// `read_only_conformance!(backend, no_symlinks)` emits the symlink checks
/// as `#[ignore]`d tests, so a backend that stores no links shows them as
/// skipped rather than passed.
#[macro_export]
macro_rules! read_only_conformance {
    ($backend:expr) => {
        $crate::read_only_conformance!(@general $backend; [cfg(all())]);
        $crate::read_only_conformance!(@symlinks $backend; [cfg(all())]);
    };
    ($backend:expr, no_symlinks) => {
        #[test]
        fn backend_without_symlinks_says_so() {
            let backend = $backend;
            assert!(
                !$crate::conformance::ReadOnlyBackend::features(&backend).symlinks,
                "the no_symlinks arm is for backends that store no links"
            );
        }
        $crate::read_only_conformance!(@general $backend; [cfg(all())]);
        $crate::read_only_conformance!(
            @symlinks $backend; [ignore = "the backend stores no symbolic links"]
        );
    };
    (@general $backend:expr; $attr:tt) => {
        $crate::read_only_conformance!(@emit $backend; $attr;
            list_empty_directory_yields_nothing,
            list_single_file,
            list_multiple_files_all_present,
            list_includes_subdirectories,
            list_includes_hidden_dotfiles,
            list_names_only_still_reports_a_kind,
            list_full_reports_size,
            list_many_entries_all_arrive_across_chunks,
            list_nested_directory_shows_only_its_children,
            list_nonexistent_directory_errors_not_found,
            list_a_file_not_a_directory_errors_conflict,
            list_entries_agree_with_stat,
            stat_reports_correct_size,
            stat_reports_file_kind,
            stat_reports_directory_kind,
            stat_root_is_a_directory,
            stat_nonexistent_path_is_not_found,
            stat_missing_child_of_a_directory_is_not_found,
            volume_stats_on_nonexistent_path_is_not_found,
            set_meta_empty_patch_is_a_harmless_no_op,
            directory_size_is_a_defined_value_not_a_hard_error,
            open_read_returns_exact_contents,
            open_read_large_file_in_small_reads,
            open_read_nonexistent_is_not_found,
            open_read_on_a_directory_is_conflict_not_a_hang,
            an_open_file_says_which_it_is,
            traits_and_read_order_hold_still,
            concurrent_readers_are_independent,
            caps_random_read_is_honest,
            unicode_filenames_list_and_stat,
            long_filename_255_bytes_lists_and_reads,
            names_with_spaces_and_punctuation_survive,
            a_file_nobody_writes_to_has_no_writers,
            deeply_nested_unicode_path_round_trips,
            caps_watch_absent_or_honest,
            read_only_backend_refuses_every_mutation,
        );
    };
    (@symlinks $backend:expr; $attr:tt) => {
        $crate::read_only_conformance!(@emit $backend; $attr;
            stat_symlink_no_follow_reports_symlink_kind,
            stat_symlink_follow_reports_target_kind,
            stat_broken_symlink_no_follow_still_reports_symlink_kind,
            stat_broken_symlink_follow_is_not_found,
            list_dir_containing_a_symlink_reports_symlink_kind_by_default,
            read_dir_following_symlinks_reports_target_kind,
            open_read_follows_a_symlink,
        );
    };
    (@emit $backend:expr; $attr:tt; $($name:ident),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            #$attr
            async fn $name() {
                let backend = $backend;
                $crate::conformance::$name(&backend).await
            }
        )*
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_dirs_lists_parents_before_children() {
        let t = Tree::new().file("a/b/c", b"").dir("x").symlink("a/l", "y");
        assert_eq!(t.all_dirs(), vec!["a", "x", "a/b"]);
    }

    /// The checks exist in three places -- the `pub async fn`s, the
    /// `READ_ONLY_CHECKS` list and the macro -- and must agree.
    #[test]
    fn functions_list_and_macro_agree() {
        use std::collections::BTreeSet;
        let src = include_str!("conformance.rs");
        let fns: BTreeSet<&str> = src
            .lines()
            .filter_map(|l| l.strip_prefix("pub async fn "))
            .filter_map(|l| l.split('(').next())
            .collect();
        let start = src.find("pub const READ_ONLY_CHECKS").unwrap();
        let end = start + src[start..].find("];").unwrap();
        let listed: BTreeSet<&str> = src[start..end]
            .lines()
            .filter_map(|l| l.trim().strip_prefix('"'))
            .filter_map(|l| l.strip_suffix("\","))
            .collect();
        let mstart = src.find("macro_rules! read_only_conformance").unwrap();
        let mend = mstart + src[mstart..].find("\n}\n").unwrap();
        let emitted: Vec<&str> = src[mstart..mend]
            .lines()
            .map(str::trim)
            .filter_map(|l| l.strip_suffix(','))
            .filter(|l| {
                !l.is_empty()
                    && l.chars()
                        .all(|c| c.is_ascii_lowercase() || c == '_' || c.is_ascii_digit())
            })
            .collect();
        let emitted_set: BTreeSet<&str> = emitted.iter().copied().collect();
        assert_eq!(emitted.len(), emitted_set.len(), "a check emitted twice");
        assert_eq!(fns, listed, "pub async fns vs READ_ONLY_CHECKS");
        assert_eq!(fns, emitted_set, "pub async fns vs the macro");
    }

    #[test]
    fn check_list_has_no_duplicates() {
        let mut v = READ_ONLY_CHECKS.to_vec();
        v.sort();
        v.dedup();
        assert_eq!(v.len(), READ_ONLY_CHECKS.len());
    }
}
