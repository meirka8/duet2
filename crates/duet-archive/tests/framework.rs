// SPDX-License-Identifier: MIT
//! T-6.1.2: the archive framework itself, through a test format that can
//! express what `ar` cannot (explicit directories, symbolic links, special
//! files, arbitrary name bytes). The full read-only conformance suite runs
//! against it through the router, symlink checks included; then the tree
//! policy (sanitiser, duplicates, file/directory conflicts, links that try
//! to leave the archive) is checked end to end.
//!
//! "toyarc" is one line per member: `KIND<TAB>hex(name)<TAB>hex(payload)`,
//! `KIND` one of `F` (file, payload = contents), `D` (directory), `L`
//! (link, payload = target), `P` (FIFO), `C` (file declaring a compressed
//! size: payload = `size:compressed`).

mod common;

use std::sync::Arc;

use async_trait::async_trait;
use common::{World, nested, vp};
use duet_archive::{
    ArchiveFormat, ArchiveLimits, FileMember, Formats, IndexBuilder, MemberMeta, ParseMode, Probe,
    RawKind, RawMember, RejectReason,
};
use duet_types::{Caps, EntryKind, ErrorKind, Result, VPath, VfsError};
use duet_vfs::conformance::{Features, Mounted, ReadOnlyBackend, Tree, TreeEntry};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::MountSource;
use duet_vfs::{AsyncReadSeek, FileSystem, ListOpts};
use futures_util::StreamExt;
use tokio::io::AsyncReadExt;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// The toy format's lines into `out` (shared by the async and the
/// blocking parsers).
fn parse_text(text: &str, out: &mut IndexBuilder<Arc<Vec<u8>>>) -> Result<()> {
    let bad = || Box::new(VfsError::new(ErrorKind::Fatal, "bad toyarc line"));
    for line in text.lines() {
        let mut parts = line.split('\t');
        let (Some(kind), Some(name), payload) = (parts.next(), parts.next(), parts.next()) else {
            return Err(bad());
        };
        let name = unhex(name).ok_or_else(bad)?;
        let payload = unhex(payload.unwrap_or("")).ok_or_else(bad)?;
        let kind = match kind {
            "F" => RawKind::File {
                size: payload.len() as u64,
                compressed: None,
                data: Arc::new(payload),
            },
            "C" => {
                let s = String::from_utf8(payload).map_err(|_| bad())?;
                let (a, b) = s.split_once(':').ok_or_else(bad)?;
                RawKind::File {
                    size: a.parse().map_err(|_| bad())?,
                    compressed: Some(b.parse().map_err(|_| bad())?),
                    data: Arc::new(Vec::new()),
                }
            }
            "D" => RawKind::Dir,
            "L" => RawKind::Symlink { target: payload },
            "P" => RawKind::Special(EntryKind::Fifo),
            _ => return Err(bad()),
        };
        out.add(RawMember {
            name: &name,
            kind,
            meta: MemberMeta {
                mode: Some(0o644),
                ..Default::default()
            },
        })?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Default)]
struct Toy;

#[async_trait]
impl ArchiveFormat for Toy {
    type Locator = Arc<Vec<u8>>;
    type MountState = ();

    fn scheme(&self) -> &'static str {
        "toyarc"
    }

    fn is_encrypted(&self, _data: &Self::Locator) -> bool {
        false
    }

    fn describe(&self) -> &'static str {
        "toy archive"
    }

    fn probe_len(&self) -> usize {
        2
    }

    fn probe(&self, head: &[u8], _file_name: Option<&str>) -> Probe {
        if head.starts_with(b"F\t") || head.starts_with(b"D\t") {
            Probe::Magic
        } else {
            Probe::No
        }
    }

    async fn parse(&self, src: &MountSource, out: &mut IndexBuilder<Self::Locator>) -> Result<()> {
        let mut r = src.fs.open_read(&src.path).await?;
        let mut text = String::new();
        r.read_to_string(&mut text)
            .await
            .map_err(|e| Box::new(VfsError::from_io(e)))?;
        parse_text(&text, out)
    }

    fn member_caps(&self, _parent: Caps) -> Caps {
        Caps::RANDOM_READ | Caps::CHEAP_SEEK
    }

    async fn open_member(
        &self,
        _src: &MountSource,
        _state: &(),
        member: FileMember<'_, Self::Locator>,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        Ok(Box::new(std::io::Cursor::new(member.data.as_ref().clone())))
    }
}

/// A toy archive from `(kind, name bytes, payload)` lines.
fn toy(lines: &[(&str, &[u8], &[u8])]) -> Vec<u8> {
    let mut s = String::new();
    for (k, n, p) in lines {
        s.push_str(&format!("{k}\t{}\t{}\n", hex(n), hex(p)));
    }
    s.into_bytes()
}

fn world(limits: ArchiveLimits) -> World {
    let w = World::new(MemFs::new(), limits);
    Formats::empty()
        .with(Toy)
        .register_all(&w.table, limits)
        .unwrap();
    w
}

fn toy_root(w: &World, bytes: &[u8]) -> VPath {
    w.remote.put("/t.toy", bytes);
    nested("toyarc", vp("sftp://host/t.toy"))
}

// ------------------------------------------------------------ conformance

struct ToyBackend;

#[async_trait]
impl ReadOnlyBackend for ToyBackend {
    fn features(&self) -> Features {
        Features {
            symlinks: true,
            explicit_dirs: true,
            expected_caps: Caps::RANDOM_READ | Caps::CHEAP_SEEK | Caps::CHEAP_STAT,
        }
    }

    async fn build(&self, tree: &Tree) -> Mounted {
        let lines: Vec<(String, Vec<u8>, Vec<u8>)> = tree
            .entries
            .iter()
            .map(|e| match e {
                TreeEntry::File { path, contents } => {
                    ("F".into(), path.as_bytes().to_vec(), contents.clone())
                }
                TreeEntry::Dir { path } => ("D".into(), format!("{path}/").into_bytes(), vec![]),
                TreeEntry::Symlink { path, target } => (
                    "L".into(),
                    path.as_bytes().to_vec(),
                    format!("/{target}").into_bytes(),
                ),
            })
            .collect();
        let borrowed: Vec<(&str, &[u8], &[u8])> = lines
            .iter()
            .map(|(k, n, p)| (k.as_str(), n.as_slice(), p.as_slice()))
            .collect();
        let w = world(ArchiveLimits::DEFAULT);
        let root = toy_root(&w, &toy(&borrowed));
        let fs = w.vfs.clone();
        let keep = common::keep(w, &root).await;
        Mounted {
            fs,
            root,
            keep: Box::new(keep),
        }
    }
}

mod toy_routed {
    duet_vfs::read_only_conformance!(super::ToyBackend);
}

// ------------------------------------------------------------ policy

async fn names(fs: &dyn FileSystem, p: &VPath) -> Vec<String> {
    let mut s = fs.read_dir(p, ListOpts::full());
    let mut v = Vec::new();
    while let Some(c) = s.next().await {
        v.extend(c.unwrap().into_iter().map(|e| e.name));
    }
    v.sort();
    v
}

fn at(root: &VPath, rel: &str) -> VPath {
    let mut p = root.clone();
    for c in rel.split('/') {
        p = p.join(c).unwrap();
    }
    p
}

#[tokio::test]
async fn symlinks_never_resolve_outside_the_archive() {
    let w = world(ArchiveLimits::DEFAULT);
    // Something to steal, beside the archive in the parent filesystem.
    w.remote.put("/etc/passwd", b"root:x:0:0");
    let root = toy_root(
        &w,
        &toy(&[
            ("F", b"inside.txt", b"in"),
            ("L", b"up", b"../etc/passwd"),
            ("L", b"upup", b"../../../../etc/passwd"),
            ("L", b"abs", b"/etc/passwd"),
            ("L", b"absup", b"/../etc/passwd"),
            ("L", b"ok", b"inside.txt"),
        ]),
    );
    for l in ["up", "upup", "abs", "absup"] {
        let p = at(&root, l);
        // The link itself is listed, with its target as text.
        let meta = w.vfs.stat(&p, false).await.unwrap();
        assert_eq!(meta.kind, EntryKind::Symlink, "{l}");
        assert!(meta.symlink_target.is_some());
        // Following it finds nothing: never the parent's /etc/passwd.
        assert_eq!(
            w.vfs.stat(&p, true).await.unwrap_err().kind(),
            ErrorKind::NotFound,
            "{l}"
        );
        assert!(w.vfs.open_read(&p).await.is_err(), "{l}");
    }
    let mut r = w.vfs.open_read(&at(&root, "ok")).await.unwrap();
    let mut s = String::new();
    r.read_to_string(&mut s).await.unwrap();
    assert_eq!(s, "in");
}

#[tokio::test]
async fn a_member_below_a_link_cannot_be_written_through_it() {
    let w = world(ArchiveLimits::DEFAULT);
    w.remote.put("/etc/passwd", b"root:x:0:0");
    let root = toy_root(
        &w,
        &toy(&[
            ("L", b"link", b"/../../etc"),
            ("F", b"link/passwd", b"evil"),
        ]),
    );
    let meta = w.vfs.stat(&at(&root, "link"), false).await.unwrap();
    assert_eq!(meta.kind, EntryKind::Directory, "the directory wins");
    let mut r = w.vfs.open_read(&at(&root, "link/passwd")).await.unwrap();
    let mut s = String::new();
    r.read_to_string(&mut s).await.unwrap();
    assert_eq!(s, "evil");
    assert_eq!(w.remote.get("/etc/passwd").unwrap(), b"root:x:0:0");
}

#[tokio::test]
async fn hostile_names_are_absent_and_the_rest_browsable() {
    let w = world(ArchiveLimits::DEFAULT);
    let root = toy_root(
        &w,
        &toy(&[
            ("F", b"../../../tmp/evil", b"x"),
            ("F", b"/abs", b"x"),
            ("F", b"d/../../x", b"x"),
            ("F", b"C:/x", b"x"),
            ("F", b"a\0b", b"x"),
            ("F", &[b'n'; 300], b"x"),
            ("F", b".", b"x"),
            ("D", b"./ok//dir/", b""),
            ("F", b"ok/dir/./file", b"fine"),
        ]),
    );
    assert_eq!(names(&*w.vfs, &root).await, vec!["ok"]);
    assert_eq!(names(&*w.vfs, &at(&root, "ok/dir")).await, vec!["file"]);
}

#[tokio::test]
async fn special_members_list_but_do_not_read() {
    let w = world(ArchiveLimits::DEFAULT);
    let root = toy_root(&w, &toy(&[("P", b"fifo", b"")]));
    let p = at(&root, "fifo");
    assert_eq!(w.vfs.stat(&p, false).await.unwrap().kind, EntryKind::Fifo);
    assert_eq!(
        w.vfs.open_read(&p).await.err().unwrap().kind(),
        ErrorKind::Fatal
    );
}

#[tokio::test]
async fn declared_ratio_bombs_fail_the_open_with_a_clear_message() {
    let w = world(ArchiveLimits::DEFAULT);
    let root = toy_root(&w, &toy(&[("C", b"bomb", b"4503599627370496:42000")]));
    let err = w.vfs.stat(&root, false).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Fatal);
    let msg = err.to_string();
    assert!(
        msg.contains("decompression bomb") && msg.contains("max_ratio"),
        "{msg}"
    );
    assert!(msg.contains("toy archive"), "{msg}");
}

#[tokio::test]
async fn cp437_names_from_a_format_resolve() {
    let w = world(ArchiveLimits::DEFAULT);
    // "Ç" "é" in CP437: not UTF-8, so decoded as CP437.
    let root = toy_root(&w, &toy(&[("F", b"\x80a\x82.txt", b"x")]));
    assert_eq!(names(&*w.vfs, &root).await, vec!["Çaé.txt"]);
    assert!(w.vfs.stat(&at(&root, "Çaé.txt"), false).await.is_ok());
}

#[tokio::test]
async fn rejected_members_are_reported_by_the_index() {
    let mem = MemFs::new();
    mem.put(
        "/t.toy",
        &toy(&[("F", b"../x", b""), ("F", b"a", b"1"), ("F", b"a", b"2")]),
    );
    let src = common::source(mem, "/t.toy", "toyarc");
    let provider = duet_archive::ArchiveProvider::new(Toy, ArchiveLimits::DEFAULT);
    let idx = duet_vfs::TypedProvider::open_index(&provider, &src)
        .await
        .unwrap();
    let reasons: Vec<_> = idx.rejected().iter().map(|r| r.reason.clone()).collect();
    assert_eq!(
        reasons,
        vec![RejectReason::Traversal, RejectReason::Shadowed]
    );
    assert_eq!(idx.rejected()[0].name, "../x");
}

// ------------------------------------------------------------ format API

/// The toy format again, parsed on the blocking pool (as zip/7z codec
/// libraries need), with per-mount state (a counter, standing in for a
/// solid decoder kept between members) and per-member caps: members whose
/// contents start with `S` are "stored" (seekable cheaply), others not.
/// A member whose contents are `FAIL` cannot be opened.
#[derive(Debug, Clone, Copy, Default)]
struct SolidToy;

#[async_trait]
impl ArchiveFormat for SolidToy {
    type Locator = Arc<Vec<u8>>;
    type MountState = std::sync::atomic::AtomicUsize;

    fn scheme(&self) -> &'static str {
        "solidtoy"
    }

    fn is_encrypted(&self, _data: &Self::Locator) -> bool {
        false
    }

    fn describe(&self) -> &'static str {
        "solid toy archive"
    }

    fn probe_len(&self) -> usize {
        0
    }

    fn probe(&self, _head: &[u8], _file_name: Option<&str>) -> Probe {
        Probe::No
    }

    fn parse_mode(&self) -> ParseMode {
        ParseMode::Blocking
    }

    fn parse_blocking(
        &self,
        _src: &MountSource,
        input: &mut duet_vfs::mount::BlockingSource,
        out: &mut IndexBuilder<Self::Locator>,
    ) -> Result<()> {
        use std::io::Read;
        let mut text = String::new();
        input
            .read_to_string(&mut text)
            .map_err(duet_vfs::mount::BlockingSource::io_error)?;
        parse_text(&text, out)
    }

    fn member_caps(&self, _parent: Caps) -> Caps {
        Caps::RANDOM_READ
    }

    fn member_caps_for(&self, parent: Caps, data: &Self::Locator) -> Caps {
        if data.starts_with(b"S") {
            Caps::RANDOM_READ | Caps::CHEAP_SEEK
        } else {
            self.member_caps(parent)
        }
    }

    async fn open_member(
        &self,
        _src: &MountSource,
        state: &Self::MountState,
        member: FileMember<'_, Self::Locator>,
    ) -> Result<Box<dyn AsyncReadSeek>> {
        if member.data.as_slice() == b"FAIL" {
            return Err(Box::new(VfsError::new(
                ErrorKind::Fatal,
                "member data is damaged",
            )));
        }
        let n = state.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        Ok(Box::new(std::io::Cursor::new(n.to_string().into_bytes())))
    }
}

fn solid_world() -> (World, VPath) {
    let w = World::new(MemFs::new(), ArchiveLimits::DEFAULT);
    Formats::empty()
        .with(SolidToy)
        .register_all(&w.table, ArchiveLimits::DEFAULT)
        .unwrap();
    w.remote.put(
        "/s.toy",
        &toy(&[
            ("F", b"stored", b"Sdata"),
            ("F", b"packed", b"data"),
            ("F", b"broken", b"FAIL"),
        ]),
    );
    (w, nested("solidtoy", vp("sftp://host/s.toy")))
}

async fn read_string(fs: &dyn FileSystem, p: &VPath) -> String {
    let mut r = fs.open_read(p).await.unwrap();
    let mut s = String::new();
    r.read_to_string(&mut s).await.unwrap();
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocking_parser_runs_through_the_provider() {
    let (w, root) = solid_world();
    assert_eq!(
        names(&*w.vfs, &root).await,
        vec!["broken", "packed", "stored"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mount_state_persists_between_member_opens() {
    let (w, root) = solid_world();
    let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
    assert_eq!(read_string(&*w.vfs, &at(&root, "stored")).await, "1");
    assert_eq!(read_string(&*w.vfs, &at(&root, "packed")).await, "2");
    assert_eq!(read_string(&*w.vfs, &at(&root, "stored")).await, "3");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caps_are_answered_per_member() {
    let (w, root) = solid_world();
    let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
    assert_eq!(w.vfs.caps_for(&root), Caps::RANDOM_READ | Caps::CHEAP_STAT);
    assert_eq!(
        w.vfs.caps_for(&at(&root, "stored")),
        Caps::RANDOM_READ | Caps::CHEAP_SEEK | Caps::CHEAP_STAT
    );
    assert_eq!(
        w.vfs.caps_for(&at(&root, "packed")),
        Caps::RANDOM_READ | Caps::CHEAP_STAT
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_that_fails_to_open_is_named_in_the_error() {
    let (w, root) = solid_world();
    let p = at(&root, "broken");
    let err = w.vfs.open_read(&p).await.err().unwrap();
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert_eq!(err.path(), Some(&p), "{err}");
    assert!(err.to_string().contains("solid toy archive"), "{err}");
}
