// SPDX-License-Identifier: MIT
//! The archive index: the directory tree a format's members make, built
//! under [`ArchiveLimits`] from names that went through [`MemberPath`].
//!
//! # Tree policy
//!
//! - **Duplicates.** Two members with the same path: the later one wins
//!   (what `tar x` and `ar x` leave on disk); the earlier is recorded as
//!   [`RejectReason::Shadowed`]. Two directory entries merge.
//! - **File where a directory is needed.** A member `a` and a member
//!   `a/b`: the directory wins, whatever the order, and `a` is recorded as
//!   [`RejectReason::NotADirectory`]. This also defeats the
//!   symlink-then-member trick (`link -> /etc` followed by `link/passwd`):
//!   `link` becomes a plain directory, and nothing is ever written or read
//!   through a link while the tree is built.
//! - **Symbolic links** are kept as text and resolved only inside the
//!   tree, lexically, at lookup: a relative target from the link's
//!   directory, an absolute one from the archive root; `..` above the root
//!   is `NotFound`, never a path outside. At most 40 links per lookup.
//! - **Case collisions** (`README` beside `readme`) are distinct names on
//!   Linux and are kept; [`ArchiveIndex::case_collisions`] lists them so
//!   extraction to a case-insensitive destination can warn. Extraction
//!   itself goes through the copy engine's conflict handling, so the second
//!   one surfaces as an ordinary "already exists" there.
//! - **Modes** keep the permission bits only (`& 0o777`): setuid, setgid
//!   and sticky bits from an archive are dropped here, so nothing copied
//!   out of one can carry them.
//! - **Size.** Every node created -- members and the implicit parent
//!   directories their paths need -- counts against
//!   [`ArchiveLimits::max_nodes`], and every name stored and every link
//!   target against [`ArchiveLimits::max_name_bytes`], so a small archive
//!   of deep unique paths cannot make a huge tree.
//! - **Lookups** follow at most [`MAX_LINK_HOPS`] links and process at
//!   most [`MAX_LOOKUP_COMPONENTS`] path components, so a chain of long
//!   link targets cannot make one lookup expensive.
//!
//! # Rules extraction must follow (T-6.1.9)
//!
//! The index makes browsing safe; writing members to disk needs more,
//! because the destination filesystem has its own semantics:
//! - **Case-insensitive destinations.** Refuse the extraction plan when
//!   [`ArchiveIndex::case_collisions`] is non-empty and the destination is
//!   case-insensitive (casefolded ext4 directories, CIFS, exFAT, vfat):
//!   `D -> /home/u/.ssh` (a link) beside `d/authorized_keys` would write
//!   through the link there.
//! - **Never follow links in the destination.** Open every destination
//!   parent without following symlinks (`O_NOFOLLOW` per component, or
//!   `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`), relative to
//!   the extraction root's descriptor.
//! - **Links from the archive.** Recreate a link only if its target,
//!   resolved from the link's place under the extraction root, stays inside
//!   the root; otherwise skip it and report it.
//! - **Ownership and modes.** For an archive source, apply the umask to the
//!   (already `& 0o777`) mode and do not copy uid/gid unless the user asks
//!   (`duet-ops` `metadata_to_patch` copies them today).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Mutex;

use duet_types::{EntryKind, ErrorKind, Metadata, Result, Timestamp, UnixPathBuf, VfsError};

use crate::limits::{ArchiveLimits, ratio_exceeded};
use crate::member::{MemberPath, NameOptions, RejectReason, decode_link_target, display_raw};
use crate::solid::budget::{IndexCharge, NoMemory};

/// Links followed in one lookup before it fails (Linux's `MAXSYMLINKS`).
pub const MAX_LINK_HOPS: usize = 40;

/// Path components (including those link targets add) one lookup may
/// process before it fails.
pub const MAX_LOOKUP_COMPONENTS: usize = 4096;

/// How many rejected members are kept by name; the rest are only counted.
pub const MAX_REJECTED_KEPT: usize = 1000;

/// What a format knows of a member beyond its name and kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemberMeta {
    pub modified: Option<Timestamp>,
    /// Permission bits (only `& 0o777` is kept).
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

/// What a member is, as the format read it.
#[derive(Debug, Clone)]
pub enum RawKind<L> {
    /// A regular file: `size` uncompressed bytes, `compressed` stored bytes
    /// when the format compresses (for the ratio check), and the format's
    /// own locator for reading it back.
    File {
        size: u64,
        compressed: Option<u64>,
        data: L,
    },
    Dir,
    /// A symbolic link, target as raw bytes.
    Symlink {
        target: Vec<u8>,
    },
    /// A FIFO, device or socket: listed, never readable.
    Special(EntryKind),
}

/// One member as a format hands it to the [`IndexBuilder`].
#[derive(Debug, Clone)]
pub struct RawMember<'a, L> {
    pub name: &'a [u8],
    pub kind: RawKind<L>,
    pub meta: MemberMeta,
}

/// A member left out of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    /// The raw name, printable (see [`display_raw`]).
    pub name: String,
    pub reason: RejectReason,
}

#[derive(Debug, Clone)]
pub(crate) enum NodeKind<L> {
    Dir { children: BTreeMap<Box<str>, u32> },
    File { size: u64, data: L },
    Symlink { target: Box<str> },
    Special(EntryKind),
}

#[derive(Debug, Clone)]
pub(crate) struct Node<L> {
    parent: u32,
    kind: NodeKind<L>,
    meta: MemberMeta,
}

/// An archive's parsed table of contents: the tree, what was rejected, and
/// totals. Plain data, so the mount table may cache it across teardown.
#[derive(Debug)]
pub struct ArchiveIndex<L> {
    nodes: Vec<Node<L>>,
    /// Every link's resolution, computed once in `IndexBuilder::finish`:
    /// following a link is a map lookup, however long its chain.
    links: HashMap<NodeId, Resolved>,
    rejected: Vec<Rejected>,
    rejected_total: u64,
    members: u64,
    total_size: u64,
    /// See [`IndexBuilder::mark_confidential`].
    confidential: bool,
    /// See [`IndexBuilder::enter_folder`].
    folders_are_roots: bool,
    /// The container file this index was built from (`container.rs`).
    container: Option<crate::container::ContainerIdentity>,
    /// Bytes it holds, once measured.
    bytes: u64,
    /// The program's memory it was charged while it was read, until its
    /// mount takes that over.
    charge: Mutex<Option<IndexCharge>>,
    /// See [`IndexBuilder::for_background`].
    background: bool,
}

/// A node of an [`ArchiveIndex`].
pub type NodeId = u32;

/// What one link resolves to, and how many links that took (itself
/// included), so a lookup through it still counts towards
/// [`MAX_LINK_HOPS`].
#[derive(Debug, Clone, Copy)]
struct Resolved {
    target: Result<NodeId, LookupError>,
    hops: usize,
}

/// A path walk in progress (see `ArchiveIndex::step`). It reads its
/// components lazily out of `path` (a lookup's path, or a link's target as
/// the index stores it), so a paused walk costs a few words, not a copy of
/// its target split into strings.
#[derive(Debug)]
struct WalkState<'a> {
    cur: NodeId,
    /// Where `..` ends: the root, or the top-level folder that stands for
    /// it ([`IndexBuilder::enter_folder`]).
    top: NodeId,
    path: &'a str,
    /// Where the next component starts; past `path.len()` when done.
    pos: usize,
    follow_last: bool,
    hops: usize,
    budget: usize,
}

impl<'a> WalkState<'a> {
    /// The next component (as `str::split('/')` would yield it), where it
    /// started, and whether more follow.
    fn next_component(&mut self) -> Option<(&'a str, usize, bool)> {
        if self.pos > self.path.len() {
            return None;
        }
        let start = self.pos;
        let rest = &self.path[start..];
        match rest.find('/') {
            Some(i) => {
                self.pos = start + i + 1;
                Some((&rest[..i], start, true))
            }
            None => {
                self.pos = self.path.len() + 1;
                Some((rest, start, false))
            }
        }
    }
}

enum Step {
    Done(Result<NodeId, LookupError>),
    Need(NodeId),
}

/// The root directory's id.
pub const ROOT: NodeId = 0;

/// Why a lookup failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupError {
    NotFound,
    /// A non-final component is not a directory.
    NotADirectory,
    /// More than [`MAX_LINK_HOPS`] links, or more than
    /// [`MAX_LOOKUP_COMPONENTS`] components to walk.
    Loop,
}

impl LookupError {
    pub fn kind(self) -> ErrorKind {
        match self {
            LookupError::NotFound => ErrorKind::NotFound,
            LookupError::NotADirectory => ErrorKind::Conflict,
            LookupError::Loop => ErrorKind::Fatal,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            LookupError::NotFound => "no such member in the archive",
            LookupError::NotADirectory => "a path component is not a directory in the archive",
            LookupError::Loop => {
                "too many levels of symbolic links (or too long a path) in the archive"
            }
        }
    }
}

/// A file member as [`ArchiveIndex::file`] returns it.
#[derive(Debug, Clone, Copy)]
pub struct FileMember<'a, L> {
    pub id: NodeId,
    pub size: u64,
    pub data: &'a L,
}

impl<L> ArchiveIndex<L> {
    /// Members the format reported, rejected ones and its special members
    /// included.
    pub fn member_count(&self) -> u64 {
        self.members
    }

    /// Sum of the files' declared sizes.
    pub fn total_size(&self) -> u64 {
        self.total_size
    }

    /// Nodes in the tree, the root included.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// The first [`MAX_REJECTED_KEPT`] rejected members.
    pub fn rejected(&self) -> &[Rejected] {
        &self.rejected
    }

    /// How many members were rejected in all.
    pub fn rejected_total(&self) -> u64 {
        self.rejected_total
    }

    /// Roughly the memory the index takes, short of what its locators point
    /// to ([`crate::ArchiveFormat::locator_bytes`]). Walks all of it.
    pub fn heap_bytes(&self) -> u64 {
        /// What the allocator hands out for `n` bytes (glibc: 8 of its own,
        /// in steps of 16, at least 32).
        fn alloc(n: usize) -> usize {
            if n == 0 {
                0
            } else {
                (n + 8).next_multiple_of(16).max(32)
            }
        }
        // A `BTreeMap` node has room for 11 entries; filled in order, as an
        // archive's names mostly come, each is left with 6 of them.
        const FILL: usize = 6;
        let leaf = alloc(11 * (size_of::<Box<str>>() + size_of::<NodeId>()) + 16);
        let inner = leaf + 12 * size_of::<usize>();
        let nodes: usize = self
            .nodes
            .iter()
            .map(|n| match &n.kind {
                NodeKind::Dir { children } if children.is_empty() => 0,
                NodeKind::Dir { children } => {
                    let leaves = children.len().div_ceil(FILL);
                    let names: usize = children.keys().map(|name| alloc(name.len())).sum();
                    leaves * leaf + (leaves / FILL) * inner + names
                }
                NodeKind::Symlink { target } => alloc(target.len()),
                NodeKind::File { .. } | NodeKind::Special(_) => 0,
            })
            .sum();
        let rejected: usize = self.rejected.iter().map(|r| alloc(r.name.capacity())).sum();
        let total = size_of::<Self>()
            + self.nodes.capacity() * size_of::<Node<L>>()
            + nodes
            + self.links.capacity() * 8 / 7 * (size_of::<(NodeId, Resolved)>() + 1)
            + self.rejected.capacity() * size_of::<Rejected>()
            + rejected;
        total as u64
    }

    /// The container this index was read from, if it was identified
    /// (member reads check it is still the same file).
    pub fn container(&self) -> Option<crate::container::ContainerIdentity> {
        self.container
    }

    pub(crate) fn set_container(&mut self, id: Option<crate::container::ContainerIdentity>) {
        self.container = id;
    }

    /// Bytes it holds in all, once [`Self::measured`].
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Notes what it holds beyond [`Self::heap_bytes`], and corrects its
    /// charge from an estimate to that.
    pub(crate) fn measured(&mut self, locators: u64) -> Result<()> {
        self.bytes = self.heap_bytes() + locators;
        let charge = self.charge.get_mut().unwrap_or_else(|e| e.into_inner());
        match charge {
            Some(c) => c.set(self.bytes).map_err(no_memory),
            None => Ok(()),
        }
    }

    /// The charge of a mount of this index: the one it was read with, or a
    /// new one for an index from the mount table's cache. (There it is not
    /// charged: the cache has a limit of its own.)
    pub(crate) fn mount_charge(&self) -> Result<IndexCharge> {
        let read = self.charge.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(c) = read {
            return Ok(c);
        }
        let mut c = IndexCharge::for_mount(self.background);
        c.set(self.bytes).map_err(no_memory)?;
        Ok(c)
    }

    pub(crate) fn node(&self, id: NodeId) -> &Node<L> {
        &self.nodes[id as usize]
    }

    /// The kind of node `id`.
    pub fn kind(&self, id: NodeId) -> EntryKind {
        match &self.node(id).kind {
            NodeKind::Dir { .. } => EntryKind::Directory,
            NodeKind::File { .. } => EntryKind::File,
            NodeKind::Symlink { .. } => EntryKind::Symlink,
            NodeKind::Special(k) => *k,
        }
    }

    /// `id`'s file data, if it is a regular file.
    pub fn file(&self, id: NodeId) -> Option<FileMember<'_, L>> {
        match &self.node(id).kind {
            NodeKind::File { size, data } => Some(FileMember {
                id,
                size: *size,
                data,
            }),
            _ => None,
        }
    }

    /// `id`'s children in name order, or `None` if it is not a directory.
    pub fn children(&self, id: NodeId) -> Option<impl Iterator<Item = (&str, NodeId)> + '_> {
        match &self.node(id).kind {
            NodeKind::Dir { children } => Some(children.iter().map(|(n, &c)| (&**n, c))),
            _ => None,
        }
    }

    /// Whether the names were encrypted
    /// ([`IndexBuilder::mark_confidential`]).
    pub fn is_confidential(&self) -> bool {
        self.confidential
    }

    /// Metadata of node `id` itself (a link is not followed).
    pub fn metadata(&self, id: NodeId) -> Metadata {
        let node = self.node(id);
        let mut m = Metadata::minimal(self.kind(id));
        m.modified = node.meta.modified;
        m.mode = node.meta.mode.map(|b| b & 0o777);
        m.uid = node.meta.uid;
        m.gid = node.meta.gid;
        match &node.kind {
            NodeKind::File { size, .. } => m.size = *size,
            NodeKind::Symlink { target } => {
                m.size = target.len() as u64;
                m.symlink_target = Some(target.to_string());
            }
            NodeKind::Dir { .. } | NodeKind::Special(_) => {}
        }
        m
    }

    /// Resolves `path` (absolute within the archive) to a node, following
    /// links in directory components, and in the last one when
    /// `follow_last`. Links resolve inside the archive only. Every link's
    /// own resolution was computed once by `IndexBuilder::finish`, so
    /// following one is a map lookup.
    pub fn lookup(&self, path: &UnixPathBuf, follow_last: bool) -> Result<NodeId, LookupError> {
        let mut st = WalkState {
            cur: ROOT,
            top: ROOT,
            path: path.as_str(),
            // Past the leading `/`.
            pos: 1,
            follow_last,
            hops: 0,
            budget: MAX_LOOKUP_COMPONENTS,
        };
        match self.step(&mut st, &self.links, &HashSet::new()) {
            Step::Done(r) => r,
            // Unreachable after `finish`: every link is resolved there.
            Step::Need(_) => Err(LookupError::Loop),
        }
    }

    /// What link `id` resolves to (`id` itself if it is not a link).
    pub fn follow_link(&self, id: NodeId) -> Result<NodeId, LookupError> {
        match self.links.get(&id) {
            Some(r) => r.target,
            None if matches!(self.node(id).kind, NodeKind::Symlink { .. }) => {
                Err(LookupError::Loop)
            }
            None => Ok(id),
        }
    }

    /// The directory holding `id` (the root for the root).
    pub fn parent(&self, id: NodeId) -> NodeId {
        self.node(id).parent
    }

    /// Where an absolute target of link `id` starts, and `..` ends.
    fn root_for(&self, id: NodeId) -> NodeId {
        let mut cur = id;
        while self.folders_are_roots && self.node(cur).parent != ROOT {
            cur = self.node(cur).parent;
        }
        // A link in the archive's root is in no folder.
        if cur == id || !self.folders_are_roots {
            ROOT
        } else {
            cur
        }
    }

    /// The walk of link `id`'s own target, from where the link is.
    fn link_walk(&self, id: NodeId) -> WalkState<'_> {
        let target: &str = match &self.node(id).kind {
            NodeKind::Symlink { target } => target,
            _ => unreachable!("link_walk is only called for links"),
        };
        let top = self.root_for(id);
        WalkState {
            top,
            cur: if target.starts_with('/') {
                top
            } else {
                self.node(id).parent
            },
            path: target,
            pos: 0,
            follow_last: true,
            hops: 1,
            budget: MAX_LOOKUP_COMPONENTS,
        }
    }

    /// Advances a walk until it ends or meets a link whose resolution is
    /// not known yet (`Need`; the walk can be resumed once it is).
    fn step(
        &self,
        st: &mut WalkState<'_>,
        known: &HashMap<NodeId, Resolved>,
        in_progress: &HashSet<NodeId>,
    ) -> Step {
        while let Some((c, start, more)) = st.next_component() {
            let Some(left) = st.budget.checked_sub(1) else {
                return Step::Done(Err(LookupError::Loop));
            };
            st.budget = left;
            if c.is_empty() || c == "." {
                continue;
            }
            if c == ".." {
                if st.cur == st.top && st.top != ROOT {
                    // As at `/` of the system it was packed for.
                    continue;
                }
                if st.cur == ROOT {
                    return Step::Done(Err(LookupError::NotFound));
                }
                st.cur = self.node(st.cur).parent;
                continue;
            }
            let NodeKind::Dir { children } = &self.node(st.cur).kind else {
                return Step::Done(Err(LookupError::NotADirectory));
            };
            let Some(&child) = children.get(c) else {
                return Step::Done(Err(LookupError::NotFound));
            };
            let is_link = matches!(self.node(child).kind, NodeKind::Symlink { .. });
            if !(is_link && (st.follow_last || more)) {
                st.cur = child;
                continue;
            }
            match known.get(&child) {
                Some(r) => {
                    st.hops += r.hops;
                    if st.hops > MAX_LINK_HOPS {
                        return Step::Done(Err(LookupError::Loop));
                    }
                    match r.target {
                        Ok(t) => st.cur = t,
                        Err(e) => return Step::Done(Err(e)),
                    }
                }
                // A cycle back to a link still being resolved.
                None if in_progress.contains(&child) => {
                    return Step::Done(Err(LookupError::Loop));
                }
                None => {
                    // Resume at this component once `child` is resolved.
                    st.pos = start;
                    st.budget += 1;
                    return Step::Need(child);
                }
            }
        }
        Step::Done(Ok(st.cur))
    }

    /// Resolves every link, each exactly once: a walk that meets an
    /// unresolved link is suspended until that one is done, so the total
    /// work is the links' target components, which `max_name_bytes` bounds.
    fn resolve_links(&self) -> HashMap<NodeId, Resolved> {
        let mut known: HashMap<NodeId, Resolved> = HashMap::new();
        let mut in_progress: HashSet<NodeId> = HashSet::new();
        for (i, node) in self.nodes.iter().enumerate() {
            if !matches!(node.kind, NodeKind::Symlink { .. }) {
                continue;
            }
            let Ok(id) = NodeId::try_from(i) else {
                continue;
            };
            if known.contains_key(&id) {
                continue;
            }
            in_progress.insert(id);
            let mut stack = VecDeque::from([(id, self.link_walk(id))]);
            while let Some((link, st)) = stack.back_mut() {
                match self.step(st, &known, &in_progress) {
                    Step::Done(target) => {
                        let (link, hops) = (*link, st.hops);
                        known.insert(link, Resolved { target, hops });
                        in_progress.remove(&link);
                        stack.pop_back();
                    }
                    Step::Need(next) => {
                        if stack.len() > MAX_LINK_HOPS {
                            // The bottom link's resolution goes through
                            // every link above it and `next`: more than
                            // MAX_LINK_HOPS links, so it is a loop. Settling
                            // it keeps the stack at most MAX_LINK_HOPS + 1
                            // deep, however long the chain.
                            if let Some((bottom, _)) = stack.pop_front() {
                                known.insert(
                                    bottom,
                                    Resolved {
                                        target: Err(LookupError::Loop),
                                        hops: MAX_LINK_HOPS + 1,
                                    },
                                );
                                in_progress.remove(&bottom);
                            }
                        }
                        in_progress.insert(next);
                        stack.push_back((next, self.link_walk(next)));
                    }
                }
            }
        }
        known
    }

    /// Pairs of names in one directory that differ only in case, at most
    /// `limit` of them.
    pub fn case_collisions(&self, limit: usize) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (id, node) in self.nodes.iter().enumerate() {
            let NodeKind::Dir { children } = &node.kind else {
                continue;
            };
            let mut folded: BTreeMap<String, &str> = BTreeMap::new();
            for name in children.keys() {
                if let Some(first) = folded.insert(name.to_lowercase(), name) {
                    // `nodes.len()` never exceeds `NodeId::MAX` (checked when
                    // nodes are created).
                    let dir = NodeId::try_from(id).unwrap_or(ROOT);
                    out.push((self.path_of(dir, first), self.path_of(dir, name)));
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }

    fn path_of(&self, dir: NodeId, name: &str) -> String {
        let mut parts = vec![name.to_string()];
        let mut cur = dir;
        while cur != ROOT {
            let parent = self.node(cur).parent;
            if let NodeKind::Dir { children } = &self.node(parent).kind
                && let Some((n, _)) = children.iter().find(|&(_, &c)| c == cur)
            {
                parts.push(n.to_string());
            }
            cur = parent;
        }
        parts.reverse();
        parts.join("/")
    }
}

fn no_memory(e: NoMemory) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Memory, e.to_string()))
}

fn limit(msg: String) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Fatal, msg))
}

/// Builds an [`ArchiveIndex`] from a format's members, enforcing the
/// sanitiser and the limits as it goes.
#[derive(Debug)]
pub struct IndexBuilder<L> {
    limits: ArchiveLimits,
    names: NameOptions,
    container_size: u64,
    index: ArchiveIndex<L>,
    name_bytes: u64,
    /// The program's memory it has taken: for what the format parses
    /// ([`Self::hold`]) and, by estimate, for the nodes.
    charge: IndexCharge,
    held: u64,
    grown: u64,
    /// See [`Self::enter_folder`].
    folder: Option<(Box<str>, NodeId)>,
}

/// Memory is charged in steps of this many bytes.
pub(crate) const CHARGE_STEP: u64 = 1 << 20;

impl<L> IndexBuilder<L> {
    /// A builder for an archive of `container_size` bytes whose names are
    /// spelled as `names` says.
    pub fn new(limits: ArchiveLimits, names: NameOptions, container_size: u64) -> Self {
        IndexBuilder {
            limits,
            names,
            container_size,
            index: ArchiveIndex {
                nodes: vec![Node {
                    parent: ROOT,
                    kind: NodeKind::Dir {
                        children: BTreeMap::new(),
                    },
                    meta: MemberMeta::default(),
                }],
                links: HashMap::new(),
                rejected: Vec::new(),
                rejected_total: 0,
                members: 0,
                total_size: 0,
                confidential: false,
                folders_are_roots: false,
                container: None,
                bytes: 0,
                charge: Mutex::default(),
                background: false,
            },
            name_bytes: 0,
            charge: IndexCharge::default(),
            held: 0,
            grown: 0,
            folder: None,
        }
    }

    /// Takes its memory, and its mounts', from the budget for background
    /// work (`MountOptions::background`). Before anything is added.
    pub(crate) fn for_background(mut self, background: bool) -> Self {
        self.charge = IndexCharge::for_mount(background);
        self.index.background = background;
        self
    }

    pub fn limits(&self) -> &ArchiveLimits {
        &self.limits
    }

    /// The names themselves were encrypted, here or in the archive around
    /// this one: the index and everything it leads to is confidential,
    /// whether a member's data is encrypted or not. Before anything is
    /// added: what is refused is logged.
    pub fn mark_confidential(&mut self) {
        self.index.confidential = true;
    }

    pub fn name_options(&self) -> &NameOptions {
        &self.names
    }

    /// Members counted so far.
    pub fn member_count(&self) -> u64 {
        self.index.members
    }

    /// The names in the root so far.
    pub(crate) fn top_names(&self) -> impl Iterator<Item = &str> {
        let children = self.index.children(ROOT);
        children.into_iter().flatten().map(|(name, _)| name)
    }

    /// Nodes created so far, the root included.
    pub fn node_count(&self) -> usize {
        self.index.nodes.len()
    }

    /// Charges `bytes` the format needs while it parses, or keeps in its
    /// locators, to the memory all open archives share; call it before
    /// allocating them. Replaces what an earlier call charged.
    pub fn hold(&mut self, bytes: u64) -> Result<()> {
        self.held = bytes;
        self.settle()
    }

    /// Adds to what [`Self::hold`] charged; settled in steps of
    /// [`CHARGE_STEP`].
    pub(crate) fn hold_more(&mut self, bytes: u64) -> Result<()> {
        self.held = self.held.saturating_add(bytes);
        self.settle_if_due()
    }

    /// Takes back some of it, once it is freed.
    pub(crate) fn hold_less(&mut self, bytes: u64) {
        self.held = self.held.saturating_sub(bytes);
    }

    fn settle_if_due(&mut self) -> Result<()> {
        if self.held.saturating_add(self.grown) >= self.charge.bytes() + CHARGE_STEP {
            self.settle()?;
        }
        Ok(())
    }

    /// What [`Self::hold`] and [`Self::hold_more`] charge now.
    #[doc(hidden)]
    pub fn held(&self) -> u64 {
        self.held
    }

    fn settle(&mut self) -> Result<()> {
        let all = self.held.saturating_add(self.grown);
        self.charge.set(all).map_err(no_memory)
    }

    /// Counts a node's memory, more or less: it is measured in the end.
    fn grow(&mut self, text: usize) -> Result<()> {
        // The node, in a vector that doubles; its map entry; its text.
        let node = size_of::<Node<L>>() * 3 / 2 + 64 + text;
        self.grown += node as u64;
        self.settle_if_due()
    }

    /// Charges `bytes` of stored text (a name, a link target) against
    /// `max_name_bytes`.
    fn charge_name(&mut self, bytes: usize) -> Result<()> {
        self.name_bytes = self.name_bytes.saturating_add(bytes as u64);
        if self.name_bytes > self.limits.max_name_bytes {
            return Err(limit(format!(
                "the archive's names and link targets exceed {} bytes \
                 (archive limit max_name_bytes)",
                self.limits.max_name_bytes
            )));
        }
        Ok(())
    }

    /// Appends a node named `name` under `parent`, counting it against
    /// `max_nodes` and its name (and link target) against
    /// `max_name_bytes`.
    fn push_node(
        &mut self,
        parent: NodeId,
        name: &str,
        kind: NodeKind<L>,
        meta: MemberMeta,
    ) -> Result<NodeId> {
        let max = self.limits.max_nodes.min(u64::from(NodeId::MAX));
        if self.index.nodes.len() as u64 >= max {
            return Err(limit(format!(
                "the archive's paths make more than {} files and directories \
                 (archive limit max_nodes)",
                self.limits.max_nodes
            )));
        }
        self.charge_name(name.len())?;
        self.grow(match &kind {
            NodeKind::Symlink { target } => name.len() + target.len(),
            _ => name.len(),
        })?;
        if let NodeKind::Symlink { target } = &kind {
            self.charge_name(target.len())?;
        }
        let id = NodeId::try_from(self.index.nodes.len()).map_err(|_| {
            limit("the archive has more nodes than an index can address".to_string())
        })?;
        if let NodeKind::File { size, .. } = kind {
            self.index.total_size = self.index.total_size.saturating_add(size);
        }
        self.index.nodes.push(Node { parent, kind, meta });
        if let NodeKind::Dir { children } = &mut self.index.nodes[parent as usize].kind {
            children.insert(name.into(), id);
        }
        Ok(id)
    }

    /// Puts the members added from now on into the top-level folder `name`
    /// (`data` of a `.deb`), each name sanitised on its own first. The
    /// folder stands for the root those members were packed from: its own
    /// entry (`./`) describes it, and no link leads out of it: absolute
    /// ones start there, and `..` ends there.
    pub fn enter_folder(&mut self, name: &str) -> Result<()> {
        let id = self.ensure_dir(ROOT, name, || name.to_owned())?;
        self.index.folders_are_roots = true;
        self.folder = Some((name.into(), id));
        Ok(())
    }

    /// Every file member's locator, mutably: for formats that learn a
    /// member's bounds only once the whole directory is read (zip: where
    /// the next member's local header starts).
    pub fn for_each_locator_mut(&mut self, mut f: impl FnMut(&mut L)) {
        for node in &mut self.index.nodes {
            if let NodeKind::File { data, .. } = &mut node.kind {
                f(data);
            }
        }
    }

    /// Counts one member against `max_members`. [`Self::add`] and
    /// [`Self::reject`] call it; a format calls it directly for members
    /// it skips (an `ar` symbol table), so a flood of those is bounded too.
    pub fn count_member(&mut self) -> Result<()> {
        self.index.members += 1;
        if self.index.members > self.limits.max_members {
            return Err(self.limits.over_members());
        }
        Ok(())
    }

    /// Records a member the format itself refuses (a name that cannot be
    /// read), after counting it.
    pub fn reject(&mut self, raw_name: &[u8], reason: RejectReason) -> Result<()> {
        self.count_member()?;
        self.record_rejected(raw_name, reason);
        Ok(())
    }

    fn record_rejected(&mut self, raw_name: &[u8], reason: RejectReason) {
        self.record_rejected_display(display_raw(raw_name), reason);
    }

    /// `name` for the log: quoted, as a line break in it would forge a line,
    /// and not at all if it was encrypted, as the log would keep it in the
    /// clear.
    fn for_the_log(&self, name: &str) -> String {
        match self.index.confidential {
            true => "(encrypted name)".to_string(),
            false => format!("{name:?}"),
        }
    }

    fn record_rejected_display(&mut self, name: String, reason: RejectReason) {
        let member = self.for_the_log(&name);
        tracing::debug!(%member, %reason, "archive member rejected");
        self.index.rejected_total += 1;
        if self.index.rejected.len() < MAX_REJECTED_KEPT {
            self.index.rejected.push(Rejected { name, reason });
        }
    }

    /// Adds one member. A hostile or conflicting name is recorded as
    /// rejected and is not an error; a limit breach is (`Fatal`), and ends
    /// the open.
    pub fn add(&mut self, m: RawMember<'_, L>) -> Result<()> {
        self.count_member()?;
        let path = match MemberPath::parse(m.name, &self.names, &self.limits) {
            Ok(p) => match &self.folder {
                Some((folder, _)) => p.below(folder),
                None => p,
            },
            // The root's own entry (`tar -c .`): it is there already.
            Err(RejectReason::Empty) if is_root_dir(&m) => {
                if let Some((_, id)) = self.folder {
                    self.index.nodes[id as usize].meta = m.meta;
                }
                return Ok(());
            }
            Err(reason) => {
                self.record_rejected(m.name, reason);
                return Ok(());
            }
        };
        // `name/` that is not a directory: the trailing slash says it must
        // be one. Treat it as a directory, as tar does.
        let raw_kind = match m.kind {
            RawKind::File { .. } | RawKind::Special(_) if path.is_dir_hint() => RawKind::Dir,
            k => k,
        };
        let kind = match raw_kind {
            RawKind::File {
                size,
                compressed,
                data,
            } => {
                if let Some(c) = compressed
                    && ratio_exceeded(&self.limits, size, c)
                {
                    let member = self.for_the_log(&path.to_string());
                    tracing::warn!("member {member} would expand from {c} to {size} bytes");
                    return Err(self.limits.over_ratio());
                }
                NodeKind::File { size, data }
            }
            RawKind::Dir => NodeKind::Dir {
                children: BTreeMap::new(),
            },
            RawKind::Symlink { target } => {
                match decode_link_target(&target, self.names.encoding, &self.limits) {
                    Ok(t) => NodeKind::Symlink { target: t.into() },
                    Err(reason) => {
                        self.record_rejected(m.name, reason);
                        return Ok(());
                    }
                }
            }
            RawKind::Special(k) => NodeKind::Special(k),
        };
        self.insert(&path, kind, m.meta)?;
        if self.index.total_size > self.limits.max_total_size {
            return Err(self.limits.over_total_size());
        }
        Ok(())
    }

    fn insert(&mut self, path: &MemberPath, kind: NodeKind<L>, meta: MemberMeta) -> Result<()> {
        let comps = path.components();
        let (last, dirs) = comps.split_last().expect("MemberPath is never empty");
        let mut cur = ROOT;
        for (depth, c) in dirs.iter().enumerate() {
            cur = self.ensure_dir(cur, c, || comps[..=depth].join("/"))?;
        }
        let existing = match &self.index.nodes[cur as usize].kind {
            NodeKind::Dir { children } => children.get(last).copied(),
            _ => unreachable!("ensure_dir returns directories"),
        };
        let is_dir = matches!(kind, NodeKind::Dir { .. });
        match existing {
            None => {
                self.push_node(cur, last, kind, meta)?;
            }
            Some(id) => {
                let was_dir = matches!(self.index.nodes[id as usize].kind, NodeKind::Dir { .. });
                let reason = match (was_dir, is_dir) {
                    // Directory entries merge; the later metadata wins.
                    (true, true) => {
                        self.index.nodes[id as usize].meta = meta;
                        None
                    }
                    // A directory already stands here: the file loses.
                    (true, false) => Some(RejectReason::NotADirectory),
                    // A file or link stood here and a directory arrives;
                    // or the same path twice, where the later one wins.
                    (false, _) => {
                        if let NodeKind::Symlink { target } = &kind {
                            self.charge_name(target.len())?;
                        }
                        let node = &mut self.index.nodes[id as usize];
                        let old = std::mem::replace(&mut node.kind, kind);
                        node.meta = meta;
                        if let NodeKind::Symlink { target } = &old {
                            // The replaced link's target is no longer kept.
                            self.name_bytes = self.name_bytes.saturating_sub(target.len() as u64);
                        }
                        if let NodeKind::File { size, .. } = old {
                            self.index.total_size = self.index.total_size.saturating_sub(size);
                        }
                        if let NodeKind::File { size, .. } = self.index.nodes[id as usize].kind {
                            self.index.total_size = self.index.total_size.saturating_add(size);
                        }
                        Some(if is_dir {
                            RejectReason::NotADirectory
                        } else {
                            RejectReason::Shadowed
                        })
                    }
                };
                if let Some(reason) = reason {
                    self.record_rejected_display(path.to_string(), reason);
                }
            }
        }
        Ok(())
    }

    /// The directory `name` in `parent`, created (implicit) if missing,
    /// replacing a non-directory that stood there.
    fn ensure_dir(
        &mut self,
        parent: NodeId,
        name: &str,
        display: impl Fn() -> String,
    ) -> Result<NodeId> {
        let existing = match &self.index.nodes[parent as usize].kind {
            NodeKind::Dir { children } => children.get(name).copied(),
            _ => unreachable!("parents are directories"),
        };
        match existing {
            Some(id) => {
                let node = &mut self.index.nodes[id as usize];
                if !matches!(node.kind, NodeKind::Dir { .. }) {
                    if let NodeKind::File { size, .. } = node.kind {
                        self.index.total_size = self.index.total_size.saturating_sub(size);
                    }
                    node.kind = NodeKind::Dir {
                        children: BTreeMap::new(),
                    };
                    node.meta = MemberMeta::default();
                    self.record_rejected_display(display(), RejectReason::NotADirectory);
                }
                Ok(id)
            }
            None => self.push_node(
                parent,
                name,
                NodeKind::Dir {
                    children: BTreeMap::new(),
                },
                MemberMeta::default(),
            ),
        }
    }

    /// Finishes the index, checking the archive-wide ratio.
    pub fn finish(mut self) -> Result<ArchiveIndex<L>> {
        // Resolve every link once, so a long chain is walked once, not once
        // per link (or per listing entry) that points into it.
        self.index.links = self.index.resolve_links();
        if ratio_exceeded(&self.limits, self.index.total_size, self.container_size) {
            tracing::warn!(
                "the archive's {} bytes would expand to {} bytes",
                self.container_size,
                self.index.total_size
            );
            return Err(self.limits.over_ratio());
        }
        if self.index.rejected_total > 0 {
            tracing::warn!(
                rejected = self.index.rejected_total,
                "archive members left out of the listing"
            );
        }
        self.index.charge = Mutex::new(Some(self.charge));
        Ok(self.index)
    }
}

/// Whether `m`, whose name has no components, is a directory entry for the
/// root (`.`, `./`). Very old tars mark a directory by the trailing slash
/// alone; a member with data, or without a name, is something else.
fn is_root_dir<L>(m: &RawMember<'_, L>) -> bool {
    match m.kind {
        RawKind::Dir => !m.name.is_empty(),
        RawKind::File { size: 0, .. } => m.name.ends_with(b"/"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builder() -> IndexBuilder<u32> {
        IndexBuilder::new(ArchiveLimits::DEFAULT, NameOptions::UNIX, 1 << 30)
    }

    #[test]
    fn a_lack_of_memory_keeps_its_kind() {
        let e = no_memory(NoMemory("close one".into()));
        assert_eq!((e.kind(), e.message()), (ErrorKind::Memory, "close one"));
    }

    fn file(b: &mut IndexBuilder<u32>, name: &str, data: u32) {
        b.add(RawMember {
            name: name.as_bytes(),
            kind: RawKind::File {
                size: 1,
                compressed: None,
                data,
            },
            meta: MemberMeta::default(),
        })
        .unwrap();
    }

    fn link(b: &mut IndexBuilder<u32>, name: &str, target: &str) {
        b.add(RawMember {
            name: name.as_bytes(),
            kind: RawKind::Symlink {
                target: target.as_bytes().to_vec(),
            },
            meta: MemberMeta::default(),
        })
        .unwrap();
    }

    fn p(s: &str) -> UnixPathBuf {
        UnixPathBuf::new(s).unwrap()
    }

    #[derive(Clone, Default)]
    struct Log(std::sync::Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// What is refused is logged with its name, unless that was encrypted.
    #[test]
    fn no_encrypted_name_is_logged() {
        for confidential in [false, true] {
            let log = Log::default();
            let sink = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)
                .with_writer(move || sink.clone())
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                let mut b = builder();
                if confidential {
                    b.mark_confidential();
                }
                file(&mut b, "../okapi-up", 1);
                b.reject(b"okapi-raw", RejectReason::Shadowed).unwrap();
                let bomb = RawMember {
                    name: b"okapi-bomb",
                    kind: RawKind::File {
                        size: 1 << 50,
                        compressed: Some(1),
                        data: 3,
                    },
                    meta: MemberMeta::default(),
                };
                assert!(b.add(bomb).is_err());
            });
            let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            assert_eq!(log.lines().count(), 3, "{log}");
            for name in ["okapi-up", "okapi-raw", "okapi-bomb"] {
                assert_eq!(log.contains(name), !confidential, "{name}: {log}");
            }
        }
    }

    #[test]
    fn duplicates_keep_the_last_and_record_the_first() {
        let mut b = builder();
        file(&mut b, "a", 1);
        file(&mut b, "./a", 2);
        let idx = b.finish().unwrap();
        let id = idx.lookup(&p("/a"), true).unwrap();
        assert_eq!(*idx.file(id).unwrap().data, 2);
        assert_eq!(idx.rejected()[0].reason, RejectReason::Shadowed);
        assert_eq!(idx.total_size(), 1);
    }

    #[test]
    fn a_directory_wins_over_a_file_in_either_order() {
        for order in [["a", "a/b"], ["a/b", "a"]] {
            let mut b = builder();
            for n in order {
                file(&mut b, n, 0);
            }
            let idx = b.finish().unwrap();
            let a = idx.lookup(&p("/a"), false).unwrap();
            assert_eq!(idx.kind(a), EntryKind::Directory, "{order:?}");
            assert!(idx.lookup(&p("/a/b"), false).is_ok());
            assert_eq!(idx.rejected_total(), 1);
            assert_eq!(idx.rejected()[0].reason, RejectReason::NotADirectory);
        }
    }

    #[test]
    fn a_member_below_a_symlink_replaces_the_link_with_a_directory() {
        let mut b = builder();
        link(&mut b, "link", "/etc");
        file(&mut b, "link/passwd", 7);
        let idx = b.finish().unwrap();
        let l = idx.lookup(&p("/link"), false).unwrap();
        assert_eq!(idx.kind(l), EntryKind::Directory);
        let f = idx.lookup(&p("/link/passwd"), true).unwrap();
        assert_eq!(*idx.file(f).unwrap().data, 7);
    }

    #[test]
    fn links_resolve_inside_the_archive_only() {
        let mut b = builder();
        file(&mut b, "etc/passwd", 1);
        file(&mut b, "d/x", 2);
        link(&mut b, "abs", "/etc/passwd");
        link(&mut b, "rel", "d/x");
        link(&mut b, "d/up", "../etc/passwd");
        link(&mut b, "escape", "../../etc/passwd");
        link(&mut b, "absescape", "/../etc/passwd");
        link(&mut b, "dirlink", "d");
        link(&mut b, "loop1", "loop2");
        link(&mut b, "loop2", "loop1");
        let idx = b.finish().unwrap();
        let data = |s: &str| idx.file(idx.lookup(&p(s), true).unwrap()).map(|f| *f.data);
        assert_eq!(data("/abs"), Some(1));
        assert_eq!(data("/rel"), Some(2));
        assert_eq!(data("/d/up"), Some(1));
        assert_eq!(data("/dirlink/x"), Some(2));
        assert_eq!(idx.lookup(&p("/escape"), true), Err(LookupError::NotFound));
        assert_eq!(
            idx.lookup(&p("/absescape"), true),
            Err(LookupError::NotFound)
        );
        assert_eq!(idx.lookup(&p("/loop1"), true), Err(LookupError::Loop));
        // Not following: the link itself.
        let e = idx.lookup(&p("/escape"), false).unwrap();
        assert_eq!(idx.kind(e), EntryKind::Symlink);
        assert_eq!(
            idx.metadata(e).symlink_target.as_deref(),
            Some("../../etc/passwd")
        );
        // `..` in the looked-up path itself never climbs out either.
        assert_eq!(
            idx.lookup(&p("/../etc/passwd"), true),
            Err(LookupError::NotFound)
        );
        assert_eq!(
            idx.lookup(&p("/etc/passwd/x"), true),
            Err(LookupError::NotADirectory)
        );
    }

    #[test]
    fn hostile_names_are_recorded_not_inserted() {
        let mut b = builder();
        for n in ["../evil", "/etc/passwd", "C:\\x", "a/../../b"] {
            file(&mut b, n, 0);
        }
        file(&mut b, "ok", 0);
        let idx = b.finish().unwrap();
        assert_eq!(idx.rejected_total(), 4);
        assert_eq!(idx.children(ROOT).unwrap().count(), 1);
        assert_eq!(idx.member_count(), 5);
    }

    #[test]
    fn a_directory_member_for_the_root_is_not_rejected() {
        let add = |name: &str, kind: RawKind<u32>| {
            let mut b = builder();
            b.add(RawMember {
                name: name.as_bytes(),
                kind,
                meta: MemberMeta::default(),
            })
            .unwrap();
            let idx = b.finish().unwrap();
            assert_eq!(idx.children(ROOT).unwrap().count(), 0, "{name}");
            assert_eq!(idx.member_count(), 1, "{name}: still a member");
            idx.rejected_total()
        };
        let dir = || RawKind::Dir;
        let file = |size| RawKind::File {
            size,
            compressed: None,
            data: 0,
        };
        for name in [".", "./", "./.", ".//./"] {
            assert_eq!(add(name, dir()), 0, "{name}");
            assert_eq!(add(name, file(1)), 1, "{name} as a file");
            let link = RawKind::Symlink {
                target: b"x".to_vec(),
            };
            assert_eq!(add(name, link), 1, "{name} as a link");
        }
        // Very old tars mark a directory by the slash alone.
        assert_eq!(add("./", file(0)), 0);
        assert_eq!(add(".", file(0)), 1);
        for name in ["", "/", "..", "./..", "../", "/.", "a/..", ".\0"] {
            assert_eq!(add(name, dir()), 1, "{name:?}");
        }
    }

    #[test]
    fn member_count_is_capped() {
        let limits = ArchiveLimits {
            max_members: 3,
            ..ArchiveLimits::DEFAULT
        };
        let mut b = IndexBuilder::<u32>::new(limits, NameOptions::UNIX, 100);
        file(&mut b, "a", 0);
        b.count_member().unwrap();
        b.reject(b"x", RejectReason::Empty).unwrap();
        let err = b.count_member().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Fatal);
        assert!(err.to_string().contains("max_members"), "{err}");
    }

    #[test]
    fn declared_bombs_are_refused() {
        let mut b = builder();
        let err = b
            .add(RawMember {
                name: b"bomb",
                kind: RawKind::File {
                    size: 1 << 40,
                    compressed: Some(1024),
                    data: 0,
                },
                meta: MemberMeta::default(),
            })
            .unwrap_err();
        assert!(err.to_string().contains("max_ratio"), "{err}");

        // Each member plausible, the sum not (overlapping members).
        let limits = ArchiveLimits {
            ratio_floor: 0,
            max_ratio: 10,
            ..ArchiveLimits::DEFAULT
        };
        let mut b = IndexBuilder::<u32>::new(limits, NameOptions::UNIX, 100);
        for i in 0..20 {
            b.add(RawMember {
                name: format!("m{i}").as_bytes(),
                kind: RawKind::File {
                    size: 100,
                    compressed: Some(100),
                    data: 0,
                },
                meta: MemberMeta::default(),
            })
            .unwrap();
        }
        let err = b.finish().unwrap_err();
        assert!(err.to_string().contains("max_ratio"), "{err}");
    }

    #[test]
    fn total_size_and_name_bytes_are_capped() {
        let limits = ArchiveLimits {
            max_total_size: 10,
            max_name_bytes: 5,
            ..ArchiveLimits::DEFAULT
        };
        let mut b = IndexBuilder::<u32>::new(limits, NameOptions::UNIX, 1000);
        let big = RawMember {
            name: b"a",
            kind: RawKind::File {
                size: 11,
                compressed: None,
                data: 0,
            },
            meta: MemberMeta::default(),
        };
        assert!(
            b.add(big)
                .unwrap_err()
                .to_string()
                .contains("max_total_size")
        );
        let mut b = IndexBuilder::<u32>::new(limits, NameOptions::UNIX, 1000);
        file(&mut b, "abc", 0);
        let long = RawMember {
            name: b"defg",
            kind: RawKind::Dir,
            meta: MemberMeta::default(),
        };
        assert!(
            b.add(long)
                .unwrap_err()
                .to_string()
                .contains("max_name_bytes")
        );
    }

    #[test]
    fn modes_lose_setuid_setgid_and_sticky() {
        let mut b = builder();
        b.add(RawMember {
            name: b"suid",
            kind: RawKind::File {
                size: 0,
                compressed: None,
                data: 0,
            },
            meta: MemberMeta {
                mode: Some(0o104755),
                ..Default::default()
            },
        })
        .unwrap();
        let idx = b.finish().unwrap();
        let id = idx.lookup(&p("/suid"), false).unwrap();
        assert_eq!(idx.metadata(id).mode, Some(0o755));
    }

    #[test]
    fn case_collisions_are_kept_and_reported() {
        let mut b = builder();
        file(&mut b, "d/README", 0);
        file(&mut b, "d/readme", 0);
        let idx = b.finish().unwrap();
        assert_eq!(idx.children(1).unwrap().count(), 2);
        assert_eq!(
            idx.case_collisions(10),
            vec![("d/README".to_string(), "d/readme".to_string())]
        );
    }

    #[test]
    fn implicit_directories_count_against_max_nodes() {
        let limits = ArchiveLimits {
            max_nodes: 1000,
            ..ArchiveLimits::DEFAULT
        };
        let mut b = IndexBuilder::<u32>::new(limits, NameOptions::UNIX, 1 << 30);
        // Each member a unique 200-deep path: 201 nodes per member.
        let deep = |i: usize| {
            (0..200)
                .map(|d| format!("{i}_{d}"))
                .collect::<Vec<_>>()
                .join("/")
        };
        for i in 0..4 {
            b.add(RawMember {
                name: deep(i).as_bytes(),
                kind: RawKind::Dir,
                meta: MemberMeta::default(),
            })
            .unwrap();
        }
        assert_eq!(b.node_count(), 801);
        let err = b
            .add(RawMember {
                name: deep(4).as_bytes(),
                kind: RawKind::Dir,
                meta: MemberMeta::default(),
            })
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Fatal);
        assert!(err.to_string().contains("max_nodes"), "{err}");
        assert!(b.node_count() <= 1000);
    }

    #[test]
    fn every_stored_name_and_link_target_is_charged() {
        let limits = ArchiveLimits {
            max_name_bytes: 100,
            ..ArchiveLimits::DEFAULT
        };
        // Implicit directories are charged too: 12 levels of 9 bytes.
        let mut b = IndexBuilder::<u32>::new(limits, NameOptions::UNIX, 1 << 30);
        let name = ["dddddddd0"; 11].join("/") + "/dddddddd0";
        let err = b
            .add(RawMember {
                name: name.as_bytes(),
                kind: RawKind::Dir,
                meta: MemberMeta::default(),
            })
            .unwrap_err();
        assert!(err.to_string().contains("max_name_bytes"), "{err}");
        // Link targets count.
        let mut b = IndexBuilder::<u32>::new(limits, NameOptions::UNIX, 1 << 30);
        let err = b
            .add(RawMember {
                name: b"l",
                kind: RawKind::Symlink {
                    target: vec![b'x'; 100],
                },
                meta: MemberMeta::default(),
            })
            .unwrap_err();
        assert!(err.to_string().contains("max_name_bytes"), "{err}");
    }

    #[test]
    fn a_lookup_has_a_component_budget() {
        let mut b = builder();
        file(&mut b, "f", 1);
        link(&mut b, "short", "././f");
        let idx = b.finish().unwrap();
        assert!(idx.lookup(&p("/short"), true).is_ok());
        // One target longer than the budget fails...
        let mut b = builder();
        file(&mut b, "f", 1);
        // 4096 bytes (the longest target accepted) of `/`: 4097 components.
        link(&mut b, "a", &"/".repeat(4096));
        let idx = b.finish().unwrap();
        assert_eq!(idx.lookup(&p("/a"), true), Err(LookupError::Loop));
        // ...while a chain of shorter ones resolves (each link is walked
        // once, in `finish`).
        let mut b = builder();
        file(&mut b, "f", 1);
        link(&mut b, "a", &("./".repeat(1999) + "f"));
        link(&mut b, "b", &("./".repeat(1999) + "a"));
        link(&mut b, "c", &("./".repeat(1999) + "b"));
        let idx = b.finish().unwrap();
        assert!(idx.lookup(&p("/c"), true).is_ok());
    }

    #[test]
    fn many_links_into_a_long_chain_resolve_in_bounded_time() {
        let mut b = builder();
        file(&mut b, "end", 1);
        // l0 -> l1 -> ... -> l38 -> end, each target ~4 KiB of `./`.
        for i in 0..39 {
            let next = if i == 38 {
                "end".to_string()
            } else {
                format!("l{}", i + 1)
            };
            link(&mut b, &format!("l{i}"), &("./".repeat(2000) + &next));
        }
        // Fan-in: as many links as `max_members` leaves, all into the chain.
        for n in 0..(1_000_000 - 40) {
            link(&mut b, &format!("d/x{n}"), "/l0");
        }
        let started = std::time::Instant::now();
        let idx = b.finish().unwrap();
        let d = idx.lookup(&p("/d"), true).unwrap();
        let ids: Vec<NodeId> = idx.children(d).unwrap().map(|(_, id)| id).collect();
        for id in ids {
            let t = idx.follow_link(id).unwrap();
            assert_eq!(idx.kind(t), EntryKind::File);
        }
        let took = started.elapsed();
        // Unmemoised, this is ~7.8 billion component steps (minutes).
        assert!(took.as_secs() < 30, "took {took:?}");
        // 40 hops: one more link in front is a loop.
        assert!(idx.lookup(&p("/l0"), true).is_ok());
    }

    #[test]
    fn what_a_format_keeps_is_charged_as_it_grows() {
        let mut b = builder();
        b.hold_more(1000).unwrap();
        assert_eq!(b.charge.bytes(), 0);
        b.hold_more(CHARGE_STEP).unwrap();
        assert_eq!(b.charge.bytes(), CHARGE_STEP + 1000);
        b.hold_less(CHARGE_STEP);
        b.hold_more(CHARGE_STEP * 2).unwrap();
        assert_eq!(b.charge.bytes(), CHARGE_STEP * 2 + 1000);
        // More than there is beside another large one.
        let mut other = builder();
        other.hold_more(70 << 20).unwrap();
        let e = b.hold_more(900 << 20).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Memory);

        // What is remembered for hard links, before it is.
        let mut b = builder();
        let mut links = crate::links::Links::new(NameOptions::UNIX, ArchiveLimits::DEFAULT);
        for i in 0..100_000 {
            links
                .remember(format!("{i}").as_bytes(), [0u8; 40], &mut b)
                .unwrap();
        }
        let charged = b.charge.bytes();
        assert!((6 << 20..30 << 20).contains(&charged), "{charged}");
    }

    #[test]
    fn an_index_is_charged_until_its_mount_is_gone() {
        let mut b = builder();
        b.hold(3 << 20).unwrap();
        for i in 0..30_000 {
            file(&mut b, &format!("dir{}/{i}", i % 100), 1);
        }
        let estimate = b.charge.bytes() - b.held;
        let mut idx = b.finish().unwrap();
        idx.measured(1000).unwrap();
        assert_eq!(idx.bytes(), idx.heap_bytes() + 1000);
        // Near enough while it is being read.
        let n = idx.heap_bytes();
        assert!(estimate > n / 2 && estimate < n * 2, "{estimate} for {n}");
        assert_eq!(idx.mount_charge().unwrap().bytes(), idx.bytes());
        // From the mount table's cache: charged anew.
        assert!(idx.charge.lock().unwrap().is_none());
        assert_eq!(idx.mount_charge().unwrap().bytes(), idx.bytes());
    }

    #[test]
    fn link_resolution_semantics_table() {
        let mut b = builder();
        file(&mut b, "top.txt", 1);
        file(&mut b, "a/b/c.txt", 2);
        file(&mut b, "x/y.txt", 3);
        link(&mut b, "a/b/to_x", "../../x");
        link(&mut b, "to_dir", "a/b");
        link(&mut b, "to_root", "/");
        link(&mut b, "rel_root", ".");
        link(&mut b, "d/cyc", "../d/cyc2");
        link(&mut b, "d/cyc2", "cyc");
        link(&mut b, "loopdir", "loopdir/x");
        link(&mut b, "ab_cycle", "ba_cycle/z");
        link(&mut b, "ba_cycle", "ab_cycle");
        // 40 hops resolve, 41 do not: h1 -> ... -> h40 -> top.txt.
        for i in 1..=40 {
            let t = if i == 40 {
                "top.txt".to_string()
            } else {
                format!("h{}", i + 1)
            };
            link(&mut b, &format!("h{i}"), &t);
        }
        link(&mut b, "h0", "h1");
        let idx = b.finish().unwrap();
        let get = |s: &str| {
            idx.lookup(&p(s), true)
                .map(|id| (idx.kind(id), idx.file(id).map(|f| *f.data)))
        };
        use EntryKind::*;
        type Want = Result<(EntryKind, Option<u32>), LookupError>;
        let table: &[(&str, Want)] = &[
            // `..` through a link to a directory climbs from the target.
            ("/to_dir/..", Ok((Directory, None))),
            ("/to_dir/../b/c.txt", Ok((File, Some(2)))),
            ("/to_dir/to_x/y.txt", Ok((File, Some(3)))),
            ("/a/b/to_x/../top.txt", Ok((File, Some(1)))),
            // A link to the root, then `..`: above the root is NotFound.
            ("/to_root/top.txt", Ok((File, Some(1)))),
            ("/to_root/..", Err(LookupError::NotFound)),
            ("/rel_root/a/b/c.txt", Ok((File, Some(2)))),
            ("/..", Err(LookupError::NotFound)),
            ("/a/../../top.txt", Err(LookupError::NotFound)),
            // Cycles, directly and through a directory component.
            ("/d/cyc", Err(LookupError::Loop)),
            ("/loopdir", Err(LookupError::Loop)),
            ("/ab_cycle", Err(LookupError::Loop)),
            ("/ba_cycle", Err(LookupError::Loop)),
            // The 40/41-hop boundary.
            ("/h1", Ok((File, Some(1)))),
            ("/h0", Err(LookupError::Loop)),
            // A non-directory in the middle.
            ("/top.txt/x", Err(LookupError::NotADirectory)),
        ];
        for (path, want) in table {
            assert_eq!(&get(path), want, "{path}");
        }
        // Not following the last component returns the link itself.
        let l = idx.lookup(&p("/h0"), false).unwrap();
        assert_eq!(idx.kind(l), Symlink);
    }

    /// Safety-audit guard (T-6.1.2 final round): a chain longer than
    /// `MAX_LINK_HOPS`, inserted bottom-first (the link next to the file
    /// first) and top-first, so the resolver meets it from both ends.
    /// `qk` is `60 - k` hops from the file: q20 is exactly 40.
    #[test]
    fn a_long_chain_resolves_up_to_forty_hops_in_either_insertion_order() {
        for bottom_first in [true, false] {
            let mut b = builder();
            file(&mut b, "file", 9);
            let order: Vec<usize> = if bottom_first {
                (0..60).rev().collect()
            } else {
                (0..60).collect()
            };
            for k in order {
                let target = if k == 59 {
                    "file".to_string()
                } else {
                    format!("q{:02}", k + 1)
                };
                link(&mut b, &format!("q{k:02}"), &target);
            }
            let idx = b.finish().unwrap();
            for k in 0..60 {
                let got = idx.lookup(&p(&format!("/q{k:02}")), true);
                if k >= 20 {
                    let id = got.unwrap_or_else(|e| panic!("q{k:02} ({bottom_first}): {e:?}"));
                    assert_eq!(idx.file(id).map(|f| *f.data), Some(9));
                } else {
                    assert_eq!(got, Err(LookupError::Loop), "q{k:02} ({bottom_first})");
                }
            }
            assert_eq!(
                idx.follow_link(idx.lookup(&p("/q19"), false).unwrap()),
                Err(LookupError::Loop)
            );
        }
    }

    /// Safety-audit guard: two chains in series, `s00 -> … -> s20 -> r00 ->
    /// … -> r19 -> dir`. `s01` is 40 hops from `dir` and resolves (also as
    /// a directory component); `s00` is 41 and is a loop.
    #[test]
    fn two_chains_in_series_count_their_hops_together() {
        for r_first in [true, false] {
            let mut b = builder();
            file(&mut b, "dir/f", 5);
            let r_chain = |b: &mut IndexBuilder<u32>| {
                for k in 0..20 {
                    let t = if k == 19 {
                        "dir".to_string()
                    } else {
                        format!("r{:02}", k + 1)
                    };
                    link(b, &format!("r{k:02}"), &t);
                }
            };
            let s_chain = |b: &mut IndexBuilder<u32>| {
                for k in 0..=20 {
                    let t = if k == 20 {
                        "r00".to_string()
                    } else {
                        format!("s{:02}", k + 1)
                    };
                    link(b, &format!("s{k:02}"), &t);
                }
            };
            if r_first {
                r_chain(&mut b);
                s_chain(&mut b);
            } else {
                s_chain(&mut b);
                r_chain(&mut b);
            }
            let idx = b.finish().unwrap();
            let s01 = idx.lookup(&p("/s01"), true).unwrap();
            assert_eq!(idx.kind(s01), EntryKind::Directory, "{r_first}");
            let f = idx.lookup(&p("/s01/f"), true).unwrap();
            assert_eq!(idx.file(f).map(|f| *f.data), Some(5));
            assert_eq!(
                idx.lookup(&p("/s00"), true),
                Err(LookupError::Loop),
                "{r_first}"
            );
            assert_eq!(
                idx.lookup(&p("/s00/f"), true),
                Err(LookupError::Loop),
                "{r_first}"
            );
            assert!(idx.lookup(&p("/r00/f"), true).is_ok());
        }
    }

    fn hwm_kib() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        status
            .lines()
            .find_map(|l| l.strip_prefix("VmHWM:"))
            .and_then(|v| v.trim().trim_end_matches(" kB").trim().parse().ok())
            .unwrap()
    }

    /// A chain of links whose 4096-byte targets are padded with `/`
    /// (`L0 -> "L1////…"`), as long as `max_name_bytes` allows. Paused
    /// walks used to hold each target split into strings and the stack
    /// grew to the whole chain (6.5 GB at the default limit).
    #[test]
    fn a_long_chain_of_padded_links_resolves_in_bounded_memory() {
        let limits = ArchiveLimits {
            max_name_bytes: 64 * 1024 * 1024,
            ..ArchiveLimits::DEFAULT
        };
        let mut b = IndexBuilder::<u64>::new(limits, NameOptions::UNIX, 1 << 20);
        let mut n = 0u64;
        loop {
            let mut t = format!("L{}", n + 1);
            while t.len() < 4096 {
                t.push('/');
            }
            let r = b.add(RawMember {
                name: format!("L{n}").as_bytes(),
                kind: RawKind::Symlink {
                    target: t.into_bytes(),
                },
                meta: MemberMeta::default(),
            });
            if r.is_err() {
                break;
            }
            n += 1;
        }
        assert!(n > 15_000, "{n} links");
        let started = std::time::Instant::now();
        let idx = b.finish().unwrap();
        let took = started.elapsed();
        assert_eq!(idx.lookup(&p("/L0"), true), Err(LookupError::Loop));
        let hwm = hwm_kib() / 1024;
        // The index itself holds ~64 MiB of targets; the walks add a few
        // KiB. Unfixed, this chain needed ~1.6 GB.
        assert!(hwm < 400, "high-water mark {hwm} MiB");
        assert!(took.as_secs() < 30, "took {took:?}");
    }

    /// The safety audit's repro at the default limits (65k padded links).
    /// Run with `cargo test --release -p duet-archive -- --ignored
    /// padded_chain_at_default --nocapture`.
    #[test]
    #[ignore = "measurement, run by hand"]
    fn padded_chain_at_default_limits_measurement() {
        let mut b = IndexBuilder::<u64>::new(ArchiveLimits::DEFAULT, NameOptions::UNIX, 1 << 20);
        let mut n = 0u64;
        loop {
            let mut t = format!("L{}", n + 1);
            while t.len() < 4096 {
                t.push('/');
            }
            let r = b.add(RawMember {
                name: format!("L{n}").as_bytes(),
                kind: RawKind::Symlink {
                    target: t.into_bytes(),
                },
                meta: MemberMeta::default(),
            });
            if r.is_err() {
                break;
            }
            n += 1;
        }
        let started = std::time::Instant::now();
        let idx = b.finish().unwrap();
        eprintln!(
            "{n} links, finish {:?}, VmHWM {} MiB, L0 {:?}",
            started.elapsed(),
            hwm_kib() / 1024,
            idx.lookup(&p("/L0"), true)
        );
    }

    #[test]
    fn a_link_replaced_at_one_path_is_charged_once() {
        let limits = ArchiveLimits {
            max_name_bytes: 10_000,
            ..ArchiveLimits::DEFAULT
        };
        let mut b = IndexBuilder::<u32>::new(limits, NameOptions::UNIX, 1 << 30);
        for _ in 0..100 {
            b.add(RawMember {
                name: b"l",
                kind: RawKind::Symlink {
                    target: vec![b'x'; 1000],
                },
                meta: MemberMeta::default(),
            })
            .unwrap();
        }
        let idx = b.finish().unwrap();
        assert_eq!(idx.rejected_total(), 99);
    }

    fn rss_kib() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        status
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .and_then(|v| v.trim().trim_end_matches(" kB").trim().parse().ok())
            .unwrap()
    }

    /// The worst case `limits.rs` documents: an index at `max_nodes`, with
    /// every name as long as `max_name_bytes` allows. Run with
    /// `cargo test --release -p duet-archive -- --ignored worst_case --nocapture`.
    #[test]
    #[ignore = "measurement, run by hand"]
    fn worst_case_index_memory() {
        let limits = ArchiveLimits::DEFAULT;
        let before = rss_kib();
        let mut b = IndexBuilder::<u64>::new(limits, NameOptions::UNIX, u64::MAX);
        // Every member a unique two-level path (a member and its own
        // implicit directory), 2 x 60-byte names: max_members, max_nodes
        // and most of max_name_bytes are reached together.
        for i in 0u64.. {
            let name = format!("{i:0>60}/{i:0>60}");
            let r = b.add(RawMember {
                name: name.as_bytes(),
                kind: RawKind::File {
                    size: 0,
                    compressed: None,
                    data: i,
                },
                meta: MemberMeta::default(),
            });
            if r.is_err() {
                break;
            }
        }
        let nodes = b.node_count();
        let idx = b.finish().unwrap();
        let after = rss_kib();
        eprintln!(
            "nodes {nodes}, members {}, estimate {} MiB, RSS growth {} MiB",
            idx.member_count(),
            idx.heap_bytes() >> 20,
            (after - before) / 1024
        );
    }

    #[test]
    fn rejected_names_are_kept_up_to_a_bound() {
        let mut b = builder();
        for _ in 0..(MAX_REJECTED_KEPT + 5) {
            file(&mut b, "../x", 0);
        }
        let idx = b.finish().unwrap();
        assert_eq!(idx.rejected().len(), MAX_REJECTED_KEPT);
        assert_eq!(idx.rejected_total(), MAX_REJECTED_KEPT as u64 + 5);
    }
}
