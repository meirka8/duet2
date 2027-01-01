// SPDX-License-Identifier: MIT
//! Shared test helpers: an `ar` writer (GNU and BSD name styles, plus raw
//! headers for hostile cases), and the conformance backends that serve an
//! `ar` archive through the mount table in every arrangement the plan
//! asks for (on the local disk, in `MemFs`, in a `MemFs` that cannot seek
//! so the table spills, and nested ar-in-ar).

#![allow(dead_code)]

use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use duet_archive::{ArchiveLimits, register_builtin};
use duet_types::{Authority, Caps, MountId, Scheme, UnixPathBuf, VPath};
use duet_vfs::conformance::{Features, Mounted, ReadOnlyBackend, Tree, TreeEntry};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{MountOptions, MountSource};
use duet_vfs::{FileSystem, LocalFs, MountTable, MountTableConfig, Vfs};

// ------------------------------------------------------------ ar writer

/// One raw 60-byte header. Fields are written as given (so hostile tests
/// can put anything in them), space-padded, and truncated to width.
pub fn header(name: &str, size: &str) -> Vec<u8> {
    header_full(name, "0", "0", "0", "644", size, b"`\n")
}

pub fn header_full(
    name: &str,
    mtime: &str,
    uid: &str,
    gid: &str,
    mode: &str,
    size: &str,
    term: &[u8; 2],
) -> Vec<u8> {
    fn pad(s: &str, w: usize) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.truncate(w);
        v.resize(w, b' ');
        v
    }
    let mut h = Vec::with_capacity(60);
    h.extend(pad(name, 16));
    h.extend(pad(mtime, 12));
    h.extend(pad(uid, 6));
    h.extend(pad(gid, 6));
    h.extend(pad(mode, 8));
    h.extend(pad(size, 10));
    h.extend_from_slice(term);
    assert_eq!(h.len(), 60);
    h
}

fn push_member(out: &mut Vec<u8>, header: Vec<u8>, data: &[u8]) {
    out.extend(header);
    out.extend_from_slice(data);
    if out.len() % 2 == 1 {
        out.push(b'\n');
    }
}

/// A GNU-style archive: short names as `name/`, others (long, or with a
/// `/` in them) through a `//` long-name table.
pub fn ar_gnu(members: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut table = Vec::new();
    let mut names = Vec::new();
    for (name, _) in members {
        if name.len() <= 15 && !name.contains(&b'/') && !name.contains(&b' ') {
            let mut n = name.to_vec();
            n.push(b'/');
            names.push(String::from_utf8_lossy(&n).into_owned());
        } else {
            names.push(format!("/{}", table.len()));
            table.extend_from_slice(name);
            table.extend_from_slice(b"/\n");
        }
    }
    let mut out = b"!<arch>\n".to_vec();
    // A symbol table, as `ar s` leaves; the reader skips it.
    push_member(&mut out, header("/", "4"), &[0, 0, 0, 0]);
    if !table.is_empty() {
        push_member(&mut out, header("//", &table.len().to_string()), &table);
    }
    for ((_, data), name) in members.iter().zip(names) {
        push_member(
            &mut out,
            header_full(
                &name,
                "1700000000",
                "1000",
                "1000",
                "100644",
                &data.len().to_string(),
                b"`\n",
            ),
            data,
        );
    }
    out
}

/// A BSD-style archive: every name as `#1/N` in front of the data.
pub fn ar_bsd(members: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut out = b"!<arch>\n".to_vec();
    push_member(&mut out, header("__.SYMDEF", "0"), b"");
    for (name, data) in members {
        let mut body = name.to_vec();
        body.extend_from_slice(data);
        push_member(
            &mut out,
            header(&format!("#1/{}", name.len()), &body.len().to_string()),
            &body,
        );
    }
    out
}

/// A conformance tree as `ar` members (files only: `ar` has neither
/// directories, which become implicit, nor links).
pub fn tree_members(tree: &Tree) -> Vec<(Vec<u8>, Vec<u8>)> {
    tree.entries
        .iter()
        .filter_map(|e| match e {
            TreeEntry::File { path, contents } => {
                Some((path.as_bytes().to_vec(), contents.clone()))
            }
            TreeEntry::Dir { .. } => None,
            TreeEntry::Symlink { .. } => panic!("ar stores no symlinks"),
        })
        .collect()
}

pub fn borrow(members: &[(Vec<u8>, Vec<u8>)]) -> Vec<(&[u8], &[u8])> {
    members
        .iter()
        .map(|(n, d)| (n.as_slice(), d.as_slice()))
        .collect()
}

// ------------------------------------------------------------ worlds

pub fn sftp_root() -> MountId {
    MountId::Root {
        scheme: Scheme::new("sftp").unwrap(),
        authority: Some(Authority::host_only("host")),
    }
}

pub fn nested(scheme: &str, container: VPath) -> VPath {
    VPath::new(
        MountId::Nested {
            scheme: Scheme::new(scheme).unwrap(),
            parent: Arc::new(container),
        },
        UnixPathBuf::root(),
    )
}

pub fn vp(s: &str) -> VPath {
    VPath::from_str(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

/// A mount table with `file:` (LocalFs) and `sftp://host` (a `MemFs`)
/// roots and every built-in format, spilling into a temp dir.
pub struct World {
    pub table: MountTable,
    pub vfs: Arc<dyn FileSystem>,
    pub remote: MemFs,
    pub dir: tempfile::TempDir,
}

impl World {
    pub fn new(remote: MemFs, limits: ArchiveLimits) -> World {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(MountTableConfig {
            spill_root: Some(dir.path().join("mounts")),
            ..MountTableConfig::default()
        });
        table.register_root(MountId::local(), Arc::new(LocalFs));
        table.register_root(sftp_root(), Arc::new(remote.clone()));
        register_builtin(&table, limits).unwrap();
        World {
            vfs: Arc::new(Vfs::new(table.clone())),
            table,
            remote,
            dir,
        }
    }

    pub fn plain() -> World {
        World::new(MemFs::new(), ArchiveLimits::DEFAULT)
    }

    /// `bytes` stored at `/a/<name>` in the `MemFs`; returns the mount root
    /// of it as an `ar:` archive.
    pub fn remote_ar(&self, name: &str, bytes: &[u8]) -> VPath {
        self.remote.put(&format!("/a/{name}"), bytes);
        nested("ar", vp(&format!("sftp://host/a/{name}")))
    }
}

/// A `MountSource` for calling a provider directly, without a table.
pub fn source(fs: MemFs, inner: &str, id_scheme: &str) -> MountSource {
    let size = fs.get(inner).map(|d| d.len() as u64).unwrap_or(0);
    let path = VPath::new(sftp_root(), UnixPathBuf::new(inner).unwrap());
    MountSource {
        id: nested(id_scheme, path.clone()).mount().clone(),
        fs: Arc::new(fs),
        path,
        size,
        spilled: false,
        confidential: false,
        options: MountOptions::default(),
    }
}

/// A filesystem that cancels `token` once `after` bytes were read from it.
pub struct CancelAfter {
    pub inner: MemFs,
    pub token: duet_vfs::mount::CancelToken,
    pub after: u64,
}

struct CancellingReader {
    inner: Box<dyn duet_vfs::AsyncReadSeek>,
    pub token: duet_vfs::mount::CancelToken,
    left: u64,
}

impl tokio::io::AsyncRead for CancellingReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = (buf.filled().len() - before) as u64;
        self.left = self.left.saturating_sub(n);
        if self.left == 0 {
            self.token.cancel();
        }
        r
    }
}

impl tokio::io::AsyncSeek for CancellingReader {
    fn start_seek(mut self: std::pin::Pin<&mut Self>, p: std::io::SeekFrom) -> std::io::Result<()> {
        std::pin::Pin::new(&mut self.inner).start_seek(p)
    }

    fn poll_complete(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<u64>> {
        std::pin::Pin::new(&mut self.inner).poll_complete(cx)
    }
}

#[async_trait::async_trait]
impl FileSystem for CancelAfter {
    fn scheme(&self) -> &'static str {
        "sftp"
    }
    fn caps(&self) -> Caps {
        self.inner.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        self.inner.caps_for(p)
    }
    fn read_dir(
        &self,
        p: &duet_types::VPath,
        o: duet_vfs::ListOpts,
    ) -> futures_core::stream::BoxStream<'_, duet_types::Result<Vec<duet_vfs::DirEntry>>> {
        self.inner.read_dir(p, o)
    }
    async fn stat(
        &self,
        p: &duet_types::VPath,
        f: bool,
    ) -> duet_types::Result<duet_types::Metadata> {
        self.inner.stat(p, f).await
    }
    async fn volume_stats(
        &self,
        p: &duet_types::VPath,
    ) -> duet_types::Result<duet_vfs::VolumeStats> {
        self.inner.volume_stats(p).await
    }
    async fn open_read(
        &self,
        p: &duet_types::VPath,
    ) -> duet_types::Result<Box<dyn duet_vfs::AsyncReadSeek>> {
        Ok(Box::new(CancellingReader {
            inner: self.inner.open_read(p).await?,
            token: self.token.clone(),
            left: self.after,
        }))
    }
    async fn open_write(
        &self,
        p: &duet_types::VPath,
        o: duet_vfs::WriteOpts,
    ) -> duet_types::Result<Box<dyn duet_vfs::AsyncWriteCommit>> {
        self.inner.open_write(p, o).await
    }
    async fn create_dir(
        &self,
        p: &duet_types::VPath,
        m: Option<duet_vfs::Mode>,
    ) -> duet_types::Result<()> {
        self.inner.create_dir(p, m).await
    }
    async fn remove(
        &self,
        p: &duet_types::VPath,
        k: duet_vfs::RemoveKind,
    ) -> duet_types::Result<()> {
        self.inner.remove(p, k).await
    }
    async fn rename(
        &self,
        a: &duet_types::VPath,
        b: &duet_types::VPath,
        f: duet_vfs::RenameFlags,
    ) -> duet_types::Result<()> {
        self.inner.rename(a, b, f).await
    }
    async fn link(&self, a: &duet_types::VPath, b: &duet_types::VPath) -> duet_types::Result<()> {
        self.inner.link(a, b).await
    }
    async fn symlink(&self, t: &str, p: &duet_types::VPath) -> duet_types::Result<()> {
        self.inner.symlink(t, p).await
    }
    async fn set_meta(
        &self,
        p: &duet_types::VPath,
        m: &duet_types::MetaPatch,
    ) -> duet_types::Result<()> {
        self.inner.set_meta(p, m).await
    }
    fn watch(
        &self,
        p: &duet_types::VPath,
    ) -> duet_types::Result<futures_core::stream::BoxStream<'_, duet_vfs::ChangeEvent>> {
        self.inner.watch(p)
    }
    async fn server_side_copy(
        &self,
        a: &duet_types::VPath,
        b: &duet_types::VPath,
        f: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> duet_types::Result<duet_vfs::CopyOutcome> {
        self.inner.server_side_copy(a, b, f).await
    }
}

// ------------------------------------------------------------ backends

/// Where the conformance tree's `ar` archive lives.
#[derive(Clone, Copy, Debug)]
pub enum ArBackend {
    /// GNU names, on the local disk (`ar:file:///tmp/../t.a!/`).
    Local,
    /// BSD names, in a `MemFs` served as `sftp://host`.
    Mem,
    /// In a `MemFs` without `RANDOM_READ`/`CHEAP_SEEK`: the table spills
    /// it to a local copy first.
    MemSpilled,
    /// Inside another `ar` archive in the `MemFs` (`ar:ar:sftp://...`).
    Nested,
}

/// What a fixture keeps alive: the world, and a `"tab"` lease on the
/// archive mount, as a panel showing it holds one (without it the router
/// closes the mount after each call, and `caps_for` of a closed mount is
/// empty by design).
pub struct Keep {
    pub lease: duet_vfs::MountLease,
    pub world: World,
}

/// Opens `root`'s mount and keeps it open.
pub async fn keep(world: World, root: &VPath) -> Keep {
    let lease = world
        .table
        .mount(root.mount(), "tab")
        .await
        .unwrap_or_else(|e| panic!("mounting {root}: {e}"));
    Keep { lease, world }
}

#[async_trait]
impl ReadOnlyBackend for ArBackend {
    fn features(&self) -> Features {
        Features {
            symlinks: false,
            explicit_dirs: false,
            expected_caps: Caps::RANDOM_READ | Caps::CHEAP_SEEK | Caps::CHEAP_STAT,
        }
    }

    async fn build(&self, tree: &Tree) -> Mounted {
        let members = tree_members(tree);
        let members = borrow(&members);
        let (world, root) = match self {
            ArBackend::Local => {
                let world = World::plain();
                let file = world.dir.path().join("t.a");
                std::fs::write(&file, ar_gnu(&members)).unwrap();
                let container = VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap());
                (world, nested("ar", container))
            }
            ArBackend::Mem => {
                let world = World::plain();
                let root = world.remote_ar("t.a", &ar_bsd(&members));
                (world, root)
            }
            ArBackend::MemSpilled => {
                let mem = MemFs::new()
                    .with_caps(MemFs::DEFAULT_CAPS - Caps::RANDOM_READ - Caps::CHEAP_SEEK);
                let world = World::new(mem, ArchiveLimits::DEFAULT);
                let root = world.remote_ar("t.a", &ar_gnu(&members));
                (world, root)
            }
            ArBackend::Nested => {
                let world = World::plain();
                let inner = ar_gnu(&members);
                let outer = ar_bsd(&[
                    (b"before.txt", b"pad"),
                    (b"inner.a", &inner),
                    (b"z", b"after"),
                ]);
                let outer_root = world.remote_ar("outer.a", &outer);
                (world, nested("ar", outer_root.join("inner.a").unwrap()))
            }
        };
        let fs = world.vfs.clone();
        let keep = keep(world, &root).await;
        Mounted {
            fs,
            root,
            keep: Box::new(keep),
        }
    }
}

/// Whether a test has its process to itself, as with nextest; not so with
/// `cargo test`. One that needs it skips itself otherwise.
pub fn own_process() -> bool {
    let own = std::env::var_os("NEXTEST").is_some();
    if !own {
        eprintln!("SKIPPED: needs a process of its own (cargo nextest run)");
    }
    own
}

/// Other open archives whose lists of files leave room for small ones only.
/// Only with [`own_process`]: the limits are shared.
pub fn no_room_for_lists() -> Vec<duet_archive::IndexBuilder<()>> {
    let full = || {
        let mut b = duet_archive::IndexBuilder::new(
            duet_archive::ArchiveLimits::DEFAULT,
            duet_archive::member::NameOptions::UNIX,
            1,
        );
        b.hold(64 << 20).unwrap();
        b
    };
    vec![full(), full(), full()]
}

/// `tests/fixtures/rar/test_read_format_<name>.rar`: an archive made by RAR,
/// from libarchive's tests (the `README.md` there says more).
pub fn made_by_rar(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rar")
        .join(format!("test_read_format_{name}.rar"));
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// Whether a test that needs `program` can run. `DUET_REQUIRE_IMAGE_TOOLS`
/// (set in CI) makes a missing one a failure.
pub fn have_tool(program: &str) -> bool {
    let there = std::process::Command::new(program)
        .arg("--version")
        .output()
        .is_ok();
    let required = std::env::var_os("DUET_REQUIRE_IMAGE_TOOLS").is_some();
    assert!(there || !required, "{program} is not installed");
    if !there {
        eprintln!("SKIPPED: {program} is not installed");
    }
    there
}

/// `one`, with `x`s in its file `a`, is replaced by `two`, with `y`s there,
/// while it is open: nothing of `two` is read by `one`'s table.
pub async fn replaced_while_open(scheme: &str, one: &[u8], two: &[u8]) {
    async fn read(fs: &dyn FileSystem, p: &VPath) -> Result<Vec<u8>, String> {
        use tokio::io::AsyncReadExt;
        let mut r = fs.open_read(p).await.map_err(|e| e.to_string())?;
        let mut v = Vec::new();
        r.read_to_end(&mut v).await.map_err(|e| e.to_string())?;
        Ok(v)
    }
    let w = World::plain();
    let path = w.dir.path().join("container");
    std::fs::write(&path, one).unwrap();
    let on_disk = VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap());
    let a = nested(scheme, on_disk).join("a").unwrap();
    let old = w.table.mount(a.mount(), "tab").await.unwrap();
    assert_eq!(read(&**old.fs(), &a).await.unwrap(), [b'x'; 3000]);
    let new = path.with_extension("new");
    std::fs::write(&new, two).unwrap();
    std::fs::rename(&new, &path).unwrap();
    let e = read(&**old.fs(), &a).await.unwrap_err();
    assert!(e.contains("the archive changed"), "{e}");
    assert!(!w.table.refresh(&old).await.unwrap());
    let new = w.table.mount(a.mount(), "tab").await.unwrap();
    assert_eq!(read(&**new.fs(), &a).await.unwrap(), [b'y'; 3000]);
}
