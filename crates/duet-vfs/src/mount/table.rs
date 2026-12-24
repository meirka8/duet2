//! `MountTable` — which filesystem serves each [`MountId`], and for how
//! long.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use duet_types::{Caps, ErrorKind, MountId, Result, Scheme, Timestamp, VPath, VfsError};
use tokio::runtime::Handle;

use super::canon::canonical_mount;
use super::provider::{MountOptions, MountProvider, MountSource, ParsedIndex, SecretSource};
use super::spill::{self, SpillArea, SpillFile};
use super::verify;
use crate::FileSystem;
use crate::local::is_ui_thread;

/// Default for `vfs.max_nesting`: how many mounts deep a path may go
/// (`zip:` in `file:` is 1). FR-VFS-05.
pub const DEFAULT_MAX_NESTING: usize = 5;

/// Default number of torn-down archive indexes kept for cheap re-entry.
pub const DEFAULT_INDEX_CACHE: usize = 8;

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
    /// Where containers on a parent that cannot seek cheaply are copied
    /// (`$XDG_CACHE_HOME/duet/mounts` by default; `None` disables spilling).
    pub spill_root: Option<PathBuf>,
    /// Byte budget for all spill files of this table together. `None`: a
    /// tenth of the cache volume. A spill also never leaves less than a
    /// twentieth of the volume free.
    pub spill_budget: Option<u64>,
}

impl Default for MountTableConfig {
    fn default() -> Self {
        MountTableConfig {
            max_nesting: DEFAULT_MAX_NESTING,
            index_cache: DEFAULT_INDEX_CACHE,
            spill_root: spill::default_spill_root(),
            spill_budget: None,
        }
    }
}

/// What identifies one version of a container file: if any of it changed,
/// a cached index is stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    size: u64,
    modified: Option<Timestamp>,
    dev: Option<u64>,
    ino: Option<u64>,
}

impl Fingerprint {
    /// Reuse needs a modification time with sub-second precision: with
    /// whole seconds (FAT, many remote protocols, `nanos == 0`) an archive
    /// rewritten twice in one second at the same size would look
    /// unchanged. (`Metadata` carries no ctime; dev/ino catch a file
    /// replaced by rename.)
    fn reusable_for(&self, current: &Fingerprint) -> bool {
        matches!(self.modified, Some(t) if t.nanos != 0) && self == current
    }
}

struct LiveEntry {
    fs: Arc<dyn FileSystem>,
    refs: usize,
    /// The child's own lease on its parent mount. Never read: dropping the
    /// entry drops it, which may in turn tear the parent down.
    _parent: Option<MountLease>,
    spill: Option<Arc<SpillFile>>,
    /// Decrypted content: `spill` and `index` go with the last lease.
    confidential: bool,
    index: ParsedIndex,
    fingerprint: Fingerprint,
    /// Lease id -> holder label, for the leak report. Debug builds only.
    #[cfg(debug_assertions)]
    holders: std::collections::BTreeMap<u64, &'static str>,
}

struct CachedIndex {
    index: ParsedIndex,
    fingerprint: Fingerprint,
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
    /// The last lease's own reference: it may be the one that closes the
    /// spill copy.
    fs: Option<Arc<dyn FileSystem>>,
}

#[derive(Default)]
struct State {
    roots: HashMap<MountId, Arc<dyn FileSystem>>,
    providers: HashMap<String, Arc<dyn MountProvider>>,
    live: HashMap<MountId, LiveEntry>,
    /// Most recently torn down first.
    cache: VecDeque<(MountId, CachedIndex)>,
    /// One open at a time per mount (single flight).
    opening: HashMap<MountId, Arc<tokio::sync::Mutex<()>>>,
    /// Teardowns that happened on the UI thread without a runtime to hand
    /// them to, waiting for [`MountTable::reap`].
    graveyard: Vec<Remains>,
    next_lease: u64,
}

impl State {
    /// Trims the cache to `cap`, evicting spill-bearing entries before
    /// others, oldest first.
    fn trim_cache(&mut self, cap: usize, out: &mut Remains) {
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
            fs: Some(fs),
            lease_id,
            holder,
            counted: true,
        })
    }

    /// `fs` is the lease's own reference. While the entry is live it holds
    /// another one, so dropping `fs` under the lock closes nothing.
    fn release(&self, id: &MountId, lease_id: u64, fs: Option<Arc<dyn FileSystem>>) {
        let mut remains = Remains::default();
        {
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
                drop(fs);
                return;
            }
            remains.fs = fs;
            let entry = st.live.remove(id).expect("checked above");
            // An index of decrypted content is content too: names, and for
            // a compressed tar pieces of the data.
            if self.config.index_cache > 0 && !entry.confidential {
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
                        spilled: entry.spill.is_some(),
                        spill: entry.spill.clone(),
                    },
                ));
                st.trim_cache(self.config.index_cache, &mut remains);
            }
            remains.entries.push(entry);
        }
        // Outside the lock: dropping the entry drops its parent lease,
        // which re-enters `release` for the parent.
        self.dispose(remains);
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
        ));
        MountTable {
            inner: Arc::new(Inner {
                config,
                state: Mutex::new(State::default()),
                spill,
                handle,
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
        self.inner.lock().roots.insert(id, fs);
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
            lease_id: 0,
            holder,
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
            if let Some(lease) = self.inner.lease_live(id, holder) {
                return Ok(lease);
            }

            // Single flight: one open per mount at a time; later callers
            // find it live once the first finishes.
            let gate = self
                .inner
                .lock()
                .opening
                .entry(id.clone())
                .or_default()
                .clone();
            let result = {
                let _turn = gate.lock().await;
                match self.inner.lease_live(id, holder) {
                    Some(lease) => Ok(lease),
                    None => self.open(id, scheme, parent, holder, options).await,
                }
            };
            {
                let mut st = self.inner.lock();
                if Arc::strong_count(&gate) <= 2 {
                    st.opening.remove(id);
                }
            }
            result
        })
    }

    async fn open(
        &self,
        id: &MountId,
        scheme: &Scheme,
        parent: &VPath,
        holder: &'static str,
        options: &MountOptions,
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
        let meta = parent_fs.stat(parent, true).await?;
        if !meta.kind.is_file() {
            return Err(with_parent(VfsError::new(
                ErrorKind::Conflict,
                format!("cannot open as '{scheme}:': not a regular file"),
            )));
        }
        let fingerprint = Fingerprint {
            size: meta.size,
            modified: meta.modified,
            dev: meta.dev,
            ino: meta.ino,
        };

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
        let mut reused: Option<(ParsedIndex, Option<Arc<SpillFile>>)> = None;
        if let Some(c) = self.take_cached(id, &fingerprint)
            && provider.accepts_index(&c.index)
        {
            let spill = match c.spill {
                Some(s) => Some(s),
                None if c.spilled || must_spill => Some(
                    self.spill_copy(&parent_fs, parent, meta.size, &options.cancel)
                        .await?,
                ),
                None => None,
            };
            let src = self.source(id, &parent_fs, parent, meta.size, spill.as_deref(), options)?;
            if provider.revalidate(&src, &c.index).await? {
                reused = Some((c.index, spill));
            } else {
                // The old copy goes before a fresh one is reserved.
                drop(src);
                self.drop_spills(spill.into_iter().collect()).await?;
            }
        }
        let (index, spill, src) = match reused {
            Some((index, spill)) => {
                let src =
                    self.source(id, &parent_fs, parent, meta.size, spill.as_deref(), options)?;
                (index, spill, src)
            }
            None => {
                let spill = if must_spill {
                    Some(
                        self.spill_copy(&parent_fs, parent, meta.size, &options.cancel)
                            .await?,
                    )
                } else {
                    None
                };
                let src =
                    self.source(id, &parent_fs, parent, meta.size, spill.as_deref(), options)?;
                options.cancel.check()?;
                let index = provider.open_index(&src).await?;
                (index, spill, src)
            }
        };
        let fs = provider.instantiate(src, index.clone())?;

        let mut st = self.inner.lock();
        let lease_id = st.next_lease;
        st.next_lease += 1;
        debug_assert!(!st.live.contains_key(id), "single flight broken for {id:?}");
        st.live.insert(
            id.clone(),
            LiveEntry {
                fs: fs.clone(),
                refs: 1,
                _parent: Some(parent_lease),
                spill,
                confidential: traits.confidential,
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
            fs: Some(fs),
            lease_id,
            holder,
            counted: true,
        })
    }

    /// Copies the container to a spill file, first dropping the spill
    /// copies of cached indexes if the budget or the disk is short.
    async fn spill_copy(
        &self,
        fs: &Arc<dyn FileSystem>,
        path: &VPath,
        size: u64,
        cancel: &super::provider::CancelToken,
    ) -> Result<Arc<SpillFile>> {
        let area = &self.inner.spill;
        let reservation = match area.reserve(size).await? {
            Ok(r) => r,
            Err(_) => {
                self.drop_cached_spills().await?;
                match area.reserve(size).await? {
                    Ok(r) => r,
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
        area.spill(reservation, fs.as_ref(), path, size, cancel)
            .await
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
    lease_id: u64,
    holder: &'static str,
    counted: bool,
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
            self.inner.release(&self.id, self.lease_id, self.fs.take());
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
