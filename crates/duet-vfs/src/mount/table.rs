//! `MountTable` — which filesystem serves each [`MountId`], and for how
//! long.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use duet_types::{Caps, ErrorKind, MountId, Result, Timestamp, VPath, VfsError};

use super::provider::{MountProvider, MountSource, ParsedIndex};
use super::spill::{self, PendingRemovals, SpillArea, SpillFile};
use crate::FileSystem;
use crate::local::is_ui_thread;

/// Default for `vfs.max_nesting`: how many mounts deep a path may go
/// (`zip:` in `file:` is 1). FR-VFS-05.
pub const DEFAULT_MAX_NESTING: usize = 5;

/// Default number of torn-down archive indexes kept for cheap re-entry.
pub const DEFAULT_INDEX_CACHE: usize = 8;

/// Construction options for a [`MountTable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountTableConfig {
    /// `vfs.max_nesting` (`docs/config-schema.md`). Opening a mount deeper
    /// than this fails with `ErrorKind::Fatal`.
    pub max_nesting: usize,
    /// How many parsed indexes of torn-down mounts to keep. `0` disables
    /// the cache.
    pub index_cache: usize,
    /// Where containers on a parent that cannot seek are copied
    /// (`$XDG_CACHE_HOME/duet/mounts` by default; `None` disables spilling).
    pub spill_root: Option<PathBuf>,
}

impl Default for MountTableConfig {
    fn default() -> Self {
        MountTableConfig {
            max_nesting: DEFAULT_MAX_NESTING,
            index_cache: DEFAULT_INDEX_CACHE,
            spill_root: spill::default_spill_root(),
        }
    }
}

/// What identifies one version of a container file: if either changed, a
/// cached index is stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    size: u64,
    modified: Option<Timestamp>,
}

impl Fingerprint {
    /// A cached index is reused only when the parent reports a
    /// modification time; size alone cannot tell an edited archive apart.
    fn reusable_for(&self, current: &Fingerprint) -> bool {
        self.modified.is_some() && self == current
    }
}

struct LiveEntry {
    fs: Arc<dyn FileSystem>,
    refs: usize,
    /// The child's own lease on its parent mount. Never read: dropping the
    /// entry drops it, which may in turn tear the parent down.
    _parent: Option<MountLease>,
    spill: Option<Arc<SpillFile>>,
    index: ParsedIndex,
    fingerprint: Fingerprint,
    /// Lease id -> holder label, for the leak report. Debug builds only.
    #[cfg(debug_assertions)]
    holders: std::collections::BTreeMap<u64, &'static str>,
}

struct CachedIndex {
    index: ParsedIndex,
    fingerprint: Fingerprint,
    spill: Option<Arc<SpillFile>>,
}

/// Resources released by a teardown, dropped off the UI thread.
type Remains = (LiveEntry, Vec<(MountId, CachedIndex)>);

#[derive(Default)]
struct State {
    roots: HashMap<MountId, Arc<dyn FileSystem>>,
    providers: HashMap<String, Arc<dyn MountProvider>>,
    live: HashMap<MountId, LiveEntry>,
    /// Most recently torn down first.
    cache: VecDeque<(MountId, CachedIndex)>,
    /// Teardowns that happened on the UI thread, waiting for [`MountTable::reap`].
    graveyard: Vec<Remains>,
    next_lease: u64,
}

struct Inner {
    config: MountTableConfig,
    state: Mutex<State>,
    spill: SpillArea,
    pending: PendingRemovals,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock leaves plain bookkeeping behind,
        // never a half-written invariant a later caller could trip over in
        // an unsafe way; keep serving rather than poisoning every caller.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Takes one more reference on a live mount, if it is live.
    fn lease_live(self: &Arc<Self>, id: &MountId, holder: &'static str) -> Option<MountLease> {
        let mut st = self.lock();
        let lease_id = st.next_lease;
        let entry = st.live.get_mut(id)?;
        entry.refs += 1;
        #[cfg(debug_assertions)]
        entry.holders.insert(lease_id, holder);
        let fs = entry.fs.clone();
        st.next_lease += 1;
        Some(MountLease {
            inner: self.clone(),
            id: id.clone(),
            fs,
            lease_id,
            holder,
            counted: true,
        })
    }

    fn release(&self, id: &MountId, lease_id: u64) {
        let remains = {
            let mut st = self.lock();
            let Some(entry) = st.live.get_mut(id) else {
                debug_assert!(false, "lease released on a mount that is not live: {id:?}");
                return;
            };
            entry.refs -= 1;
            #[cfg(debug_assertions)]
            entry.holders.remove(&lease_id);
            #[cfg(not(debug_assertions))]
            let _ = lease_id;
            if entry.refs > 0 {
                return;
            }
            let entry = st.live.remove(id).expect("checked above");
            let mut evicted = Vec::new();
            if self.config.index_cache > 0 {
                st.cache.retain(|(cid, _)| cid != id);
                st.cache.push_front((
                    id.clone(),
                    CachedIndex {
                        index: entry.index.clone(),
                        fingerprint: entry.fingerprint,
                        spill: entry.spill.clone(),
                    },
                ));
                while st.cache.len() > self.config.index_cache {
                    evicted.extend(st.cache.pop_back());
                }
            }
            let remains = (entry, evicted);
            if is_ui_thread() {
                st.graveyard.push(remains);
                return;
            }
            remains
        };
        // Outside the lock: dropping the entry drops its parent lease,
        // which re-enters `release` for the parent.
        drop(remains);
    }
}

/// The table of mounted filesystems (design.md §9.1, T-6.1.1).
///
/// Root mounts (`file:`, a remote host) are registered once and live as
/// long as the table. Nested mounts (`zip:` on a path in another mount)
/// are opened on demand by the [`MountProvider`] registered for their
/// scheme, reference-counted through [`MountLease`]s, and torn down when
/// the last lease is dropped. The parsed index of a torn-down mount stays
/// in a small LRU, so entering the same unchanged archive again skips
/// parsing it.
///
/// Leases are held by whoever uses a mount for longer than one call: a
/// tab showing a directory in it, a job reading from it, the viewer, and
/// each child mount on its parent. The router ([`super::Vfs`]) takes a
/// lease for the duration of each call (and of each stream or handle it
/// returns), so a mount nobody else holds stays up exactly as long as it
/// is in use.
///
/// Cloning the table is cheap and shares it.
#[derive(Clone)]
pub struct MountTable {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for MountTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountTable")
            .field("config", &self.inner.config)
            .field("live", &self.live())
            .finish()
    }
}

/// One live mount, as [`MountTable::live`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveMount {
    pub id: MountId,
    /// Leases currently held on it (children count one each).
    pub leases: usize,
    /// `true` if it is served from a local spill copy.
    pub spilled: bool,
    /// Who holds the leases (`"tab"`, `"job"`, `"child"`, ...). Filled in
    /// debug builds only; empty in release.
    pub holders: Vec<&'static str>,
}

impl MountTable {
    pub fn new(config: MountTableConfig) -> Self {
        let pending = PendingRemovals::default();
        let spill = SpillArea::new(config.spill_root.clone(), pending.clone());
        MountTable {
            inner: Arc::new(Inner {
                config,
                state: Mutex::new(State::default()),
                spill,
                pending,
            }),
        }
    }

    pub fn config(&self) -> &MountTableConfig {
        &self.inner.config
    }

    /// Registers the filesystem serving a root mount (`MountId::local()`
    /// for `file:`, `sftp://host` for a remote). Replaces any previous one.
    ///
    /// # Panics
    /// If `id` is a nested mount: those come from providers.
    pub fn register_root(&self, id: MountId, fs: Arc<dyn FileSystem>) {
        assert!(
            !id.is_nested(),
            "register_root takes a root mount; nested mounts come from providers"
        );
        self.inner.lock().roots.insert(id, fs);
    }

    /// Registers a container format. Returns the provider it replaced, if
    /// one was registered for the same scheme.
    pub fn register_provider(
        &self,
        provider: Arc<dyn MountProvider>,
    ) -> Option<Arc<dyn MountProvider>> {
        let scheme = provider.scheme().to_ascii_lowercase();
        self.inner.lock().providers.insert(scheme, provider)
    }

    /// The provider registered for `scheme`, if any.
    pub fn provider(&self, scheme: &str) -> Option<Arc<dyn MountProvider>> {
        self.inner
            .lock()
            .providers
            .get(&scheme.to_ascii_lowercase())
            .cloned()
    }

    /// The filesystem serving `id` if it is a registered root or a live
    /// nested mount, without taking a lease and without opening anything.
    /// For synchronous questions (`caps_for`, `read_locality`) about a
    /// mount someone is already using.
    pub fn lookup(&self, id: &MountId) -> Option<Arc<dyn FileSystem>> {
        let st = self.inner.lock();
        match id {
            MountId::Root { .. } => st.roots.get(id).cloned(),
            MountId::Nested { .. } => st.live.get(id).map(|e| e.fs.clone()),
        }
    }

    /// A lease on `id` if it is already open (or a root); never opens it.
    pub fn try_lease(&self, id: &MountId, holder: &'static str) -> Option<MountLease> {
        match id {
            MountId::Root { .. } => self.root_lease(id, holder).ok(),
            MountId::Nested { .. } => self.inner.lease_live(id, holder),
        }
    }

    fn root_lease(&self, id: &MountId, holder: &'static str) -> Result<MountLease> {
        let fs = self.inner.lock().roots.get(id).cloned().ok_or_else(|| {
            Box::new(VfsError::new(
                ErrorKind::Fatal,
                format!("no filesystem is registered for {}", root_display(id)),
            ))
        })?;
        Ok(MountLease {
            inner: self.inner.clone(),
            id: id.clone(),
            fs,
            lease_id: 0,
            holder,
            counted: false,
        })
    }

    /// Opens `id` (and every mount under it) if it is not open yet, and
    /// returns a lease on it. `holder` labels the lease in the leak report
    /// (`"tab"`, `"job"`, `"viewer"`, ...).
    ///
    /// # Errors
    /// - `Fatal` — `id` nests deeper than `vfs.max_nesting`; no provider is
    ///   registered for one of its schemes; no root filesystem for its
    ///   root; the provider rejected the container.
    /// - `Conflict` — the container path is a directory, not a file.
    /// - `NotFound` / `Permission` / `Retryable` — from reading the
    ///   container through its parent.
    /// - `Space` — the container had to be copied locally and does not fit.
    pub async fn mount(&self, id: &MountId, holder: &'static str) -> Result<MountLease> {
        self.reap();
        self.mount_inner(id, holder).await
    }

    fn mount_inner<'a>(
        &'a self,
        id: &'a MountId,
        holder: &'static str,
    ) -> Pin<Box<dyn Future<Output = Result<MountLease>> + Send + 'a>> {
        Box::pin(async move {
            let MountId::Nested { scheme, parent } = id else {
                return self.root_lease(id, holder);
            };
            let depth = id.depth();
            let max = self.inner.config.max_nesting;
            if depth > max {
                return Err(Box::new(
                    VfsError::new(
                        ErrorKind::Fatal,
                        format!(
                            "cannot open this archive: it is nested {depth} levels deep, and \
                             the limit is {max} (vfs.max_nesting)"
                        ),
                    )
                    .with_path(parent.as_ref().clone()),
                ));
            }
            if let Some(lease) = self.inner.lease_live(id, holder) {
                return Ok(lease);
            }
            let provider = self.provider(scheme.as_str()).ok_or_else(|| {
                Box::new(
                    VfsError::new(
                        ErrorKind::Fatal,
                        format!("no handler is registered for '{scheme}:' paths"),
                    )
                    .with_path(parent.as_ref().clone()),
                )
            })?;

            let parent_lease = self.mount_inner(parent.mount(), "child").await?;
            let parent_fs = parent_lease.fs().clone();
            let meta = parent_fs.stat(parent, true).await?;
            if !meta.kind.is_file() {
                return Err(Box::new(
                    VfsError::new(
                        ErrorKind::Conflict,
                        format!("cannot open as '{scheme}:': not a regular file"),
                    )
                    .with_path(parent.as_ref().clone()),
                ));
            }
            let fingerprint = Fingerprint {
                size: meta.size,
                modified: meta.modified,
            };

            let cached = self.take_cached(id, &fingerprint);
            let (index, spill, src) = match cached {
                Some(c) => {
                    let src = self.source(id, &parent_fs, parent, meta.size, c.spill.as_deref())?;
                    (c.index, c.spill, src)
                }
                None => {
                    let needs = provider.required_parent_caps();
                    let have = parent_fs.caps_for(parent);
                    let spill =
                        if needs.contains(Caps::RANDOM_READ) && !have.contains(Caps::RANDOM_READ) {
                            Some(
                                self.inner
                                    .spill
                                    .spill(parent_fs.as_ref(), parent, meta.size)
                                    .await?,
                            )
                        } else {
                            None
                        };
                    let src = self.source(id, &parent_fs, parent, meta.size, spill.as_deref())?;
                    let index = provider.open_index(&src).await?;
                    (index, spill, src)
                }
            };
            let fs = provider.instantiate(src, index.clone())?;

            let mut st = self.inner.lock();
            let lease_id = st.next_lease;
            st.next_lease += 1;
            if let Some(existing) = st.live.get_mut(id) {
                // Another caller opened it while we were parsing; use
                // theirs. Ours (and our parent lease) drop on return.
                existing.refs += 1;
                #[cfg(debug_assertions)]
                existing.holders.insert(lease_id, holder);
                let fs = existing.fs.clone();
                drop(st);
                return Ok(MountLease {
                    inner: self.inner.clone(),
                    id: id.clone(),
                    fs,
                    lease_id,
                    holder,
                    counted: true,
                });
            }
            st.live.insert(
                id.clone(),
                LiveEntry {
                    fs: fs.clone(),
                    refs: 1,
                    _parent: Some(parent_lease),
                    spill,
                    index,
                    fingerprint,
                    #[cfg(debug_assertions)]
                    holders: [(lease_id, holder)].into_iter().collect(),
                },
            );
            drop(st);
            Ok(MountLease {
                inner: self.inner.clone(),
                id: id.clone(),
                fs,
                lease_id,
                holder,
                counted: true,
            })
        })
    }

    fn source(
        &self,
        id: &MountId,
        parent_fs: &Arc<dyn FileSystem>,
        parent: &VPath,
        size: u64,
        spill: Option<&SpillFile>,
    ) -> Result<MountSource> {
        Ok(match spill {
            Some(file) => MountSource {
                id: id.clone(),
                fs: Arc::new(crate::LocalFs),
                path: file.vpath()?,
                size,
                spilled: true,
            },
            None => MountSource {
                id: id.clone(),
                fs: parent_fs.clone(),
                path: parent.clone(),
                size,
                spilled: false,
            },
        })
    }

    /// Removes and returns the cached index for `id` if it still matches
    /// the container; drops a stale one.
    fn take_cached(&self, id: &MountId, current: &Fingerprint) -> Option<CachedIndex> {
        let stale = {
            let mut st = self.inner.lock();
            let pos = st.cache.iter().position(|(cid, _)| cid == id)?;
            let (_, entry) = st.cache.remove(pos).expect("position is in range");
            if entry.fingerprint.reusable_for(current) {
                return Some(entry);
            }
            entry
        };
        drop(stale);
        None
    }

    /// The live mounts, shallowest first. In a debug build each entry names
    /// the holders of its leases; the binary prints this at exit as a leak
    /// report (anything but an empty list there is a lease never dropped).
    pub fn live(&self) -> Vec<LiveMount> {
        let st = self.inner.lock();
        let mut out: Vec<LiveMount> = st
            .live
            .iter()
            .map(|(id, e)| LiveMount {
                id: id.clone(),
                leases: e.refs,
                spilled: e.spill.is_some(),
                #[cfg(debug_assertions)]
                holders: e.holders.values().copied().collect(),
                #[cfg(not(debug_assertions))]
                holders: Vec::new(),
            })
            .collect();
        drop(st);
        out.sort_by_key(|m| (m.id.depth(), format!("{:?}", m.id)));
        out
    }

    /// A human-readable report of mounts still open, for a debug build to
    /// log at shutdown. `None` when nothing is open, and always `None` in a
    /// release build.
    pub fn leak_report(&self) -> Option<String> {
        if !cfg!(debug_assertions) {
            return None;
        }
        let live = self.live();
        if live.is_empty() {
            return None;
        }
        let mut out = format!("{} mount(s) still open:", live.len());
        for m in &live {
            let location =
                m.id.parent()
                    .map(|p| format!("{}:{p}", m.id.scheme()))
                    .unwrap_or_else(|| format!("{:?}", m.id));
            out.push_str(&format!(
                "\n  {location} ({} lease(s): {})",
                m.leases,
                m.holders.join(", ")
            ));
        }
        Some(out)
    }

    /// How many torn-down indexes are cached.
    pub fn cached_indexes(&self) -> usize {
        self.inner.lock().cache.len()
    }

    /// Finishes teardowns that happened on the UI thread (dropping their
    /// filesystems and removing their spill files). Called at the start of
    /// every [`Self::mount`]; call it from the core runtime otherwise. A
    /// no-op on the UI thread.
    pub fn reap(&self) {
        if is_ui_thread() {
            return;
        }
        let dead = std::mem::take(&mut self.inner.lock().graveyard);
        drop(dead);
        spill::drain_pending(&self.inner.pending);
    }

    /// Removes leftover spill files of instances that are no longer
    /// running. Call once at startup, on the core runtime.
    pub fn sweep_stale_spills(&self) -> Result<usize> {
        match self.inner.spill.root() {
            Some(root) => spill::sweep_stale(root),
            None => Ok(0),
        }
    }

    /// Where spill files go, if spilling is enabled.
    pub fn spill_root(&self) -> Option<&Path> {
        self.inner.spill.root()
    }

    /// Drops the index cache and removes this instance's spill directory.
    /// For shutdown, on the core runtime: live mounts that still read from
    /// a spill file lose it.
    pub fn shutdown(&self) {
        let cache = std::mem::take(&mut self.inner.lock().cache);
        drop(cache);
        self.reap();
        self.inner.spill.remove_instance();
    }
}

fn root_display(id: &MountId) -> String {
    match id {
        MountId::Root { scheme, authority } => match authority {
            Some(a) => format!("{scheme}://{a}"),
            None => format!("{scheme}://"),
        },
        MountId::Nested { scheme, parent } => format!("{scheme}:{parent}"),
    }
}

/// A counted reference that keeps a mount open.
///
/// Dropping the last lease on a nested mount tears it down (and releases
/// its own lease on its parent). Root mounts are never torn down; leases on
/// them are uncounted. Cheap to clone; a clone is a new lease with the same
/// holder label.
pub struct MountLease {
    inner: Arc<Inner>,
    id: MountId,
    fs: Arc<dyn FileSystem>,
    lease_id: u64,
    holder: &'static str,
    counted: bool,
}

impl MountLease {
    /// The mount this lease keeps open.
    pub fn id(&self) -> &MountId {
        &self.id
    }

    /// The filesystem serving the mount.
    pub fn fs(&self) -> &Arc<dyn FileSystem> {
        &self.fs
    }

    /// The label this lease was taken with.
    pub fn holder(&self) -> &'static str {
        self.holder
    }

    /// A new lease on the same mount under another label (a tab handing a
    /// directory to a job).
    pub fn clone_as(&self, holder: &'static str) -> MountLease {
        if !self.counted {
            return MountLease {
                inner: self.inner.clone(),
                id: self.id.clone(),
                fs: self.fs.clone(),
                lease_id: 0,
                holder,
                counted: false,
            };
        }
        self.inner
            .lease_live(&self.id, holder)
            .expect("a mount with a live lease is live")
    }
}

impl Clone for MountLease {
    fn clone(&self) -> Self {
        self.clone_as(self.holder)
    }
}

impl Drop for MountLease {
    fn drop(&mut self) {
        if self.counted {
            self.inner.release(&self.id, self.lease_id);
        }
    }
}

impl std::fmt::Debug for MountLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountLease")
            .field("id", &self.id)
            .field("holder", &self.holder)
            .finish()
    }
}
