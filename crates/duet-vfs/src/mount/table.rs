//! `MountTable` — which filesystem serves each [`MountId`], and for how
//! long.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use duet_types::{
    Caps, ContainerStamp, ErrorKind, Metadata, MountId, Result, Scheme, Timestamp, VPath, VfsError,
};
use tokio::runtime::Handle;

use super::busy::{Busy, BusyMount, Work};
use super::canon::canonical_mount;
use super::drift::ctime_drifts;
use super::provider::{
    CancelToken, MountOptions, MountProvider, MountSource, ParsedIndex, SecretSource,
};
use super::spill::{self, SpillArea, SpillFile};
use super::verify;
use crate::FileSystem;
use crate::local::is_ui_thread;

/// Default for `vfs.max_nesting`: how many mounts deep a path may go
/// (`zip:` in `file:` is 1). FR-VFS-05.
pub const DEFAULT_MAX_NESTING: usize = 5;

/// Default number of torn-down archive indexes kept for cheap re-entry.
pub const DEFAULT_INDEX_CACHE: usize = 8;

/// Default for the memory those indexes may take together.
pub const DEFAULT_INDEX_CACHE_BYTES: u64 = 256 << 20;

/// The capabilities a spill copy makes up for.
const SPILLABLE: Caps = Caps::RANDOM_READ.union(Caps::CHEAP_SEEK);

/// Construction options for a [`MountTable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountTableConfig {
    /// `vfs.max_nesting` (`docs/config-schema.md`). Opening a mount deeper
    /// than this fails with `ErrorKind::Fatal`.
    pub max_nesting: usize,
    /// How many parsed indexes of torn-down mounts to keep. `0` disables
    /// the cache: every mount is then parsed again each time it is opened
    /// after its last lease went, so holders of long-lived views (a tab
    /// showing a directory inside an archive) must keep a lease rather than
    /// rely on the router's per-call leases.
    pub index_cache: usize,
    /// How much memory they may take together, by their providers'
    /// estimates ([`super::TypedProvider::index_bytes`]). The oldest go
    /// first; one larger than this on its own is not kept at all, and
    /// opening that archive again reads it again.
    pub index_cache_bytes: u64,
    /// Where containers on a parent that cannot seek cheaply are copied
    /// (`$XDG_CACHE_HOME/duet/mounts` by default; `None` disables spilling).
    pub spill_root: Option<PathBuf>,
    /// Byte budget for all spill files of this table together. `None`: a
    /// tenth of the cache volume. A spill also never leaves less than a
    /// twentieth of the volume free.
    pub spill_budget: Option<u64>,
    /// Whether what is opened here is work the user is not looking at (a
    /// search through archives). It then lives on less, and on its own:
    /// formats take memory from a budget that panels do not share
    /// ([`MountOptions::background`]), and the spill files leave a tenth of
    /// the volume free and take a twentieth of it by default.
    pub background: bool,
}

impl Default for MountTableConfig {
    fn default() -> Self {
        MountTableConfig {
            max_nesting: DEFAULT_MAX_NESTING,
            index_cache: DEFAULT_INDEX_CACHE,
            index_cache_bytes: DEFAULT_INDEX_CACHE_BYTES,
            spill_root: spill::default_spill_root(),
            spill_budget: None,
            background: false,
        }
    }
}

/// What identifies one version of a container file: if any of it changed,
/// a cached index is stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    size: u64,
    modified: Option<Timestamp>,
    /// The ctime, where the backend has one.
    changed: Option<Timestamp>,
    /// Whether that ctime moved with every `stat` when the container was
    /// opened ([`ctime_drifts`]): only then is a moved one disregarded.
    drifts: bool,
    dev: Option<u64>,
    ino: Option<u64>,
    /// For a container inside another archive, which parse of that archive
    /// it was found by ([`LiveEntry::parse`]). A member has no more than a
    /// size and a modification time of its own, both of which the outer
    /// archive's author chose: what tells two versions of it apart is that
    /// the outer container is still the one that was parsed.
    within: Option<u64>,
}

impl Fingerprint {
    fn of(meta: &Metadata, drifts: bool, within: Option<u64>) -> Self {
        Fingerprint {
            size: meta.size,
            modified: meta.modified,
            changed: meta.changed,
            drifts,
            dev: meta.dev,
            ino: meta.ino,
            within,
        }
    }

    /// Whether `meta` still is the container this was taken of.
    fn matches(&self, meta: &Metadata) -> bool {
        let mut now = Fingerprint::of(meta, self.drifts, self.within);
        if self.drifts {
            now.changed = self.changed;
        }
        now == *self
    }

    /// Reuse needs a modification time with sub-second precision: with
    /// whole seconds (FAT, many remote protocols, `nanos == 0`) an archive
    /// rewritten twice in one second at the same size would look
    /// unchanged.
    ///
    /// The ctime counts too, though a `chmod`, a rename or a new hard link
    /// moves it without touching the bytes, and the index is then built
    /// again for nothing: a stale one would return the wrong bytes. For the
    /// same reason no allowance is made here for a ctime that drifts.
    fn reusable_for(&self, current: &Fingerprint) -> bool {
        matches!(self.modified, Some(t) if t.nanos != 0) && self == current
    }
}

/// One open of a container. Two of them can exist for one [`MountId`]: the
/// current one, in [`State::live`], and any number of retired ones
/// ([`MountTable::retire`]) that old leases still read from. Leases find
/// theirs by `serial`, never by the id alone.
struct LiveEntry {
    /// Unique within the table, never reused.
    serial: u64,
    fs: Arc<dyn FileSystem>,
    refs: usize,
    /// The child's own lease on its parent mount: on the very entry it was
    /// opened from, even once that one is retired. Dropping the entry drops
    /// it, which may in turn tear the parent down.
    parent: MountLease,
    /// See [`MountLease::hidden_members`].
    hidden: u64,
    spill: Option<Arc<SpillFile>>,
    /// Decrypted content: `spill` and `index` go with the last lease.
    confidential: bool,
    index: ParsedIndex,
    fingerprint: Fingerprint,
    /// When the container was made, where that is known.
    created: Option<Timestamp>,
    /// The container was at rest while it was opened: what is read is of
    /// the file in `fingerprint`, or fails. If not, the mount may be looked
    /// at, but its index is not kept and no job reads from it.
    settled: bool,
    /// Which parse made `index`: the serial of the mount that ran it, kept
    /// with the index in the cache.
    parse: u64,
    /// Estimated size of `index`.
    index_bytes: u64,
    /// Lease id -> holder label, for the leak report. Debug builds only.
    #[cfg(debug_assertions)]
    holders: std::collections::BTreeMap<u64, &'static str>,
}

/// What [`MountTable::refresh`] finds.
enum Freshness {
    Current,
    /// The lease is on a mount that has been retired already.
    Retired,
    /// The outermost container that changed (or that is live inside a
    /// retired one).
    Changed {
        id: MountId,
        serial: u64,
    },
}

struct CachedIndex {
    index: ParsedIndex,
    fingerprint: Fingerprint,
    /// [`LiveEntry::parse`].
    parse: u64,
    index_bytes: u64,
    /// Whether the mount needed a spill copy. The copy itself (`spill`)
    /// may have been dropped to make room; it is made again on reuse.
    spilled: bool,
    spill: Option<Arc<SpillFile>>,
}

/// Resources released by teardowns and cache evictions; always dropped
/// outside the table's lock, and off the UI thread.
#[derive(Default)]
struct Remains {
    entries: Vec<LiveEntry>,
    cached: Vec<CachedIndex>,
    /// Root filesystems no longer registered.
    #[allow(dead_code, reason = "held to be dropped")]
    roots: Vec<Arc<dyn FileSystem>>,
    /// The last lease's own reference: it may be the one that closes the
    /// spill copy.
    fs: Option<Arc<dyn FileSystem>>,
}

#[derive(Default)]
struct State {
    roots: HashMap<MountId, Arc<dyn FileSystem>>,
    providers: HashMap<String, Arc<dyn MountProvider>>,
    live: HashMap<MountId, LiveEntry>,
    /// Retired entries still leased, by serial.
    retired: HashMap<u64, (MountId, LiveEntry)>,
    /// Most recently torn down first.
    cache: VecDeque<(MountId, CachedIndex)>,
    /// One open at a time per mount (single flight).
    opening: HashMap<MountId, Arc<Gate>>,
    /// Teardowns that happened on the UI thread without a runtime to hand
    /// them to, waiting for [`MountTable::reap`].
    graveyard: Vec<Remains>,
    next_lease: u64,
    next_serial: u64,
}

/// The single-flight gate of one mount being opened.
#[derive(Default)]
struct Gate {
    turn: tokio::sync::Mutex<()>,
    /// The mount was retired since this gate was made, so what an open
    /// behind it reads may predate the retirement: it must not become the
    /// live mount. Changed and read under the table's lock.
    retired: AtomicBool,
    /// Someone who may know of a later change is about to join the open
    /// behind this gate ([`MountTable::refresh`] of an old lease): it looks
    /// at the container once more before it becomes the live mount. Set and
    /// last read under the table's lock.
    recheck: AtomicBool,
}

/// `id` and the mounts it is nested in, innermost first.
fn outwards(id: &MountId) -> impl Iterator<Item = &MountId> {
    std::iter::successors(Some(id), |m| m.parent().map(VPath::mount))
}

/// Whether `id` is `ancestor` or a mount inside it, at any depth.
fn is_within(id: &MountId, ancestor: &MountId) -> bool {
    outwards(id).any(|m| m == ancestor)
}

impl State {
    /// The entry a lease with this id and serial counts on.
    fn entry(&self, id: &MountId, serial: u64) -> Option<&LiveEntry> {
        match self.live.get(id) {
            Some(e) if e.serial == serial => Some(e),
            _ => self.retired.get(&serial).map(|(_, e)| e),
        }
    }

    fn entry_mut(&mut self, id: &MountId, serial: u64) -> Option<&mut LiveEntry> {
        match self.live.get_mut(id) {
            Some(e) if e.serial == serial => Some(e),
            _ => self.retired.get_mut(&serial).map(|(_, e)| e),
        }
    }

    /// What the opens in progress of `id` and inside it yield is not to be
    /// shared; whoever comes next opens anew.
    fn retire_opens(&mut self, id: &MountId) {
        self.opening.retain(|m, gate| {
            let stale = is_within(m, id);
            if stale {
                gate.retired.store(true, Ordering::SeqCst);
            }
            !stale
        });
    }

    fn cached_bytes(&self) -> u64 {
        self.cache.iter().map(|(_, c)| c.index_bytes).sum()
    }

    /// Trims the cache to `bytes`, oldest first, then to `cap` entries,
    /// evicting spill-bearing entries before others, oldest first.
    fn trim_cache(&mut self, cap: usize, bytes: u64, out: &mut Remains) {
        while self.cached_bytes() > bytes
            && let Some((_, c)) = self.cache.pop_back()
        {
            out.cached.push(c);
        }
        while self.cache.len() > cap {
            let victim = self
                .cache
                .iter()
                .rposition(|(_, c)| c.spill.is_some())
                .unwrap_or(self.cache.len() - 1);
            if let Some((_, c)) = self.cache.remove(victim) {
                out.cached.push(c);
            }
        }
    }
}

struct Inner {
    config: MountTableConfig,
    state: Mutex<State>,
    spill: Arc<SpillArea>,
    handle: Option<Handle>,
    busy: Arc<Busy>,
    /// See [`MountTable::set_secret_source`].
    secrets: Mutex<Option<Arc<dyn SecretSource>>>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock leaves plain bookkeeping behind;
        // keep serving rather than poisoning every caller.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn secret_source(&self) -> MutexGuard<'_, Option<Arc<dyn SecretSource>>> {
        self.secrets.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Drops `remains` off the UI thread: on the runtime's blocking pool
    /// when called on the UI thread, otherwise inline. Never under the lock.
    fn dispose(&self, remains: Remains) {
        if !is_ui_thread() {
            drop(remains);
            return;
        }
        match &self.handle {
            Some(h) => {
                h.spawn_blocking(move || drop(remains));
            }
            None => self.lock().graveyard.push(remains),
        }
    }

    /// Takes one more reference on a live mount, if it is live.
    fn lease_live(self: &Arc<Self>, id: &MountId, holder: &'static str) -> Option<MountLease> {
        let mut st = self.lock();
        let serial = st.live.get(id)?.serial;
        self.lease_entry(&mut st, id, serial, holder)
    }

    /// Takes one more reference on one particular entry, live or retired.
    fn lease_entry(
        self: &Arc<Self>,
        st: &mut State,
        id: &MountId,
        serial: u64,
        holder: &'static str,
    ) -> Option<MountLease> {
        let lease_id = st.next_lease;
        let entry = st.entry_mut(id, serial)?;
        entry.refs += 1;
        #[cfg(debug_assertions)]
        entry.holders.insert(lease_id, holder);
        let fs = entry.fs.clone();
        let hidden = entry.hidden;
        st.next_lease += 1;
        Some(MountLease {
            inner: self.clone(),
            id: id.clone(),
            fs: Some(fs),
            serial,
            lease_id,
            holder,
            hidden,
            counted: true,
        })
    }

    /// `fs` is the lease's own reference. While the entry is live or retired
    /// it holds another one, so dropping `fs` under the lock closes nothing.
    /// What is left is to be dropped: closing a file can take its time.
    fn release(
        &self,
        id: &MountId,
        serial: u64,
        lease_id: u64,
        fs: Option<Arc<dyn FileSystem>>,
    ) -> Remains {
        let mut remains = Remains::default();
        {
            let mut st = self.lock();
            let Some(entry) = st.entry_mut(id, serial) else {
                debug_assert!(false, "lease released on a mount that is not live: {id:?}");
                return remains;
            };
            entry.refs -= 1;
            #[cfg(debug_assertions)]
            entry.holders.remove(&lease_id);
            #[cfg(not(debug_assertions))]
            let _ = lease_id;
            if entry.refs > 0 {
                drop(fs);
                return remains;
            }
            remains.fs = fs;
            // A retired entry goes for good: its index is of a container
            // that has changed, and must not displace the current one's.
            let retired = st.retired.remove(&serial).map(|(_, e)| e);
            let cacheable = retired.is_none();
            let entry = match retired {
                Some(e) => e,
                None => st.live.remove(id).expect("checked above"),
            };
            let fits = entry.index_bytes <= self.config.index_cache_bytes;
            // An index of decrypted content is content too: names, and for
            // a compressed tar pieces of the data.
            // One whose container did not hold still may be of another file
            // than its fingerprint says.
            let cacheable = cacheable && fits && !entry.confidential && entry.settled;
            if cacheable && self.config.index_cache > 0 {
                if let Some(pos) = st.cache.iter().position(|(cid, _)| cid == id)
                    && let Some((_, old)) = st.cache.remove(pos)
                {
                    remains.cached.push(old);
                }
                st.cache.push_front((
                    id.clone(),
                    CachedIndex {
                        index: entry.index.clone(),
                        fingerprint: entry.fingerprint,
                        parse: entry.parse,
                        index_bytes: entry.index_bytes,
                        spilled: entry.spill.is_some(),
                        spill: entry.spill.clone(),
                    },
                ));
                let (cap, bytes) = (self.config.index_cache, self.config.index_cache_bytes);
                st.trim_cache(cap, bytes, &mut remains);
            }
            remains.entries.push(entry);
        }
        remains
    }

    /// A root lease is not counted, but once its root was replaced it may be
    /// what keeps that filesystem open.
    fn release_root(&self, id: &MountId, fs: Arc<dyn FileSystem>) {
        if !is_ui_thread() {
            return;
        }
        {
            let st = self.lock();
            if st.roots.get(id).is_some_and(|r| Arc::ptr_eq(r, &fs)) {
                drop(fs);
                return;
            }
        }
        self.dispose(Remains {
            roots: vec![fs],
            ..Remains::default()
        });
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
/// parsing it (not if it came from decrypted content).
///
/// An open mount keeps showing the container as it was when it was opened.
/// [`Self::is_current`] says whether that is still what is on disk, and
/// [`Self::retire`] (or both at once, [`Self::refresh`]) makes the next
/// open read it again while leases already out keep the view they have.
///
/// That view is the tree. The members' bytes are read from the container
/// when they are asked for, so once the file on disk is another one, or
/// was rewritten, an old lease still lists and `stat`s but opening a member
/// fails with `Retryable` ("the archive changed since it was opened"):
/// it never returns bytes of the new file as the old member's. Only a
/// mount served from a spill copy ([`LiveMount::spilled`]) goes on reading.
///
/// Leases are held by whoever uses a mount for longer than one call: a
/// tab showing a directory in it, a job reading from it, the viewer, and
/// each child mount on its parent. The router ([`super::Vfs`]) takes a
/// lease for the duration of each call (and of each stream or handle it
/// returns), so a mount nobody else holds stays up exactly as long as it
/// is in use.
///
/// Mount ids are canonicalised (`zip:file:///a/../b.zip!/` is
/// `zip:file:///b.zip!/`), so one container file is one mount.
///
/// Create the table on the core runtime (or pass a handle with
/// [`Self::with_runtime`]): teardown triggered on the UI thread, spill
/// copies and spill removal run on that runtime's blocking pool. Cloning
/// the table is cheap and shares it.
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
    /// `true` once [`MountTable::retire`] replaced it: only the leases it
    /// already had keep it open. The same `id` may be listed again for the
    /// mount that took its place.
    pub retired: bool,
    /// Who holds the leases (`"tab"`, `"job"`, `"child"`, ...). Filled in
    /// debug builds only; empty in release.
    pub holders: Vec<&'static str>,
}

fn fatal(msg: String) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Fatal, msg))
}

impl MountTable {
    /// A table using the Tokio runtime current on this thread, if any.
    pub fn new(config: MountTableConfig) -> Self {
        Self::build(config, Handle::try_current().ok())
    }

    /// A table whose blocking work runs on `handle`'s runtime.
    pub fn with_runtime(config: MountTableConfig, handle: Handle) -> Self {
        Self::build(config, Some(handle))
    }

    fn build(config: MountTableConfig, handle: Option<Handle>) -> Self {
        let spill = Arc::new(SpillArea::new(
            config.spill_root.clone(),
            config.spill_budget,
            handle.clone(),
            config.background,
        ));
        MountTable {
            inner: Arc::new(Inner {
                config,
                state: Mutex::new(State::default()),
                spill,
                handle,
                busy: Arc::default(),
                secrets: Mutex::new(None),
            }),
        }
    }

    pub fn config(&self) -> &MountTableConfig {
        &self.inner.config
    }

    /// Sets where mounts opened without a source of their own
    /// (`MountOptions::secrets`) get passwords: the router's opens carry
    /// none. Meant for a source that answers at once, such as
    /// [`super::PasswordCache`]; one that asks the user would stall every
    /// call. Set it before opening mounts: a mount keeps the source it was
    /// opened with. [`Self::shutdown`] clears and removes it.
    pub fn set_secret_source(&self, source: Option<Arc<dyn SecretSource>>) {
        *self.inner.secret_source() = source;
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
        let replaced = self.inner.lock().roots.insert(id, fs);
        // Outside the lock: closing a connection takes its time.
        self.inner.dispose(Remains {
            roots: replaced.into_iter().collect(),
            ..Remains::default()
        });
    }

    /// Registers a container format. Returns the provider it replaced, if
    /// one was registered for the same scheme; cached indexes of that
    /// scheme are dropped (live mounts keep the provider that opened them).
    ///
    /// # Errors
    /// `Fatal` if the provider's scheme is not a valid URI scheme (a letter
    /// first, then letters, digits, `+ - .`): `7z` is not, use `sevenz`.
    pub fn register_provider(
        &self,
        provider: Arc<dyn MountProvider>,
    ) -> Result<Option<Arc<dyn MountProvider>>> {
        let scheme = Scheme::new(provider.scheme()).map_err(|e| {
            fatal(format!(
                "cannot register a provider for '{}': {e}",
                provider.scheme()
            ))
        })?;
        let mut remains = Remains::default();
        let previous = {
            let mut st = self.inner.lock();
            let mut kept = VecDeque::with_capacity(st.cache.len());
            for (id, c) in st.cache.drain(..) {
                if id.scheme() == &scheme {
                    remains.cached.push(c);
                } else {
                    kept.push_back((id, c));
                }
            }
            st.cache = kept;
            st.providers.insert(scheme.as_str().to_string(), provider)
        };
        self.inner.dispose(remains);
        Ok(previous)
    }

    /// The provider registered for `scheme`, if any.
    pub fn provider(&self, scheme: &str) -> Option<Arc<dyn MountProvider>> {
        self.inner
            .lock()
            .providers
            .get(&scheme.to_ascii_lowercase())
            .cloned()
    }

    /// A lease on `id` if it is a registered root or an open nested mount;
    /// never opens anything, never blocks, safe on the UI thread. For
    /// synchronous questions (`caps_for`, `read_locality`) about a mount
    /// someone is already using.
    pub fn try_lease(&self, id: &MountId, holder: &'static str) -> Option<MountLease> {
        let id = canonical_mount(id).ok()?;
        match id {
            MountId::Root { .. } => self.root_lease(&id, holder).ok(),
            MountId::Nested { .. } => self.inner.lease_live(&id, holder),
        }
    }

    fn root_lease(&self, id: &MountId, holder: &'static str) -> Result<MountLease> {
        let fs = self.inner.lock().roots.get(id).cloned().ok_or_else(|| {
            fatal(format!(
                "no filesystem is registered for {}",
                root_display(id)
            ))
        })?;
        Ok(MountLease {
            inner: self.inner.clone(),
            id: id.clone(),
            fs: Some(fs),
            serial: 0,
            lease_id: 0,
            holder,
            hidden: 0,
            counted: false,
        })
    }

    /// [`Self::mount_with`] with default options: secrets from the table's
    /// source if one is set, not cancellable.
    pub async fn mount(&self, id: &MountId, holder: &'static str) -> Result<MountLease> {
        self.mount_with(id, holder, MountOptions::default()).await
    }

    /// Opens `id` (and every mount under it) if it is not open yet, and
    /// returns a lease on it. `holder` labels the lease in the leak report
    /// (`"tab"`, `"job"`, `"viewer"`, ...). Concurrent opens of one mount
    /// share one parse.
    ///
    /// # Errors
    /// - `Fatal` — called on the UI thread; `id` nests deeper than
    ///   `vfs.max_nesting`; no provider is registered for one of its
    ///   schemes; no root filesystem for its root; the container's location
    ///   lacks a capability the provider needs that a spill copy cannot
    ///   make up for; the provider rejected the container.
    /// - `Conflict` — the container path is a directory, not a file.
    /// - `NotFound` — the container is missing, or a container path climbs
    ///   above its mount root.
    /// - `NeedsPassword` / `BadPassword` — from an encrypted container.
    /// - `Permission` / `Retryable` — from reading the container (a
    ///   cancelled open is `Retryable`).
    /// - `Space` — the container had to be copied locally and does not fit
    ///   the spill budget or the free space.
    /// - `Memory` — the provider has no memory left for the container (an
    ///   archive's list of files, say); the message says what helps.
    pub async fn mount_with(
        &self,
        id: &MountId,
        holder: &'static str,
        options: MountOptions,
    ) -> Result<MountLease> {
        if is_ui_thread() {
            return Err(fatal(
                "mounts are opened on the core runtime, never on the UI thread".to_string(),
            ));
        }
        self.reap();
        let id = canonical_mount(id)?;
        self.mount_inner(&id, holder, &options).await
    }

    fn mount_inner<'a>(
        &'a self,
        id: &'a MountId,
        holder: &'static str,
        options: &'a MountOptions,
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
            let mut counted = None;
            loop {
                if let Some(lease) = self.inner.lease_live(id, holder) {
                    return Ok(lease);
                }
                let options = &*counted.get_or_insert_with(|| MountOptions {
                    busy: Some(self.inner.busy.begin(id, Work::Open)),
                    ..options.clone()
                });
                // An archive around this one may be held open by an old
                // lease although it changed: nothing can be read through it
                // any more. Before the gate, which would be retired along.
                // If it cannot be looked at, the open says so if it matters.
                let around = outwards(parent.mount());
                let _ = self.retire_changed(around, true, false).await;
                // Single flight: one open per mount at a time; later
                // callers find it live once the first finishes.
                let gate = self
                    .inner
                    .lock()
                    .opening
                    .entry(id.clone())
                    .or_default()
                    .clone();
                let result = {
                    let _turn = gate.turn.lock().await;
                    if gate.retired.load(Ordering::SeqCst) {
                        // Retired while waiting: the open this caller waited
                        // for may be out of date, and `opening` has (or
                        // gets) a new gate.
                        continue;
                    }
                    match self.inner.lease_live(id, holder) {
                        Some(lease) => Ok(lease),
                        None => self.open(id, scheme, parent, holder, options, &gate).await,
                    }
                };
                let mut st = self.inner.lock();
                if Arc::strong_count(&gate) <= 2
                    && st.opening.get(id).is_some_and(|g| Arc::ptr_eq(g, &gate))
                {
                    st.opening.remove(id);
                }
                return result;
            }
        })
    }

    async fn open(
        &self,
        id: &MountId,
        scheme: &Scheme,
        parent: &VPath,
        holder: &'static str,
        options: &MountOptions,
        gate: &Gate,
    ) -> Result<MountLease> {
        let with_parent = |e: VfsError| Box::new(e.with_path(parent.clone()));
        let provider = self.provider(scheme.as_str()).ok_or_else(|| {
            with_parent(VfsError::new(
                ErrorKind::Fatal,
                format!("no handler is registered for '{scheme}:' paths"),
            ))
        })?;

        let parent_lease = self.mount_inner(parent.mount(), "child", options).await?;
        let parent_fs = parent_lease.fs().clone();
        let meta = parent_fs.stat_fresh(parent).await?;
        if !meta.kind.is_file() {
            return Err(with_parent(VfsError::new(
                ErrorKind::Conflict,
                format!("cannot open as '{scheme}:': not a regular file"),
            )));
        }
        let within = self
            .inner
            .lock()
            .entry(&parent_lease.id, parent_lease.serial)
            .filter(|_| parent_lease.counted)
            .map(|outer| outer.parse);
        let drifts = ctime_drifts(parent_fs.as_ref(), parent, &meta).await?;
        let mut fingerprint = Fingerprint::of(&meta, drifts, within);

        let needs = provider.required_parent_caps();
        let have = parent_fs.caps_for(parent);
        let missing = needs.difference(SPILLABLE).difference(have);
        if !missing.is_empty() {
            return Err(with_parent(VfsError::new(
                ErrorKind::Fatal,
                format!(
                    "cannot open as '{scheme}:' here: its location lacks {missing:?}, which a \
                     local copy cannot make up for"
                ),
            )));
        }
        let must_spill = !have.contains(needs.intersection(SPILLABLE));
        let traits = parent_fs.content_traits(parent);
        if traits.checked_at_end && !must_spill {
            // On every open, also when a cached index is about to be
            // reused. (Making a spill copy reads it all too.)
            verify::read_through(&parent_fs, parent, meta.size, &options.cancel).await?;
        }

        // A cached index, if the container is unchanged and the provider
        // still recognises and accepts it.
        let mut reused = None;
        let mut settled = true;
        if let Some(c) = self.take_cached(id, &fingerprint)
            && provider.accepts_index(&c.index)
        {
            let spill = match c.spill {
                Some(s) => Some(s),
                None if c.spilled || must_spill => Some(
                    self.spill_copy(&parent_lease, parent, &fingerprint, options, &mut settled)
                        .await?,
                ),
                None => None,
            };
            let src = self.source(id, &parent_fs, parent, meta.size, spill.as_deref(), options)?;
            if provider.revalidate(&src, &c.index).await? {
                reused = Some((c.index, (c.parse, c.index_bytes), spill));
            } else {
                // The old copy goes before a fresh one is reserved.
                drop(src);
                self.drop_spills(spill.into_iter().collect()).await?;
            }
        }
        let (index, known, spill, mut src) = match reused {
            Some((index, known, spill)) => {
                let src =
                    self.source(id, &parent_fs, parent, meta.size, spill.as_deref(), options)?;
                (index, Some(known), spill, src)
            }
            None => {
                let spill = if must_spill {
                    Some(
                        self.spill_copy(&parent_lease, parent, &fingerprint, options, &mut settled)
                            .await?,
                    )
                } else {
                    None
                };
                let src =
                    self.source(id, &parent_fs, parent, meta.size, spill.as_deref(), options)?;
                options.cancel.check()?;
                let index = provider.open_index(&src).await?;
                (index, None, spill, src)
            }
        };
        // A copy was compared when it was made and does not change any more,
        // whatever becomes of the container.
        let look_again = spill.is_none() || fingerprint.drifts;
        if fingerprint.drifts {
            // Still? (See `ctime_drifts`.)
            let now = parent_fs.stat(parent, true).await?;
            fingerprint.drifts = ctime_drifts(parent_fs.as_ref(), parent, &now).await?;
        }
        if look_again {
            // No answer is not a changed file.
            settled &= is_unchanged(&parent_lease, parent, &fingerprint).await?;
        }
        // The open is over: the mount does not report to its opener, nor
        // can that one cancel what others may share by now.
        src.options.progress = None;
        src.options.cancel = CancelToken::new();
        src.options.busy = None;
        let hidden = provider.hidden_members(&index);
        let confidential = traits.confidential || provider.index_confidential(&index);
        let index_bytes = known.map_or_else(|| provider.index_bytes(&index), |(_, bytes)| bytes);
        let fs = provider.instantiate(src, index.clone())?;

        let mut st = loop {
            if gate.recheck.swap(false, Ordering::SeqCst) {
                self.recheck(id, parent, &parent_lease, &fingerprint, gate)
                    .await;
            }
            let st = self.inner.lock();
            if !gate.recheck.load(Ordering::SeqCst) {
                break st;
            }
        };
        let lease_id = st.next_lease;
        st.next_lease += 1;
        let serial = st.next_serial;
        st.next_serial += 1;
        let entry = LiveEntry {
            serial,
            fs: fs.clone(),
            refs: 1,
            parent: parent_lease,
            hidden,
            spill,
            confidential,
            index,
            fingerprint,
            created: meta.created.filter(|t| *t != Timestamp::EPOCH),
            settled,
            parse: known.map_or(serial, |(parse, _)| parse),
            index_bytes,
            #[cfg(debug_assertions)]
            holders: [(lease_id, holder)].into_iter().collect(),
        };
        if gate.retired.load(Ordering::SeqCst) {
            // Retired while it was being opened: good for this caller, who
            // asked before that, but not for the next one.
            st.retired.insert(serial, (id.clone(), entry));
        } else {
            debug_assert!(!st.live.contains_key(id), "single flight broken for {id:?}");
            st.live.insert(id.clone(), entry);
        }
        drop(st);
        Ok(MountLease {
            inner: self.inner.clone(),
            id: id.clone(),
            fs: Some(fs),
            serial,
            lease_id,
            holder,
            hidden,
            counted: true,
        })
    }

    /// For an open about to be shared ([`Gate::recheck`]): if what it read
    /// is not the present container any more, retires its gate and those of
    /// the opens inside it, one of which is waiting for this one and would
    /// else become live on top of it.
    async fn recheck(
        &self,
        id: &MountId,
        container: &VPath,
        parent: &MountLease,
        opened: &Fingerprint,
        gate: &Gate,
    ) {
        let current = match self.freshness(parent, false, false).await {
            Ok(Freshness::Current) => {
                let now = parent.fs().stat(container, true).await;
                now.is_ok_and(|meta| opened.matches(&meta))
            }
            Ok(Freshness::Changed { id, serial }) => {
                self.retire_inner(&id, Some(serial));
                false
            }
            // Gone, or not to be seen: whoever comes next finds out.
            Ok(Freshness::Retired) | Err(_) => false,
        };
        if !current {
            let mut st = self.inner.lock();
            gate.retired.store(true, Ordering::SeqCst);
            let ours = |g: &Arc<Gate>| std::ptr::eq(g.as_ref(), gate);
            // Otherwise whoever took it out has done the rest as well.
            if st.opening.get(id).is_some_and(ours) {
                st.retire_opens(id);
            }
        }
    }

    /// Whether what `lease` shows is still what is on disk: no container on
    /// the way to it (itself, and for an archive inside an archive every
    /// one around it) changed since it was opened, and it was not retired.
    /// One `stat` per level; from the core runtime.
    ///
    /// A container changed if its size, modification time, device, inode
    /// or, where the backend reports one (`Metadata::changed`, any local
    /// file), its ctime did. The ctime catches a rewrite that restored the
    /// modification time; it also moves on a `chmod`, a rename there and
    /// back or a new hard link, so those count as changes although the
    /// bytes are the same. Unnoticed: a rewrite in place at the same size
    /// within the filesystem's timestamp resolution, and, without a ctime,
    /// one that restored the modification time. A backend whose ctime moved
    /// with every `stat` when the archive was opened
    /// ([`super::ctime_drifts`]) counts as one without.
    ///
    /// # Errors
    /// The container's `stat` error: `NotFound` when it was deleted or
    /// renamed, `Retryable` / `Permission` when it cannot be looked at now.
    pub async fn is_current(&self, lease: &MountLease) -> Result<bool> {
        let found = self.freshness(lease, false, false).await?;
        Ok(matches!(found, Freshness::Current))
    }

    /// Makes the next open of `id` read the container again. The mounts of
    /// `id` and of everything inside it stop being the ones new opens (and
    /// the router's calls) get, and their cached indexes are dropped;
    /// leases already out, and clones of them, keep the mount they have
    /// until they are dropped, and then it is torn down without being
    /// cached. Those keep the old tree, but member reads through them fail
    /// with `Retryable` ("the archive changed since it was opened") if the
    /// container really is another file or was rewritten, unless the mount
    /// is served from a spill copy. A reader already open is checked again
    /// only when it has to open the container anew. An open in progress
    /// still succeeds for its caller, but is not handed to anyone else.
    ///
    /// Never blocks and does no I/O on the UI thread. Returns whether a
    /// mount of `id` itself was open.
    ///
    /// Retiring is unconditional. Several holders of one archive that all
    /// notice a change should call [`Self::refresh`], which retires a
    /// changed mount once, or each would throw away the other's new mount.
    pub fn retire(&self, id: &MountId) -> bool {
        let Ok(id) = canonical_mount(id) else {
            return false;
        };
        self.retire_inner(&id, None)
    }

    /// [`Self::retire`], only while the live entry of `id` is `serial`.
    fn retire_inner(&self, id: &MountId, serial: Option<u64>) -> bool {
        let mut remains = Remains::default();
        let was_open = {
            let mut st = self.inner.lock();
            let live = st.live.get(id).map(|e| e.serial);
            if serial.is_some() && live != serial {
                return false;
            }
            let within: Vec<MountId> = st
                .live
                .keys()
                .filter(|m| is_within(m, id))
                .cloned()
                .collect();
            for m in within {
                if let Some(e) = st.live.remove(&m) {
                    st.retired.insert(e.serial, (m, e));
                }
            }
            st.retire_opens(id);
            let cached = std::mem::take(&mut st.cache);
            for (m, c) in cached {
                if is_within(&m, id) {
                    remains.cached.push(c);
                } else {
                    st.cache.push_back((m, c));
                }
            }
            live.is_some()
        };
        self.inner.dispose(remains);
        was_open
    }

    /// Checks `lease` ([`Self::is_current`]) and, if a container on the way
    /// to it changed, retires the outermost changed one. `Ok(false)` means
    /// the lease shows an old version: mount its id again, once, for the
    /// present one and drop the old lease. Safe to call from every holder: a
    /// mount someone else already reopened is left alone, unless the
    /// container changed yet again since; then that one is retired too, and
    /// an open still in progress is only shared if what it read is current.
    ///
    /// For checks that nobody asked for (a file watch, say): an archive that
    /// did not hold still while it was opened is not read again for that
    /// alone ([`Self::refresh_asked`]).
    ///
    /// # Errors
    /// As [`Self::is_current`]; nothing is retired then.
    pub async fn refresh(&self, lease: &MountLease) -> Result<bool> {
        self.refresh_inner(lease, false).await
    }

    /// [`Self::refresh`] because the user asked for it: a mount whose
    /// container did not hold still while it was opened is retired too, even
    /// if the container is now as it was found. No job reads from such a one
    /// ([`super::Vfs::pinned`]).
    ///
    /// # Errors
    /// As for [`Self::refresh`].
    pub async fn refresh_asked(&self, lease: &MountLease) -> Result<bool> {
        let current = self.refresh_inner(lease, false).await?;
        Ok(!self.retire_unsettled(&lease.id) && current)
    }

    /// [`Self::refresh_asked`] for a job: a server is asked anew
    /// ([`FileSystem::stat_fresh`]).
    pub(super) async fn refresh_for_job(&self, lease: &MountLease) -> Result<bool> {
        let current = self.refresh_inner(lease, true).await?;
        Ok(!self.retire_unsettled(&lease.id) && current)
    }

    /// Retires what is live of `id` and the archives around it from the
    /// outermost one that did not hold still while it was opened.
    fn retire_unsettled(&self, id: &MountId) -> bool {
        let live = outwards(id).find_map(|m| self.inner.lease_live(m, "check"));
        let unsettled = live.and_then(|lease| lease.unsettled());
        unsettled.is_some_and(|(id, serial)| self.retire_inner(&id, Some(serial)))
    }

    async fn refresh_inner(&self, lease: &MountLease, fresh: bool) -> Result<bool> {
        match self.freshness(lease, false, fresh).await? {
            Freshness::Current => return Ok(true),
            Freshness::Changed { id, serial } => {
                self.retire_inner(&id, Some(serial));
            }
            Freshness::Retired => {
                // Opens at work first: one that ends before the look at the
                // live mounts is among those, one that ends later sees this.
                {
                    let st = self.inner.lock();
                    for gate in outwards(&lease.id).filter_map(|m| st.opening.get(m)) {
                        gate.recheck.store(true, Ordering::SeqCst);
                    }
                }
                self.retire_changed(outwards(&lease.id), false, fresh)
                    .await?;
            }
        }
        Ok(false)
    }

    /// Checks the first of `ids` (innermost first) that is live, and
    /// retires the outermost container on the way to it that changed.
    /// `only_read` and `fresh` as for [`Self::freshness`].
    async fn retire_changed(
        &self,
        mut ids: impl Iterator<Item = &MountId> + Send,
        only_read: bool,
        fresh: bool,
    ) -> Result<()> {
        if let Some(lease) = ids.find_map(|m| self.inner.lease_live(m, "check"))
            && let Freshness::Changed { id, serial } =
                self.freshness(&lease, only_read, fresh).await?
        {
            self.retire_inner(&id, Some(serial));
        }
        Ok(())
    }

    /// Compares the containers on the way to `lease` with what was opened;
    /// with `only_read`, only those that reads through it still open: not
    /// one that was copied, nor anything around that. `fresh`: with
    /// [`FileSystem::stat_fresh`].
    async fn freshness(
        &self,
        lease: &MountLease,
        only_read: bool,
        fresh: bool,
    ) -> Result<Freshness> {
        if is_ui_thread() {
            return Err(fatal(
                "archives are checked on the core runtime, never on the UI thread".to_string(),
            ));
        }
        let _busy = lease
            .counted
            .then(|| self.inner.busy.begin(&lease.id, Work::Check));
        // The levels from `lease` outwards. `lease` holds its entry, which
        // holds its parent's, so all of them stay while it is borrowed.
        let mut levels: Vec<(MountId, u64, _, _, _)> = Vec::new();
        {
            let st = self.inner.lock();
            let mut at = lease;
            while at.counted {
                let Some(entry) = st.entry(&at.id, at.serial) else {
                    return Ok(Freshness::Retired);
                };
                if st.retired.contains_key(&at.serial) {
                    // A live mount on a retired one, which retiring rules
                    // out: should it happen all the same, that one has to
                    // go, or its id would show the old version for good.
                    return Ok(match levels.pop() {
                        Some((id, serial, ..)) => Freshness::Changed { id, serial },
                        None => Freshness::Retired,
                    });
                }
                if only_read && entry.spill.is_some() {
                    break;
                }
                let container = at
                    .id
                    .parent()
                    .expect("a counted lease is on a nested mount");
                levels.push((
                    at.id.clone(),
                    at.serial,
                    entry.fingerprint,
                    entry.parent.fs().clone(),
                    container.clone(),
                ));
                at = &entry.parent;
            }
        }
        // Outermost first: below a changed container nothing means much.
        for (id, serial, opened, fs, container) in levels.into_iter().rev() {
            let meta = match fresh {
                true => fs.stat_fresh(&container).await?,
                false => fs.stat(&container, true).await?,
            };
            if !opened.matches(&meta) {
                return Ok(Freshness::Changed { id, serial });
            }
        }
        Ok(Freshness::Current)
    }

    /// Copies the container to a spill file, first dropping the spill
    /// copies of cached indexes if the budget or the disk is short.
    ///
    /// Nobody looks at the container again once there is a copy, so the
    /// copy has to be of one version: fails with `Retryable` if the
    /// container is not the one of `found`, or changed while it was read.
    /// `settled` becomes false if it never holds still, so that nothing can
    /// be said.
    async fn spill_copy(
        &self,
        parent: &MountLease,
        path: &VPath,
        found: &Fingerprint,
        options: &MountOptions,
        settled: &mut bool,
    ) -> Result<Arc<SpillFile>> {
        let fs = parent.fs();
        let area = &self.inner.spill;
        let size = found.size;
        let reservation = match area.reserve(size).await? {
            Ok(r) => r,
            Err(_) => {
                self.drop_cached_spills().await?;
                match area.reserve(size).await? {
                    Ok(r) => r,
                    Err(short) if short.disk => {
                        return Err(Box::new(
                            VfsError::new(
                                ErrorKind::Space,
                                format!(
                                    "this container must be copied locally to be opened, but \
                                     the disk for local copies is nearly full: its {} bytes \
                                     do not fit into the {} that may be used",
                                    short.needed, short.limit
                                ),
                            )
                            .with_path(path.clone()),
                        ));
                    }
                    Err(short) => {
                        return Err(Box::new(
                            VfsError::new(
                                ErrorKind::Space,
                                format!(
                                    "this container must be copied locally to be opened, but \
                                     its {} bytes do not fit: {} of the {}-byte allowance for \
                                     local copies are in use",
                                    short.needed, short.used, short.limit
                                ),
                            )
                            .with_path(path.clone()),
                        ));
                    }
                }
            }
        };
        let changed = || {
            Box::new(
                VfsError::new(
                    ErrorKind::Retryable,
                    "the archive was changed while it was being opened; open it again once \
                     nothing writes to it",
                )
                .with_path(path.clone()),
            )
        };
        let opened = match fs.open_regular_with_metadata(path).await {
            // It never holds still. That is good enough to look at, but
            // nobody can say of which version the copy is.
            Err(e) if e.kind().is_retryable() => {
                let reader = fs.open_regular(path).await?;
                reader.map(|r| (r, None))
            }
            opened => opened?.map(|(r, meta)| (r, Some(meta))),
        };
        let Some((reader, meta)) = opened else {
            return Err(Box::new(
                VfsError::new(
                    ErrorKind::Retryable,
                    "the archive is no longer a regular file; open it again",
                )
                .with_path(path.clone()),
            ));
        };
        if meta.as_ref().is_some_and(|m| !found.matches(m)) {
            return Err(changed());
        }
        let (cancel, progress) = (&options.cancel, options.progress.as_ref());
        let copy = area
            .spill(reservation, reader, path, size, cancel, progress)
            .await?;
        if meta.is_none() {
            *settled = false;
        } else if !is_unchanged(parent, path, found).await? {
            return Err(changed());
        }
        Ok(copy)
    }

    /// Deletes the spill copies held only by cached indexes (the indexes
    /// stay cached and are re-spilled on reuse), and waits until the files
    /// are gone, so a retried reservation sees the space.
    async fn drop_cached_spills(&self) -> Result<()> {
        let spills: Vec<Arc<SpillFile>> = {
            let mut st = self.inner.lock();
            st.cache
                .iter_mut()
                .filter_map(|(_, c)| c.spill.take())
                .collect()
        };
        self.drop_spills(spills).await
    }

    /// Closes `spills` on the blocking pool and waits for it: they have no
    /// name, so that frees their space.
    async fn drop_spills(&self, spills: Vec<Arc<SpillFile>>) -> Result<()> {
        if spills.is_empty() {
            return Ok(());
        }
        spill::blocking(self.inner.spill.handle(), move || {
            drop(spills);
            Ok(())
        })
        .await
    }

    fn source(
        &self,
        id: &MountId,
        parent_fs: &Arc<dyn FileSystem>,
        parent: &VPath,
        size: u64,
        spill: Option<&SpillFile>,
        options: &MountOptions,
    ) -> Result<MountSource> {
        let mut options = options.clone();
        options.scratch = super::scratch::ScratchSpace::of(self.inner.spill.clone());
        options.background = self.inner.config.background;
        if options.secrets.is_none() {
            options.secrets = self.inner.secret_source().clone();
        }
        let options = &options;
        let confidential = parent_fs.content_traits(parent).confidential;
        Ok(match spill {
            Some(file) => {
                let (fs, path) = file.source();
                MountSource {
                    id: id.clone(),
                    fs,
                    path,
                    size,
                    spilled: true,
                    confidential,
                    options: options.clone(),
                }
            }
            None => MountSource {
                id: id.clone(),
                fs: parent_fs.clone(),
                path: parent.clone(),
                size,
                spilled: false,
                confidential,
                options: options.clone(),
            },
        })
    }

    /// Removes and returns the cached index for `id` if it still matches
    /// the container; disposes of a stale one.
    fn take_cached(&self, id: &MountId, current: &Fingerprint) -> Option<CachedIndex> {
        let mut remains = Remains::default();
        let found = {
            let mut st = self.inner.lock();
            let pos = st.cache.iter().position(|(cid, _)| cid == id)?;
            let (_, entry) = st.cache.remove(pos).expect("position is in range");
            if entry.fingerprint.reusable_for(current) {
                Some(entry)
            } else {
                remains.cached.push(entry);
                None
            }
        };
        self.inner.dispose(remains);
        found
    }

    /// The open mounts, retired ones included, shallowest first. In a debug
    /// build each entry names the holders of its leases; the binary prints
    /// this at exit as a leak report (anything but an empty list there is a
    /// lease never dropped).
    pub fn live(&self) -> Vec<LiveMount> {
        let st = self.inner.lock();
        let live = st.live.iter().map(|(id, e)| (id, e, false));
        let retired = st.retired.values().map(|(id, e)| (id, e, true));
        let mut out: Vec<(u64, LiveMount)> = live
            .chain(retired)
            .map(|(id, e, retired)| {
                let mount = LiveMount {
                    id: id.clone(),
                    leases: e.refs,
                    spilled: e.spill.is_some(),
                    retired,
                    #[cfg(debug_assertions)]
                    holders: e.holders.values().copied().collect(),
                    #[cfg(not(debug_assertions))]
                    holders: Vec::new(),
                };
                (e.serial, mount)
            })
            .collect();
        drop(st);
        out.sort_by_key(|(serial, m)| (m.id.depth(), format!("{:?}", m.id), *serial));
        out.into_iter().map(|(_, m)| m).collect()
    }

    /// The opens and checks (`is_current`, `refresh`) in progress, one
    /// entry per container: what may have a container file open without a
    /// lease in [`Self::live`] to show for it. An open abandoned by its
    /// caller is counted until its parse has let go of the file. An archive
    /// inside an archive is an entry of its own; compare the outermost
    /// container (`MountId::parent`, repeatedly) to find what is on a drive.
    ///
    /// An open that ends well is in `live` before it leaves this list, so
    /// ask this first and `live` second to miss nothing.
    pub fn busy(&self) -> Vec<BusyMount> {
        self.inner.busy.list()
    }

    /// Waits until no open or check is in progress on a mount `on` picks
    /// (see [`Self::busy`]), e.g. before unmounting the drive the container
    /// is on. Does not keep new ones from starting, and an open waiting for
    /// a password lasts until it is answered: cancel those
    /// ([`MountOptions::cancel`]) or put a timeout around this.
    pub async fn idle(&self, on: impl Fn(&MountId) -> bool) {
        self.inner.busy.idle(on).await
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
            // Of one inside another archive only the outermost, which is a
            // file on disk: a name out of an archive can be encrypted.
            let location = match m.id.parent() {
                None => format!("{:?}", m.id),
                Some(p) if p.mount().parent().is_none() => format!("{}:{p}", m.id.scheme()),
                Some(p) => {
                    let mut outer = p;
                    while let Some(around) = outer.mount().parent() {
                        outer = around;
                    }
                    format!("{}: inside {outer}", m.id.scheme())
                }
            };
            out.push_str(&format!(
                "\n  {location}{} ({} lease(s): {})",
                if m.retired { ", retired" } else { "" },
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

    /// The memory they take, as their providers estimate it.
    pub fn cached_index_bytes(&self) -> u64 {
        self.inner.lock().cached_bytes()
    }

    /// Bytes of spill files (and spills in progress) of this table.
    pub fn spill_bytes(&self) -> u64 {
        self.inner.spill.bytes_in_use()
    }

    /// Finishes teardowns deferred because they happened on the UI thread
    /// with no runtime to hand them to. Called at the start of every
    /// [`Self::mount_with`]; a no-op on the UI thread.
    pub fn reap(&self) {
        if is_ui_thread() {
            return;
        }
        let dead = std::mem::take(&mut self.inner.lock().graveyard);
        drop(dead);
    }

    /// Removes leftover spill files of this host's instances that are no
    /// longer running. Call once at startup; blocking, so from the blocking
    /// pool.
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

    /// Forgets the passwords of the table's secret source, drops the index
    /// cache and removes this instance's spill directory.
    /// For shutdown, from the blocking pool. Live mounts keep reading from
    /// their spill files, which have no name and go when closed.
    pub fn shutdown(&self) {
        let secrets = self.inner.secret_source().take();
        if let Some(s) = secrets {
            s.clear();
        }
        let cache = std::mem::take(&mut self.inner.lock().cache);
        drop(cache);
        self.reap();
        self.inner.spill.remove_instance();
    }
}

/// Whether the container at `path`, read through `parent`, is still the one
/// `found` was taken of, and the file on disk around it still the one that
/// `parent` was opened from. Gone is changed.
async fn is_unchanged(parent: &MountLease, path: &VPath, found: &Fingerprint) -> Result<bool> {
    let now = parent.fs().stat_fresh(path).await;
    let same = match now {
        Ok(now) if found.matches(&now) => parent.still_reads_what_was_opened().await,
        Ok(_) => Ok(false),
        Err(e) => Err(e),
    };
    match same {
        Err(e) if is_gone(&e) => Ok(false),
        same => same,
    }
}

/// Whether a container that cannot be looked at because of `e` is no longer
/// there. (A file where a folder on the way to it was is a `Conflict`.)
pub(super) fn is_gone(e: &VfsError) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::Conflict)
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
    /// `None` only while dropping.
    fs: Option<Arc<dyn FileSystem>>,
    /// The entry this lease counts on ([`LiveEntry::serial`]).
    serial: u64,
    lease_id: u64,
    holder: &'static str,
    hidden: u64,
    counted: bool,
}

/// See [`MountLease::look`]. It keeps no mount open.
pub(super) struct Look {
    /// The drive's, not an archive's.
    fs: Arc<dyn FileSystem>,
    pub(super) path: VPath,
    was: Fingerprint,
    id: MountId,
    busy: Arc<Busy>,
}

impl Look {
    pub(super) async fn is_the_same(&self) -> Result<bool> {
        let _busy = self.busy.begin(&self.id, Work::Check);
        Ok(self.was.matches(&self.fs.stat_fresh(&self.path).await?))
    }
}

impl MountLease {
    /// The mount this lease keeps open (canonical).
    pub fn id(&self) -> &MountId {
        &self.id
    }

    /// The filesystem serving the mount.
    ///
    /// **The `Arc` is not a lease.** A clone of it kept after this lease is
    /// dropped keeps the backend object alive but not the mount: the table
    /// considers it torn down, a new open builds a second backend, and its
    /// spill file may already be gone. Keep the lease for as long as the
    /// filesystem is used, and do not clone the `Arc` out of it.
    pub fn fs(&self) -> &Arc<dyn FileSystem> {
        self.fs.as_ref().expect("a lease has its filesystem")
    }

    /// How many of the container's members the mount does not show: their
    /// names are unsafe (`../x`, `/etc/x`, ...), or another member of the
    /// same name replaced them. 0 for a root mount.
    pub fn hidden_members(&self) -> u64 {
        self.hidden
    }

    /// Which file on disk this mount was read from, as it was then; for an
    /// archive inside others the outermost one's file, which decides
    /// everything nested in it. What is read through this lease comes from
    /// that file or fails; if the file was being changed while it was
    /// opened that is not certain, and a job is refused it
    /// ([`super::Vfs::pinned`]). `None` for a root mount. No I/O.
    pub fn container(&self) -> Option<ContainerStamp> {
        let st = self.inner.lock();
        let (id, entry) = self.levels(&st).last()?;
        let was = &entry.fingerprint;
        Some(ContainerStamp {
            path: id.parent()?.clone(),
            size: was.size,
            dev: was.dev,
            ino: was.ino,
            created: entry.created,
            modified: was.modified,
            changed: was
                .changed
                .filter(|t| *t != Timestamp::EPOCH && entry.settled && !was.drifts),
        })
    }

    /// The entries of this mount and those around it, innermost first.
    fn levels<'a>(&'a self, st: &'a State) -> impl Iterator<Item = (&'a MountId, &'a LiveEntry)> {
        let entry = move |lease: &'a MountLease| {
            let entry = lease.counted.then(|| st.entry(&lease.id, lease.serial))??;
            Some((&lease.id, entry))
        };
        std::iter::successors(entry(self), move |(_, e)| entry(&e.parent))
    }

    /// New leases on the archives around this one, on the very mounts it
    /// reads through, retired or not.
    pub(super) fn around(&self) -> Vec<MountLease> {
        let mut st = self.inner.lock();
        let which: Vec<(MountId, u64)> = self
            .levels(&st)
            .skip(1)
            .map(|(id, e)| (id.clone(), e.serial))
            .collect();
        which
            .iter()
            .filter_map(|(id, serial)| self.inner.lease_entry(&mut st, id, *serial, self.holder))
            .collect()
    }

    /// For an archive on disk that is read in place: its file, kept open;
    /// `None` where files have no numbers (remote drives), and for a copy.
    ///
    /// # Errors
    /// Those of the open, and `NotFound` if the file is another by now.
    pub(super) async fn hold_open(&self) -> Result<Option<Box<dyn crate::AsyncReadSeek>>> {
        let (fs, path, was) = {
            let st = self.inner.lock();
            let Some((id, entry)) = self.levels(&st).next() else {
                return Ok(None);
            };
            if entry.spill.is_some() || entry.fingerprint.ino.is_none() {
                return Ok(None);
            }
            let path = id.parent().expect("a nested mount has a container");
            (entry.parent.fs().clone(), path.clone(), entry.fingerprint)
        };
        match fs.open_regular_with_metadata(&path).await? {
            Some((file, now)) if was.matches(&now) => Ok(Some(file)),
            _ => Err(Box::new(
                VfsError::new(ErrorKind::NotFound, "the archive was changed").with_path(path),
            )),
        }
    }

    /// The outermost archive on the way to this mount, itself included,
    /// whose file did not hold still while it was opened.
    pub(super) fn unsettled(&self) -> Option<(MountId, u64)> {
        let st = self.inner.lock();
        let moved = self.levels(&st).filter(|(_, e)| !e.settled).last();
        moved.map(|(id, e)| (id.clone(), e.serial))
    }

    pub(super) fn is_of(&self, table: &MountTable) -> bool {
        Arc::ptr_eq(&self.inner, &table.inner)
    }

    pub(super) fn is_same_mount(&self, other: &MountLease) -> bool {
        self.counted == other.counted && self.serial == other.serial && self.id == other.id
    }

    /// Whether the file on disk that reads through this lease go to is the
    /// one that was opened, whether or not the mount was retired. One
    /// [`FileSystem::stat_fresh`], none if a copy of it is read, which was
    /// compared when it was made ([`MountTable::spill_copy`]). What is inside it cannot
    /// change: this lease holds the mounts around its own.
    ///
    /// # Errors
    /// Those of the `stat`.
    pub(super) async fn still_reads_what_was_opened(&self) -> Result<bool> {
        match self.look() {
            Some(look) => look.is_the_same().await,
            None => Ok(true),
        }
    }

    /// Marks the archive as not closed yet ([`MountTable::busy`]), also
    /// without this lease.
    pub(super) fn busy(&self) -> super::BusyGuard {
        self.inner.busy.begin(&self.id, Work::Check)
    }

    /// The same for later, without this lease; `None` if there is nothing to
    /// look at. No I/O.
    pub(super) fn look(&self) -> Option<Look> {
        let st = self.inner.lock();
        if self.levels(&st).any(|(_, e)| e.spill.is_some()) {
            return None;
        }
        let (id, entry) = self.levels(&st).last()?;
        Some(Look {
            fs: entry.parent.fs().clone(),
            path: id.parent()?.clone(),
            was: entry.fingerprint,
            id: self.id.clone(),
            busy: self.inner.busy.clone(),
        })
    }

    /// Lets go of the mount. No I/O if what is returned goes elsewhere.
    fn let_go(&mut self) -> Remains {
        self.counted = false;
        let fs = self.fs.take();
        self.inner.release(&self.id, self.serial, self.lease_id, fs)
    }

    /// Lets go of the mount, and with the last lease of those around it, at
    /// once and without I/O. What is returned closes their files when it is
    /// dropped.
    pub(super) fn close(self) -> impl Send + 'static {
        let mut left = Vec::new();
        let mut lease = self;
        while lease.counted {
            let mut remains = lease.let_go();
            let around = match remains.entries.first_mut() {
                // (This lease is an empty shell by now.)
                Some(entry) => std::mem::replace(&mut entry.parent, lease),
                None => break,
            };
            left.push(remains);
            lease = around;
        }
        left
    }

    /// The label this lease was taken with.
    pub fn holder(&self) -> &'static str {
        self.holder
    }

    /// A new lease on the same mount under another label (a tab handing a
    /// directory to a job): the very same one, even once it is retired.
    pub fn clone_as(&self, holder: &'static str) -> MountLease {
        if !self.counted {
            return MountLease {
                inner: self.inner.clone(),
                id: self.id.clone(),
                fs: self.fs.clone(),
                serial: 0,
                lease_id: 0,
                holder,
                hidden: 0,
                counted: false,
            };
        }
        self.inner
            .lease_entry(&mut self.inner.lock(), &self.id, self.serial, holder)
            .expect("an entry with a lease on it exists")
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
            let remains = self.let_go();
            // Dropping the entry drops its parent lease, which comes here for
            // the parent.
            self.inner.dispose(remains);
        } else if let Some(fs) = self.fs.take() {
            self.inner.release_root(&self.id, fs);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TypedProvider;
    use crate::memfs::MemFs;

    /// Every container holds the same tree.
    struct Same(MemFs);

    #[async_trait::async_trait]
    impl TypedProvider for Same {
        type Index = ();

        fn scheme(&self) -> &'static str {
            "zip"
        }

        async fn open_index(&self, _: &MountSource) -> Result<Arc<()>> {
            Ok(Arc::new(()))
        }

        fn hidden_members(&self, _: &()) -> u64 {
            0
        }

        fn index_bytes(&self, _: &()) -> u64 {
            0
        }

        fn index_confidential(&self, _: &()) -> bool {
            false
        }

        fn instantiate(&self, _: MountSource, _: Arc<()>) -> Result<Arc<dyn FileSystem>> {
            Ok(Arc::new(self.0.clone()))
        }
    }

    /// Retiring never leaves a live mount on a retired one. Should it, the
    /// next refresh puts it right instead of saying "old" for ever.
    #[tokio::test]
    async fn a_live_mount_on_a_retired_one_goes_with_the_next_refresh() {
        let mem = MemFs::new();
        mem.put("/a.zip", b"zip");
        let table = MountTable::new(MountTableConfig {
            spill_root: None,
            ..MountTableConfig::default()
        });
        table.register_root(MountId::local(), Arc::new(mem.clone()));
        table.register_provider(Arc::new(Same(mem))).unwrap();
        let nested = |parent: VPath| MountId::Nested {
            scheme: Scheme::new("zip").unwrap(),
            parent: Arc::new(parent),
        };
        let file = duet_types::UnixPathBuf::new("/a.zip").unwrap();
        let outer = nested(VPath::local(file.clone()));
        let inner = nested(VPath::new(outer.clone(), file));
        let old = table.mount(&inner, "tab").await.unwrap();
        assert!(table.refresh(&old).await.unwrap());
        {
            let mut st = table.inner.lock();
            let e = st.live.remove(&outer).unwrap();
            st.retired.insert(e.serial, (outer.clone(), e));
        }
        assert!(!table.is_current(&old).await.unwrap());
        assert!(!table.refresh(&old).await.unwrap());
        let new = table.mount(&inner, "tab").await.unwrap();
        assert_ne!(new.serial, old.serial);
        assert!(table.refresh(&new).await.unwrap());
    }
}
