// SPDX-License-Identifier: MIT
//! `MemFs` — an in-memory [`FileSystem`] for tests (feature
//! `test-backends`).
//!
//! It stands in for a remote backend until Phase 7 brings real ones: the
//! mount-table tests register it as the `sftp://host` root and mount
//! archives on files inside it, and the VFS conformance suite runs against
//! it directly and through the router. It ignores the mount part of the
//! paths it is given and keys everything by the inner path, so it can be
//! registered under any root.
//!
//! Semantics follow `LocalFs` where the conformance suite pins them down:
//! write-then-commit publishes atomically, `rename` follows `renameat2`'s
//! flags, symlinks store their target text verbatim and resolve absolute
//! and relative targets (up to 40 hops). It does not model permission
//! enforcement, hard links, watching, or `..` path components (refused
//! with `Fatal`).
//!
//! Its capabilities can be narrowed with [`MemFs::with_caps`]; without
//! `RANDOM_READ` its readers refuse to seek anywhere but where they are,
//! which is what a forward-only remote stream does.

use std::collections::BTreeMap;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use duet_types::{
    Caps, EntryKind, ErrorKind, MetaPatch, Metadata, Result, Timestamp, VPath, VfsError,
};
use futures_core::stream::BoxStream;
use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};

use crate::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CommitOutcome, CopyOutcome, DirEntry, FileSystem,
    ListOpts, Mode, RemoveKind, RenameFlags, VolumeStats, WriteOpts,
};

const S_IFREG: u32 = 0o100_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFLNK: u32 = 0o120_000;
const MAX_SYMLINK_HOPS: usize = 40;
const CHUNK: usize = 128;

#[derive(Clone)]
enum NodeKind {
    File(Arc<Vec<u8>>),
    Dir,
    Symlink(String),
}

#[derive(Clone)]
struct Node {
    kind: NodeKind,
    mode: u32,
    uid: u32,
    gid: u32,
    modified: Timestamp,
    accessed: Timestamp,
    ino: u64,
    xattrs: BTreeMap<String, Vec<u8>>,
}

struct Tree {
    /// Inner path (`/`, `/a`, `/a/b`) -> node. `/` always exists.
    nodes: BTreeMap<String, Node>,
    next_ino: u64,
}

fn now() -> Timestamp {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Timestamp::new(d.as_secs() as i64, d.subsec_nanos())
}

fn err(kind: ErrorKind, msg: &str, p: &VPath) -> Box<VfsError> {
    Box::new(VfsError::new(kind, format!("MemFs: {msg}")).with_path(p.clone()))
}

/// The parent key of a non-root key.
fn parent_key(key: &str) -> &str {
    match key.rfind('/') {
        Some(0) => "/",
        Some(i) => &key[..i],
        None => "/",
    }
}

fn child_key(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// `true` if `key` is `root` or below it.
fn within(key: &str, root: &str) -> bool {
    root == "/" || key == root || key.strip_prefix(root).is_some_and(|r| r.starts_with('/'))
}

/// Lexically joins a symlink target onto the link's directory.
fn resolve_target(link_key: &str, target: &str) -> String {
    let mut parts: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        parent_key(link_key)
            .split('/')
            .filter(|c| !c.is_empty())
            .collect()
    };
    for c in target.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    format!("/{}", parts.join("/"))
}

impl Tree {
    fn new() -> Self {
        let mut nodes = BTreeMap::new();
        let t = now();
        nodes.insert(
            "/".to_string(),
            Node {
                kind: NodeKind::Dir,
                mode: 0o755,
                uid: 0,
                gid: 0,
                modified: t,
                accessed: t,
                ino: 1,
                xattrs: BTreeMap::new(),
            },
        );
        Tree { nodes, next_ino: 2 }
    }

    fn new_node(&mut self, kind: NodeKind, mode: u32) -> Node {
        let t = now();
        let ino = self.next_ino;
        self.next_ino += 1;
        Node {
            kind,
            mode,
            uid: 0,
            gid: 0,
            modified: t,
            accessed: t,
            ino,
            xattrs: BTreeMap::new(),
        }
    }

    /// Follows symlinks at `key` until a non-link (or a dangling target).
    fn follow(&self, key: &str, p: &VPath) -> Result<String> {
        let mut cur = key.to_string();
        for _ in 0..MAX_SYMLINK_HOPS {
            match self.nodes.get(&cur) {
                Some(Node {
                    kind: NodeKind::Symlink(t),
                    ..
                }) => cur = resolve_target(&cur, t),
                _ => return Ok(cur),
            }
        }
        Err(err(
            ErrorKind::Fatal,
            "too many levels of symbolic links",
            p,
        ))
    }

    /// `key` with symlinks among its directory components resolved (the
    /// last component is left alone), as a path walk does. Only the read
    /// side (`read_dir`, `stat`, `open_read`) uses it: the write-side
    /// methods still treat a symlinked parent as missing, a known gap of
    /// this test backend (LocalFs follows such parents through the kernel).
    fn resolve_parents(&self, key: &str, p: &VPath) -> Result<String> {
        let comps: Vec<&str> = key.split('/').filter(|c| !c.is_empty()).collect();
        let Some((last, dirs)) = comps.split_last() else {
            return Ok(key.to_string());
        };
        let mut cur = String::from("/");
        for c in dirs {
            let next = if cur == "/" {
                format!("/{c}")
            } else {
                format!("{cur}/{c}")
            };
            cur = self.follow(&next, p)?;
        }
        Ok(if cur == "/" {
            format!("/{last}")
        } else {
            format!("{cur}/{last}")
        })
    }

    fn get(&self, key: &str, p: &VPath) -> Result<&Node> {
        self.nodes
            .get(key)
            .ok_or_else(|| err(ErrorKind::NotFound, "no such file or directory", p))
    }

    /// Checks the parent of `key` is an existing directory.
    fn check_parent(&self, key: &str, p: &VPath) -> Result<()> {
        match self.nodes.get(parent_key(key)) {
            Some(Node {
                kind: NodeKind::Dir,
                ..
            }) => Ok(()),
            Some(_) => Err(err(ErrorKind::Conflict, "parent is not a directory", p)),
            None => Err(err(
                ErrorKind::NotFound,
                "parent directory does not exist",
                p,
            )),
        }
    }

    fn children(&self, dir: &str) -> Vec<(String, String)> {
        let prefix = if dir == "/" {
            "/".to_string()
        } else {
            format!("{dir}/")
        };
        self.nodes
            .range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
            .filter(|(k, _)| k.len() > prefix.len() && !k[prefix.len()..].contains('/'))
            .map(|(k, _)| (k[prefix.len()..].to_string(), k.clone()))
            .collect()
    }

    fn subtree_keys(&self, root: &str) -> Vec<String> {
        self.nodes
            .keys()
            .filter(|k| within(k, root))
            .cloned()
            .collect()
    }

    fn metadata(&self, key: &str, node: &Node) -> Metadata {
        let (kind, size, type_bits, target) = match &node.kind {
            NodeKind::File(data) => (EntryKind::File, data.len() as u64, S_IFREG, None),
            NodeKind::Dir => (EntryKind::Directory, 0, S_IFDIR, None),
            NodeKind::Symlink(t) => (EntryKind::Symlink, t.len() as u64, S_IFLNK, Some(t.clone())),
        };
        let _ = key;
        let mut m = Metadata::minimal(kind);
        m.size = size;
        m.modified = Some(node.modified);
        m.accessed = Some(node.accessed);
        m.mode = Some(type_bits | (node.mode & 0o7777));
        m.uid = Some(node.uid);
        m.gid = Some(node.gid);
        m.nlink = Some(1);
        m.dev = Some(0x4d45_4d46); // "MEMF"
        m.ino = Some(node.ino);
        m.symlink_target = target;
        if !node.xattrs.is_empty() {
            m.xattrs = Some(node.xattrs.clone());
        }
        m
    }
}

/// See [`MemFs::with_ctime`].
#[derive(Clone)]
struct Ctime {
    stats: Arc<AtomicU64>,
    at: Arc<dyn Fn(u64) -> Timestamp + Send + Sync>,
}

/// An in-memory filesystem. Cloning shares the tree.
#[derive(Clone)]
pub struct MemFs {
    caps: Caps,
    ctime: Option<Ctime>,
    tree: Arc<Mutex<Tree>>,
}

impl Default for MemFs {
    fn default() -> Self {
        MemFs::new()
    }
}

impl std::fmt::Debug for MemFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemFs").field("caps", &self.caps).finish()
    }
}

impl MemFs {
    /// The capabilities a fresh `MemFs` claims.
    pub const DEFAULT_CAPS: Caps = Caps::RANDOM_READ
        .union(Caps::CHEAP_SEEK)
        .union(Caps::RENAME)
        .union(Caps::ATOMIC_REPLACE)
        .union(Caps::SYMLINK)
        .union(Caps::XATTR)
        .union(Caps::PERMISSIONS)
        .union(Caps::TIMESTAMPS)
        .union(Caps::CHEAP_STAT);

    /// An empty filesystem (just `/`) with [`Self::DEFAULT_CAPS`].
    pub fn new() -> Self {
        MemFs {
            caps: Self::DEFAULT_CAPS,
            ctime: None,
            tree: Arc::new(Mutex::new(Tree::new())),
        }
    }

    /// The same tree, with every `stat` reporting `ctime(n)` as
    /// `Metadata::changed`, `n` counting the calls from 0: a backend whose
    /// ctime does not only move when the file does. Without this there is
    /// no ctime at all.
    pub fn with_ctime(mut self, ctime: impl Fn(u64) -> Timestamp + Send + Sync + 'static) -> Self {
        self.ctime = Some(Ctime {
            stats: Arc::default(),
            at: Arc::new(ctime),
        });
        self
    }

    /// How many `stat`s [`Self::with_ctime`] has counted.
    pub fn stats(&self) -> u64 {
        self.ctime
            .as_ref()
            .map_or(0, |c| c.stats.load(Ordering::Relaxed))
    }

    /// The same tree, claiming only `caps & DEFAULT_CAPS`. Without
    /// `RANDOM_READ`, readers refuse to seek.
    pub fn with_caps(mut self, caps: Caps) -> Self {
        self.caps = caps & Self::DEFAULT_CAPS;
        self
    }

    fn tree(&self) -> MutexGuard<'_, Tree> {
        self.tree.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn key(p: &VPath) -> Result<String> {
        if p.inner().components().any(|c| c == "..") {
            return Err(err(ErrorKind::Fatal, "'..' components are not resolved", p));
        }
        Ok(p.inner().as_str().to_string())
    }

    /// Test setup: writes `data` at `inner` (an absolute path), creating
    /// missing parent directories.
    pub fn put(&self, inner: &str, data: &[u8]) {
        self.put_node(inner, NodeKind::File(Arc::new(data.to_vec())), 0o644);
    }

    /// Test setup: gives the existing file `inner` other content and keeps
    /// all else about it, as a rewrite in place that puts the modification
    /// time back.
    pub fn rewrite_quietly(&self, inner: &str, data: &[u8]) {
        let mut tree = self.tree();
        let node = tree.nodes.get_mut(inner).expect("the file exists");
        assert!(matches!(node.kind, NodeKind::File(_)), "{inner}: no file");
        node.kind = NodeKind::File(Arc::new(data.to_vec()));
    }

    /// Test setup: creates directory `inner` and any missing parents.
    pub fn put_dir(&self, inner: &str) {
        if inner.split('/').all(str::is_empty) {
            return;
        }
        self.put_node(inner, NodeKind::Dir, 0o755);
    }

    /// Test setup: creates a symlink at `inner` storing `target` verbatim.
    pub fn put_symlink(&self, inner: &str, target: &str) {
        self.put_node(inner, NodeKind::Symlink(target.to_string()), 0o777);
    }

    fn put_node(&self, inner: &str, kind: NodeKind, mode: u32) {
        let mut tree = self.tree();
        let mut dir = String::from("/");
        let comps: Vec<&str> = inner.split('/').filter(|c| !c.is_empty()).collect();
        let (last, dirs) = comps.split_last().expect("setup needs a name");
        for c in dirs {
            dir = child_key(&dir, c);
            if !tree.nodes.contains_key(&dir) {
                let n = tree.new_node(NodeKind::Dir, 0o755);
                tree.nodes.insert(dir.clone(), n);
            }
        }
        let key = child_key(&dir, last);
        if matches!(kind, NodeKind::Dir) && tree.nodes.contains_key(&key) {
            return;
        }
        let n = tree.new_node(kind, mode);
        tree.nodes.insert(key, n);
    }

    /// Test inspection: the content of the file at `inner`, if any.
    pub fn get(&self, inner: &str) -> Option<Vec<u8>> {
        match &self.tree().nodes.get(inner)?.kind {
            NodeKind::File(d) => Some(d.as_ref().clone()),
            _ => None,
        }
    }
}

#[async_trait]
impl FileSystem for MemFs {
    fn scheme(&self) -> &'static str {
        "mem"
    }

    fn caps(&self) -> Caps {
        self.caps
    }

    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        let result = (|| {
            let key = Self::key(p)?;
            let tree = self.tree();
            let key = tree.resolve_parents(&key, p)?;
            let dir = tree.follow(&key, p)?;
            match tree.get(&dir, p)?.kind {
                NodeKind::Dir => {}
                _ => return Err(err(ErrorKind::Conflict, "not a directory", p)),
            }
            let mut entries = Vec::new();
            for (name, ckey) in tree.children(&dir) {
                let node = &tree.nodes[&ckey];
                let mut meta = tree.metadata(&ckey, node);
                if opts.follow_symlinks && meta.kind == EntryKind::Symlink {
                    let target = tree.follow(&ckey, p)?;
                    if let Some(t) = tree.nodes.get(&target) {
                        meta = tree.metadata(&target, t);
                    }
                }
                entries.push(DirEntry::new(name, meta));
            }
            Ok(entries)
        })();
        let chunks: Vec<Result<Vec<DirEntry>>> = match result {
            Err(e) => vec![Err(e)],
            Ok(entries) => entries.chunks(CHUNK).map(|c| Ok(c.to_vec())).collect(),
        };
        Box::pin(futures_util::stream::iter(chunks))
    }

    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        let key = Self::key(p)?;
        let tree = self.tree();
        let key = tree.resolve_parents(&key, p)?;
        let key = if follow { tree.follow(&key, p)? } else { key };
        let node = tree.get(&key, p)?;
        let mut m = tree.metadata(&key, node);
        if let Some(c) = &self.ctime {
            m.changed = Some((c.at)(c.stats.fetch_add(1, Ordering::Relaxed)));
        }
        Ok(m)
    }

    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        let key = Self::key(p)?;
        self.tree().get(&key, p)?;
        Err(err(ErrorKind::Fatal, "has no volume to report on", p))
    }

    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        let key = Self::key(p)?;
        let tree = self.tree();
        let key = tree.resolve_parents(&key, p)?;
        let key = tree.follow(&key, p)?;
        let data = match &tree.get(&key, p)?.kind {
            NodeKind::File(d) => d.clone(),
            NodeKind::Dir => return Err(err(ErrorKind::Conflict, "is a directory", p)),
            NodeKind::Symlink(_) => return Err(err(ErrorKind::NotFound, "dangling link", p)),
        };
        Ok(Box::new(MemReader {
            data,
            pos: 0,
            seekable: self.caps.contains(Caps::RANDOM_READ),
            pending: None,
        }))
    }

    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        let key = Self::key(p)?;
        let tree = self.tree();
        tree.check_parent(&key, p)?;
        let initial = match tree.nodes.get(&key).map(|n| &n.kind) {
            Some(NodeKind::Dir) => return Err(err(ErrorKind::Conflict, "is a directory", p)),
            Some(_) if o.fail_if_exists => {
                return Err(err(ErrorKind::Conflict, "already exists", p));
            }
            Some(NodeKind::File(d)) if o.append => d.as_ref().clone(),
            Some(_) => Vec::new(),
            None if !o.create => return Err(err(ErrorKind::NotFound, "does not exist", p)),
            None => Vec::new(),
        };
        Ok(Box::new(MemWriter {
            tree: self.tree.clone(),
            key,
            path: p.clone(),
            buf: initial,
            mode: o.mode.map(Mode::bits).unwrap_or(0o644),
            fail_if_exists: o.fail_if_exists,
        }))
    }

    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
        let key = Self::key(p)?;
        let mut tree = self.tree();
        if tree.nodes.contains_key(&key) {
            return Err(err(ErrorKind::Conflict, "already exists", p));
        }
        tree.check_parent(&key, p)?;
        let n = tree.new_node(NodeKind::Dir, mode.unwrap_or(Mode::DEFAULT_DIR).bits());
        tree.nodes.insert(key, n);
        Ok(())
    }

    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
        let key = Self::key(p)?;
        if key == "/" {
            return Err(err(ErrorKind::Permission, "cannot remove the root", p));
        }
        let mut tree = self.tree();
        let is_dir = matches!(tree.get(&key, p)?.kind, NodeKind::Dir);
        match kind {
            RemoveKind::File if is_dir => {
                return Err(err(ErrorKind::Conflict, "is a directory", p));
            }
            RemoveKind::EmptyDir if !is_dir => {
                return Err(err(ErrorKind::Conflict, "not a directory", p));
            }
            RemoveKind::EmptyDir if !tree.children(&key).is_empty() => {
                return Err(err(ErrorKind::Conflict, "directory not empty", p));
            }
            _ => {}
        }
        for k in tree.subtree_keys(&key) {
            tree.nodes.remove(&k);
        }
        Ok(())
    }

    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
        let fk = Self::key(from)?;
        let tk = Self::key(to)?;
        if flags.contains(RenameFlags::NO_REPLACE | RenameFlags::EXCHANGE) {
            return Err(err(
                ErrorKind::Fatal,
                "NO_REPLACE and EXCHANGE together",
                from,
            ));
        }
        let mut tree = self.tree();
        tree.get(&fk, from)?;
        tree.check_parent(&tk, to)?;
        if fk == tk {
            return Ok(());
        }
        if fk == "/" || within(&tk, &fk) {
            return Err(err(
                ErrorKind::Fatal,
                "cannot move a directory into itself",
                from,
            ));
        }
        let from_dir = matches!(tree.nodes[&fk].kind, NodeKind::Dir);
        let dest = tree.nodes.get(&tk).map(|n| matches!(n.kind, NodeKind::Dir));

        if flags.contains(RenameFlags::EXCHANGE) {
            if dest.is_none() {
                return Err(err(
                    ErrorKind::NotFound,
                    "exchange target does not exist",
                    to,
                ));
            }
            if within(&fk, &tk) {
                return Err(err(
                    ErrorKind::Fatal,
                    "cannot exchange with an ancestor",
                    from,
                ));
            }
            let a: Vec<(String, Node)> = tree
                .subtree_keys(&fk)
                .into_iter()
                .map(|k| {
                    let n = tree.nodes.remove(&k).expect("listed");
                    (k, n)
                })
                .collect();
            let b: Vec<(String, Node)> = tree
                .subtree_keys(&tk)
                .into_iter()
                .map(|k| {
                    let n = tree.nodes.remove(&k).expect("listed");
                    (k, n)
                })
                .collect();
            for (k, n) in a {
                tree.nodes.insert(format!("{tk}{}", &k[fk.len()..]), n);
            }
            for (k, n) in b {
                tree.nodes.insert(format!("{fk}{}", &k[tk.len()..]), n);
            }
            return Ok(());
        }

        match dest {
            Some(_) if flags.contains(RenameFlags::NO_REPLACE) => {
                return Err(err(ErrorKind::Conflict, "destination exists", to));
            }
            Some(true) if !from_dir => {
                return Err(err(ErrorKind::Conflict, "destination is a directory", to));
            }
            Some(false) if from_dir => {
                return Err(err(
                    ErrorKind::Conflict,
                    "destination is not a directory",
                    to,
                ));
            }
            Some(true) if !tree.children(&tk).is_empty() => {
                return Err(err(
                    ErrorKind::Conflict,
                    "destination directory not empty",
                    to,
                ));
            }
            Some(_) => {
                tree.nodes.remove(&tk);
            }
            None => {}
        }
        let moved: Vec<(String, Node)> = tree
            .subtree_keys(&fk)
            .into_iter()
            .map(|k| {
                let n = tree.nodes.remove(&k).expect("listed");
                (k, n)
            })
            .collect();
        for (k, n) in moved {
            tree.nodes.insert(format!("{tk}{}", &k[fk.len()..]), n);
        }
        Ok(())
    }

    async fn link(&self, source: &VPath, _dest: &VPath) -> Result<()> {
        Err(err(
            ErrorKind::Fatal,
            "hard links are not supported (Caps::HARDLINK absent)",
            source,
        ))
    }

    async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
        if !self.caps.contains(Caps::SYMLINK) {
            return Err(err(
                ErrorKind::Fatal,
                "symlinks are not supported (Caps::SYMLINK absent)",
                link_path,
            ));
        }
        let key = Self::key(link_path)?;
        let mut tree = self.tree();
        if tree.nodes.contains_key(&key) {
            return Err(err(ErrorKind::Conflict, "already exists", link_path));
        }
        tree.check_parent(&key, link_path)?;
        let n = tree.new_node(NodeKind::Symlink(target.to_string()), 0o777);
        tree.nodes.insert(key, n);
        Ok(())
    }

    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        let key = Self::key(p)?;
        if (!m.set_xattrs.is_empty() || !m.remove_xattrs.is_empty())
            && !self.caps.contains(Caps::XATTR)
        {
            return Err(err(ErrorKind::Fatal, "xattrs are not supported", p));
        }
        let mut tree = self.tree();
        let node = tree
            .nodes
            .get_mut(&key)
            .ok_or_else(|| err(ErrorKind::NotFound, "no such file or directory", p))?;
        if let Some(mode) = m.mode {
            node.mode = mode & 0o7777;
        }
        if let Some(uid) = m.uid {
            node.uid = uid;
        }
        if let Some(gid) = m.gid {
            node.gid = gid;
        }
        for (k, v) in &m.set_xattrs {
            node.xattrs.insert(k.clone(), v.clone());
        }
        for k in &m.remove_xattrs {
            node.xattrs.remove(k);
        }
        if let Some(t) = m.modified {
            node.modified = t;
        }
        if let Some(t) = m.accessed {
            node.accessed = t;
        }
        Ok(())
    }

    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        Err(err(
            ErrorKind::Fatal,
            "watching is not supported (Caps::WATCH absent)",
            p,
        ))
    }

    async fn server_side_copy(
        &self,
        _from: &VPath,
        _to: &VPath,
        _on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        Ok(CopyOutcome::Unsupported)
    }
}

/// A reader over a snapshot of a file's content.
struct MemReader {
    data: Arc<Vec<u8>>,
    pos: u64,
    seekable: bool,
    pending: Option<io::Result<u64>>,
}

impl AsyncRead for MemReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let start = (self.pos as usize).min(self.data.len());
        let n = buf.remaining().min(self.data.len() - start);
        buf.put_slice(&self.data[start..start + n]);
        self.pos += n as u64;
        Poll::Ready(Ok(()))
    }
}

impl AsyncSeek for MemReader {
    fn start_seek(mut self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        let len = self.data.len() as i64;
        let target = match position {
            io::SeekFrom::Start(n) => n as i64,
            io::SeekFrom::End(d) => len + d,
            io::SeekFrom::Current(d) => self.pos as i64 + d,
        };
        let result = if target < 0 {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before start",
            ))
        } else if !self.seekable && target as u64 != self.pos {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "MemFs: this reader is forward-only (Caps::RANDOM_READ absent)",
            ))
        } else {
            self.pos = target as u64;
            Ok(self.pos)
        };
        match result {
            Ok(pos) => {
                self.pending = Some(Ok(pos));
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn poll_complete(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(self.pending.take().unwrap_or(Ok(self.pos)))
    }
}

/// A buffered write, published into the tree on `commit`.
struct MemWriter {
    tree: Arc<Mutex<Tree>>,
    key: String,
    path: VPath,
    buf: Vec<u8>,
    mode: u32,
    fail_if_exists: bool,
}

impl AsyncWrite for MemWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.buf.extend_from_slice(data);
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[async_trait]
impl AsyncWriteCommit for MemWriter {
    async fn commit(self: Box<Self>) -> Result<CommitOutcome> {
        let me = *self;
        let mut tree = me.tree.lock().unwrap_or_else(|p| p.into_inner());
        tree.check_parent(&me.key, &me.path)?;
        match tree.nodes.get(&me.key).map(|n| &n.kind) {
            Some(NodeKind::Dir) => {
                return Err(err(ErrorKind::Conflict, "became a directory", &me.path));
            }
            Some(_) if me.fail_if_exists => {
                return Err(err(ErrorKind::Conflict, "appeared meanwhile", &me.path));
            }
            _ => {}
        }
        let bytes_written = me.buf.len() as u64;
        let n = tree.new_node(NodeKind::File(Arc::new(me.buf)), me.mode);
        tree.nodes.insert(me.key, n);
        Ok(CommitOutcome {
            atomic: true,
            bytes_written,
        })
    }

    async fn abort(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use duet_types::UnixPathBuf;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    use super::*;

    fn vp(s: &str) -> VPath {
        VPath::local(UnixPathBuf::new(s).unwrap())
    }

    #[tokio::test]
    async fn forward_only_reader_refuses_to_seek_back() {
        let fs = MemFs::new().with_caps(Caps::empty());
        fs.put("/a", b"0123456789");
        let mut r = fs.open_read(&vp("/a")).await.unwrap();
        let mut buf = [0u8; 4];
        r.read_exact(&mut buf).await.unwrap();
        assert!(r.seek(io::SeekFrom::Start(0)).await.is_err());
        assert_eq!(r.seek(io::SeekFrom::Current(0)).await.unwrap(), 4);
    }

    #[test]
    fn relative_and_absolute_targets_resolve_lexically() {
        assert_eq!(resolve_target("/a/b/link", "../c"), "/a/c");
        assert_eq!(resolve_target("/a/link", "/x/y"), "/x/y");
        assert_eq!(resolve_target("/link", "t"), "/t");
    }

    #[tokio::test]
    async fn dotdot_is_refused() {
        let fs = MemFs::new();
        let p = VPath::local(UnixPathBuf::new("/a/../b").unwrap());
        assert_eq!(
            fs.stat(&p, false).await.unwrap_err().kind(),
            ErrorKind::Fatal
        );
    }
}
