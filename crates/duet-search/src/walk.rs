// SPDX-License-Identifier: MIT
//! The traversal: a pool of worker threads draining one shared queue of
//! directories, matching every entry as it is listed, and streaming hits
//! to a sink as they are found.
//!
//! # Shape
//!
//! [`start`] spawns one coordinator thread, which spawns the workers
//! (scoped, so it joins them), sends a [`SearchEvent::Progress`] snapshot
//! every [`PROGRESS_INTERVAL`] while they run, and finally one
//! [`SearchEvent::Finished`]. Workers send [`SearchEvent::Hits`] batches
//! and (capped) [`SearchEvent::Error`]s straight to the sink. Plain
//! threads, not a Tokio or Rayon pool: the work is blocking `getdents`/
//! `read` from start to end, and a runtime-owned pool would keep a test's
//! runtime from shutting down while a search is still draining (the
//! viewer's worker documents the same trap).
//!
//! The queue is FIFO, so the tree is walked breadth-first: shallow hits
//! come first, and one huge, deep subtree cannot starve the rest.
//!
//! # Cost per entry
//!
//! An entry that does not match the name costs only its `getdents` record
//! (`d_type` gives the kind); `lstat` runs for name matches (their size,
//! date and mode go into the result) and for directories (their `(dev,
//! ino)` feeds loop detection and the mount checks). Content is only read
//! for regular files that passed every other test.
//!
//! # Mounts and loops
//!
//! Every directory's `(dev, ino)` goes into one visited set before it is
//! queued, so a symlink loop (with `follow_symlinks`), a bind mount of an
//! ancestor, or two overlapping roots never walk the same directory
//! twice. A directory without an inode number (0: some FUSE drivers give it
//! to all) goes in by its path with every symlink resolved: loops of symlinks
//! end there too, but what a bind mount shows again is walked again. (A
//! driver that follows links itself and gives no numbers would show a loop
//! as ordinary directories, down to the longest path; none is known.)
//!
//! Crossing into another filesystem is refused outright with
//! `one_filesystem`; otherwise it is allowed except into kernel pseudo-
//! filesystems (/proc, /sys, cgroups, debugfs, ...), which hold no user
//! files and can hang a reader. Searching *from* such a mount still
//! works -- only crossing into one is skipped.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs::{self, File, Metadata as StdMetadata};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use duet_types::{EntryKind, Metadata, MountId, Timestamp, VPath};

use crate::archives::{self, SkippedArchive};
use crate::content::FileVerdict;
use crate::spec::{CompiledSearch, KindFilter};

/// How often the coordinator reports progress while workers run.
pub const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
/// A worker flushes its pending hits at least this often...
const FLUSH_INTERVAL: Duration = Duration::from_millis(40);
/// ...or as soon as it has this many.
const FLUSH_COUNT: usize = 256;
/// Error events beyond this many are counted, not sent.
const MAX_ERROR_EVENTS: u64 = 100;

/// One found entry: where it is, and the same metadata a panel listing
/// would hold for it (kind, size, mtime, mode -- see
/// [`metadata_from_std`]).
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub place: Place,
    pub metadata: Metadata,
}

/// Where a hit is. What acts on one goes by this, never by
/// [`SearchHit::shown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Disk(PathBuf),
    Archive {
        /// The archive on disk that it is in, maybe in others in that.
        file: Arc<Path>,
        at: VPath,
    },
}

impl SearchHit {
    /// The path of an entry on disk.
    pub fn on_disk(&self) -> Option<&Path> {
        match &self.place {
            Place::Disk(path) => Some(path),
            Place::Archive { .. } => None,
        }
    }

    pub fn in_archive(&self) -> Option<&VPath> {
        match &self.place {
            Place::Disk(_) => None,
            Place::Archive { at, .. } => Some(at),
        }
    }

    /// The path to show. For an entry of an archive that is as if the
    /// archive was a folder, `/home/u/a.zip/docs/x`: there is no such file.
    pub fn shown(&self) -> Cow<'_, Path> {
        let (file, at) = match &self.place {
            Place::Disk(path) => return Cow::Borrowed(path),
            Place::Archive { file, at } => (file, at),
        };
        let mut inside = vec![at.inner()];
        let mut mount = at.mount();
        while let MountId::Nested { parent, .. } = mount
            && let MountId::Nested { .. } = parent.mount()
        {
            inside.push(parent.inner());
            mount = parent.mount();
        }
        let mut shown = file.to_path_buf();
        for path in inside.into_iter().rev() {
            shown.extend(path.components());
        }
        Cow::Owned(shown)
    }

    /// What it takes to keep it, but for what it shares with others.
    fn bytes(&self) -> u64 {
        let path = match &self.place {
            Place::Disk(path) => path.as_os_str().len(),
            Place::Archive { at, .. } => at.inner().as_str().len(),
        };
        let link = self.metadata.symlink_target.as_ref().map_or(0, String::len);
        (size_of::<SearchHit>() + path + link) as u64
    }
}

/// How much a search may find before it ends by itself
/// ([`SearchProgress::more`]): whoever shows the hits keeps them all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitLimits {
    pub count: u64,
    /// Of the hits in memory, their paths included.
    pub bytes: u64,
}

impl HitLimits {
    /// More than anybody reads, and what a desktop can spare.
    pub const DEFAULT: HitLimits = HitLimits {
        count: 1_000_000,
        bytes: 512 << 20,
    };
}

/// Counters, as of one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchProgress {
    pub dirs: u64,
    /// Entries examined (every name listed, matched or not).
    pub entries: u64,
    /// Content bytes read.
    pub bytes: u64,
    pub hits: u64,
    /// The search ended because it had found as much as it may
    /// ([`HitLimits`]): there may be more.
    pub more: bool,
    pub errors: u64,
    /// The directory a worker most recently started on.
    pub current: Option<PathBuf>,
    /// Archives opened, those inside others included.
    pub archives: u64,
    /// Archives left out, or searched in part.
    pub archives_skipped: u64,
    /// Archives found on disk so far whose search has not begun.
    pub archives_waiting: u64,
    /// The archive being searched, as [`SearchHit::shown`].
    pub archive: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub enum SearchEvent {
    Hits(Vec<SearchHit>),
    Progress(SearchProgress),
    /// A directory that could not be listed, or a file that could not be
    /// read. Only the first [`MAX_ERROR_EVENTS`] are sent.
    Error {
        path: PathBuf,
        message: String,
    },
    /// An archive that was left out, or searched in part. Of thousands, the
    /// last ones are only counted ([`SearchProgress::archives_skipped`]).
    ArchiveSkipped(SkippedArchive),
    Finished {
        progress: SearchProgress,
        elapsed: Duration,
        cancelled: bool,
    },
}

/// Where events go. Called from several threads at once.
pub type SearchSink = Arc<dyn Fn(SearchEvent) + Send + Sync>;

/// A running search. Dropping it cancels the search (without waiting:
/// the workers notice within one directory entry or one read).
pub struct SearchHandle {
    cancel: Arc<AtomicBool>,
}

impl SearchHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

impl Drop for SearchHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Starts `search` on a background coordinator thread.
pub fn start(search: CompiledSearch, sink: SearchSink) -> SearchHandle {
    let cancel = Arc::new(AtomicBool::new(false));
    let thread_cancel = cancel.clone();
    let spawned = std::thread::Builder::new()
        .name("duet-search".into())
        .spawn(move || {
            run(search, sink, thread_cancel);
        });
    if let Err(err) = spawned {
        tracing::error!(target: "duet_search", "could not start the search thread: {err}");
    }
    SearchHandle { cancel }
}

/// Runs `search` on the calling thread (plus its workers) and returns
/// when it is finished -- what [`start`]'s thread does; tests and
/// benchmarks call it directly. The final [`SearchEvent::Finished`] goes
/// to `sink` as well as being returned.
pub fn run(search: CompiledSearch, sink: SearchSink, cancel: Arc<AtomicBool>) -> SearchProgress {
    let started = Instant::now();
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(2, 8);
    let shared = Shared {
        queue: Mutex::new(Queue::default()),
        work: Condvar::new(),
        finished: Condvar::new(),
        visited: Mutex::default(),
        cancel,
        full: AtomicBool::new(false),
        stats: Stats::default(),
        current: Mutex::new(None),
        archive: Mutex::new(None),
        search,
        sink,
    };
    shared.seed_roots();

    std::thread::scope(|scope| {
        for ix in 0..threads {
            let shared = &shared;
            let spawned = std::thread::Builder::new()
                .name(format!("duet-search-{ix}"))
                .spawn_scoped(scope, move || Worker::new(shared).run());
            if let Err(err) = spawned {
                tracing::error!(target: "duet_search", "could not start search worker {ix}: {err}");
            }
        }
        let mut queue = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        while !queue.done {
            let (guard, timeout) = shared
                .finished
                .wait_timeout(queue, PROGRESS_INTERVAL)
                .unwrap_or_else(|e| e.into_inner());
            queue = guard;
            if !queue.done && timeout.timed_out() {
                drop(queue);
                (shared.sink)(SearchEvent::Progress(shared.snapshot()));
                queue = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            }
        }
    });

    let progress = shared.snapshot();
    (shared.sink)(SearchEvent::Finished {
        progress: progress.clone(),
        elapsed: started.elapsed(),
        cancelled: shared.cancel.load(Ordering::Relaxed),
    });
    progress
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<DirJob>,
    /// Taken up when no directory is waiting, one at a time.
    archives: VecDeque<ArchiveJob>,
    in_archive: bool,
    /// Workers currently processing a directory (and so possibly about
    /// to queue more) or an archive.
    active: usize,
    done: bool,
}

struct DirJob {
    path: PathBuf,
    depth: u32,
    dev: u64,
}

struct ArchiveJob {
    path: PathBuf,
    size: u64,
}

enum Job {
    Dir(DirJob),
    Archive(ArchiveJob),
}

/// What one directory turned up.
#[derive(Default)]
struct Turnup {
    dirs: Vec<DirJob>,
    archives: Vec<ArchiveJob>,
}

#[derive(Default)]
pub(crate) struct Stats {
    pub(crate) dirs: AtomicU64,
    pub(crate) entries: AtomicU64,
    pub(crate) bytes: AtomicU64,
    hits: AtomicU64,
    hit_bytes: AtomicU64,
    errors: AtomicU64,
    pub(crate) archives: AtomicU64,
    archives_skipped: AtomicU64,
}

/// Which directory it is, for the visited set (see "Mounts and loops").
#[derive(PartialEq, Eq, Hash)]
enum DirId {
    /// `(dev, ino)`
    Number(u64, u64),
    /// Without a number: its resolved path.
    Path(PathBuf),
}

impl DirId {
    fn of(path: &Path, meta: &StdMetadata) -> DirId {
        match inode_number(path, meta) {
            // (If it cannot be resolved it cannot be listed either, or is
            // gone by now.)
            0 => DirId::Path(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())),
            ino => DirId::Number(meta.dev(), ino),
        }
    }
}

#[cfg(not(test))]
fn inode_number(_: &Path, meta: &StdMetadata) -> u64 {
    meta.ino()
}

/// A drive without numbers, for tests: whatever is below a folder
/// `no-numbers`.
#[cfg(test)]
fn inode_number(path: &Path, meta: &StdMetadata) -> u64 {
    let numbered = path.iter().all(|name| name != "no-numbers");
    if numbered { meta.ino() } else { 0 }
}

pub(crate) struct Shared {
    queue: Mutex<Queue>,
    /// Signalled when work is queued or the walk is done.
    work: Condvar,
    /// Signalled when the walk is done (the coordinator waits on it).
    finished: Condvar,
    visited: Mutex<HashSet<DirId>>,
    pub(crate) cancel: Arc<AtomicBool>,
    /// The [`HitLimits`] are reached.
    full: AtomicBool,
    pub(crate) stats: Stats,
    current: Mutex<Option<PathBuf>>,
    archive: Mutex<Option<PathBuf>>,
    pub(crate) search: CompiledSearch,
    sink: SearchSink,
}

impl Shared {
    fn seed_roots(&self) {
        let mut pending = VecDeque::new();
        for root in &self.search.roots {
            // A root is followed even if it is a symlink: the user named it.
            match fs::metadata(root) {
                Ok(meta) if meta.is_dir() => {
                    if self.first_visit(root, &meta) {
                        pending.push_back(DirJob {
                            path: root.clone(),
                            depth: 0,
                            dev: meta.dev(),
                        });
                    }
                }
                Ok(_) => self.error(root, "not a directory".to_string()),
                Err(err) => self.error(root, err.to_string()),
            }
        }
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.pending = pending;
        queue.done = queue.pending.is_empty();
    }

    fn first_visit(&self, path: &Path, meta: &StdMetadata) -> bool {
        let id = DirId::of(path, meta);
        self.visited
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id)
    }

    fn error(&self, path: &Path, message: String) {
        let n = self.stats.errors.fetch_add(1, Ordering::Relaxed);
        if n < MAX_ERROR_EVENTS {
            (self.sink)(SearchEvent::Error {
                path: path.to_path_buf(),
                message,
            });
        }
    }

    pub(crate) fn set_archive(&self, path: Option<&Path>) {
        let mut archive = self.archive.lock().unwrap_or_else(|e| e.into_inner());
        *archive = path.map(Path::to_path_buf);
    }

    /// Counts it, and tells the sink of the first `most`.
    pub(crate) fn skipped(&self, archive: SkippedArchive, most: u64) {
        let n = self.stats.archives_skipped.fetch_add(1, Ordering::Relaxed);
        if n < most {
            (self.sink)(SearchEvent::ArchiveSkipped(archive));
        }
    }

    fn snapshot(&self) -> SearchProgress {
        let archive = self
            .archive
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // After that: the one being searched does not count as waiting.
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let archives_waiting = queue.archives.len() as u64;
        drop(queue);
        SearchProgress {
            archives: self.stats.archives.load(Ordering::Relaxed),
            archives_skipped: self.stats.archives_skipped.load(Ordering::Relaxed),
            archives_waiting,
            more: self.full.load(Ordering::Relaxed),
            archive,
            dirs: self.stats.dirs.load(Ordering::Relaxed),
            entries: self.stats.entries.load(Ordering::Relaxed),
            bytes: self.stats.bytes.load(Ordering::Relaxed),
            hits: self.stats.hits.load(Ordering::Relaxed),
            errors: self.stats.errors.load(Ordering::Relaxed),
            current: self
                .current
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        }
    }

    /// Whether to stop: because somebody said so, or enough was found.
    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.full.load(Ordering::Relaxed)
    }

    /// The next directory or archive, or `None` once there is nothing left (or the
    /// search was cancelled).
    fn next_job(&self) -> Option<Job> {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.cancelled() {
                queue.pending.clear();
                queue.archives.clear();
            }
            if let Some(job) = queue.pending.pop_front() {
                queue.active += 1;
                return Some(Job::Dir(job));
            }
            if !queue.in_archive
                && let Some(job) = queue.archives.pop_front()
            {
                queue.in_archive = true;
                queue.active += 1;
                return Some(Job::Archive(job));
            }
            if queue.active == 0 {
                queue.done = true;
                self.work.notify_all();
                self.finished.notify_all();
                return None;
            }
            queue = self.work.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Queues what one directory turned up and marks it finished.
    fn complete_dir(&self, found: Turnup) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if !self.cancelled() {
            queue.pending.extend(found.dirs);
            queue.archives.extend(found.archives);
        }
        self.complete(queue);
    }

    fn complete_archive(&self) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.in_archive = false;
        self.complete(queue);
    }

    fn complete(&self, mut queue: MutexGuard<'_, Queue>) {
        queue.active -= 1;
        if queue.pending.is_empty() && queue.archives.is_empty() && queue.active == 0 {
            queue.done = true;
            self.finished.notify_all();
        }
        self.work.notify_all();
    }
}

pub(crate) struct Worker<'a> {
    pub(crate) shared: &'a Shared,
    hits: Vec<SearchHit>,
    last_flush: Instant,
    /// Content-search window buffer, reused for every file.
    pub(crate) buf: Vec<u8>,
    numbers: FileNumbers,
}

impl<'a> Worker<'a> {
    fn new(shared: &'a Shared) -> Self {
        Self {
            shared,
            hits: Vec::new(),
            last_flush: Instant::now(),
            buf: Vec::new(),
            numbers: FileNumbers::default(),
        }
    }

    fn run(mut self) {
        while let Some(job) = self.shared.next_job() {
            match job {
                Job::Dir(job) => {
                    let found = self.process(&job);
                    self.flush();
                    self.shared.complete_dir(found);
                }
                Job::Archive(job) => {
                    if let Some(archives) = &self.shared.search.archives {
                        archives::search(&mut self, archives, &job.path, job.size);
                    }
                    self.flush();
                    self.shared.complete_archive();
                }
            }
        }
    }

    fn process(&mut self, job: &DirJob) -> Turnup {
        let shared = self.shared;
        let search = &shared.search;
        *shared.current.lock().unwrap_or_else(|e| e.into_inner()) = Some(job.path.clone());
        let entries = match fs::read_dir(&job.path) {
            Ok(entries) => entries,
            Err(err) => {
                shared.error(&job.path, err.to_string());
                return Turnup::default();
            }
        };
        shared.stats.dirs.fetch_add(1, Ordering::Relaxed);
        let descend = search.max_depth.is_none_or(|max| job.depth < max);
        let mut found = Turnup::default();

        for entry in entries {
            if shared.cancelled() {
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    shared.error(&job.path, err.to_string());
                    continue;
                }
            };
            shared.stats.entries.fetch_add(1, Ordering::Relaxed);
            let name = entry.file_name();
            let name_bytes = name.as_bytes();
            if !search.include_hidden && name_bytes.first() == Some(&b'.') {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            // The target's metadata, when a symlink is being followed.
            let followed = if file_type.is_symlink() && search.follow_symlinks {
                fs::metadata(&path).ok()
            } else {
                None
            };
            let is_dir = match &followed {
                Some(meta) => meta.is_dir(),
                None => file_type.is_dir(),
            };
            if is_dir && search.name.prunes_dir(name_bytes) {
                continue;
            }

            if is_dir && descend {
                let meta = match &followed {
                    Some(meta) => Ok(meta.clone()),
                    None => fs::symlink_metadata(&path),
                };
                match meta {
                    Ok(meta) => {
                        if self.may_enter(&path, &meta, job.dev) {
                            found.dirs.push(DirJob {
                                path: path.clone(),
                                depth: job.depth + 1,
                                dev: meta.dev(),
                            });
                        }
                    }
                    Err(err) => shared.error(&path, err.to_string()),
                }
            }

            if let Some(archives) = &search.archives
                && (followed.is_some() || file_type.is_file())
                && !search.name.excludes_archive(name_bytes)
                && archives.opens(&name.to_string_lossy())
                && let Some(meta) = followed
                    .clone()
                    .or_else(|| fs::symlink_metadata(&path).ok())
                && meta.is_file()
                && shared.first_visit(&path, &meta)
            {
                found.archives.push(ArchiveJob {
                    path: path.clone(),
                    size: meta.len(),
                });
            }

            let kind_ok = match search.kind {
                KindFilter::Any => true,
                KindFilter::FilesOnly => !is_dir,
                KindFilter::DirsOnly => is_dir,
            };
            if !kind_ok || !search.name.matches(name_bytes) {
                continue;
            }
            self.consider(path, followed);
        }
        found
    }

    /// Whether the walk may enter the directory at `path`.
    fn may_enter(&self, path: &Path, meta: &StdMetadata, parent_dev: u64) -> bool {
        let search = &self.shared.search;
        if meta.dev() != parent_dev {
            if search.one_filesystem {
                return false;
            }
            if is_pseudo_filesystem(path) {
                return false;
            }
        }
        self.shared.first_visit(path, meta)
    }

    /// Applies the metadata and content criteria to a name match.
    fn consider(&mut self, path: PathBuf, followed: Option<StdMetadata>) {
        let shared = self.shared;
        let search = &shared.search;
        let own = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) => {
                // Vanished between listing and stat: not an error worth
                // reporting, just not a result.
                if err.kind() != std::io::ErrorKind::NotFound {
                    shared.error(&path, err.to_string());
                }
                return;
            }
        };
        // Filters judge what the entry *is* -- the target, when following.
        let judged = followed.as_ref().unwrap_or(&own);
        if !search.admits(judged.is_dir(), judged.len(), Some(judged.mtime())) {
            return;
        }
        if let Some(content) = &search.content {
            if !judged.file_type().is_file() {
                return;
            }
            // O_NONBLOCK: a FIFO swapped in since the stat must not hang
            // the worker (it has no effect on a regular file).
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
                .open(&path);
            let mut file: File = match file {
                Ok(file) => file,
                Err(err) => {
                    shared.error(&path, err.to_string());
                    return;
                }
            };
            match content.check(&mut file, &mut self.buf, &shared.stats.bytes, &|| {
                shared.cancelled()
            }) {
                Ok(FileVerdict::Match) => {}
                Ok(FileVerdict::NoMatch | FileVerdict::Skipped) => return,
                Err(err) => {
                    shared.error(&path, err.to_string());
                    return;
                }
            }
        }
        let mut metadata = self.numbers.metadata(&path, &own);
        metadata.name_is_lossy = path.to_str().is_none();
        self.hit(
            SearchHit {
                metadata,
                place: Place::Disk(path),
            },
            0,
        );
    }

    /// `shared`: bytes kept along with this hit and later ones.
    pub(crate) fn hit(&mut self, hit: SearchHit, shared: u64) {
        let (stats, limits) = (&self.shared.stats, self.shared.search.limits);
        let bytes = hit.bytes() + shared;
        if stats.hit_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes > limits.bytes {
            self.shared.full.store(true, Ordering::Relaxed);
            return;
        }
        if stats.hits.fetch_add(1, Ordering::Relaxed) >= limits.count {
            stats.hits.fetch_sub(1, Ordering::Relaxed);
            self.shared.full.store(true, Ordering::Relaxed);
            return;
        }
        self.hits.push(hit);
        if self.hits.len() >= FLUSH_COUNT || self.last_flush.elapsed() >= FLUSH_INTERVAL {
            self.flush();
        }
    }

    /// Before something that takes a while, or may (`long`).
    pub(crate) fn flush_before(&mut self, long: bool) {
        if long || self.last_flush.elapsed() >= FLUSH_INTERVAL {
            self.flush();
        }
    }

    pub(crate) fn flush(&mut self) {
        self.last_flush = Instant::now();
        if !self.hits.is_empty() {
            (self.shared.sink)(SearchEvent::Hits(std::mem::take(&mut self.hits)));
        }
    }
}

/// The panel-listing subset of `meta` (kind, size, mtime, mode, identity) -- what
/// `duet_vfs::LocalFs::read_dir` fills for a panel, so a fed result costs
/// the `EntryStore` no more than a listed one.
pub fn metadata_from_std(meta: &StdMetadata) -> Metadata {
    let ft = meta.file_type();
    let kind = if ft.is_dir() {
        EntryKind::Directory
    } else if ft.is_file() {
        EntryKind::File
    } else if ft.is_symlink() {
        EntryKind::Symlink
    } else if ft.is_fifo() {
        EntryKind::Fifo
    } else if ft.is_socket() {
        EntryKind::Socket
    } else if ft.is_block_device() {
        EntryKind::BlockDevice
    } else if ft.is_char_device() {
        EntryKind::CharDevice
    } else {
        EntryKind::Unknown
    };
    let mut out = Metadata::minimal(kind);
    out.size = meta.len();
    out.modified = Some(Timestamp {
        secs: meta.mtime(),
        nanos: meta.mtime_nsec().clamp(0, 999_999_999) as u32,
    });
    out.mode = Some(meta.mode());
    // 0 is no number.
    (out.dev, out.ino) = (Some(meta.dev()), Some(meta.ino()).filter(|&ino| ino != 0));
    out.created = meta.created().ok().map(Timestamp::from);
    out
}

/// Whether files keep their numbers ([`duet_types::numbers_last`]), by
/// device: asked once for each while a lot of files is looked at.
#[derive(Default)]
pub struct FileNumbers(HashMap<u64, bool>);

impl FileNumbers {
    /// [`metadata_from_std`] of the entry `path`, with that. Blocking.
    pub fn metadata(&mut self, path: &Path, meta: &StdMetadata) -> Metadata {
        let mut out = metadata_from_std(meta);
        let last = self.0.get(&meta.dev()).copied().or_else(|| {
            // A link is on the drive its folder is on, not where it leads.
            let on = if meta.is_symlink() {
                path.parent()?
            } else {
                path
            };
            let last = duet_types::numbers_last(rustix::fs::statfs(on).ok()?.f_type);
            self.0.insert(meta.dev(), last);
            Some(last)
        });
        out.number_changes = last == Some(false);
        out
    }
}

/// Whether `path` is on a kernel pseudo-filesystem the walk should not
/// cross into. Magic numbers from `linux/magic.h`.
fn is_pseudo_filesystem(path: &Path) -> bool {
    const PSEUDO: &[u64] = &[
        0x9fa0,      // proc
        0x6265_6572, // sysfs
        0x1cd1,      // devpts
        0x0027_e0eb, // cgroup
        0x6367_7270, // cgroup2
        0x6462_6720, // debugfs
        0x7472_6163, // tracefs
        0x7363_6673, // securityfs
        0x6165_676c, // pstore
        0xcafe_4a11, // bpf
        0x6265_6570, // configfs
        0x6573_5543, // fusectl
        0x4249_4e4d, // binfmt_misc
        0xde5e_81e4, // efivarfs
        0x1980_0202, // mqueue
        0x6e73_6673, // nsfs
    ];
    match rustix::fs::statfs(path) {
        Ok(stat) => PSEUDO.contains(&(stat.f_type as u64)),
        Err(_) => false,
    }
}

/// `path` relative to `root`, as a panel name -- or the whole path when
/// it is not under `root`. What "feed to panel" lists.
pub fn relative_name(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    String::from_utf8_lossy(OsStr::as_bytes(rel.as_os_str())).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::{ContentEncodings, ContentSpec};
    use crate::spec::SearchSpec;
    use std::io::Write as _;

    /// Runs `spec` to completion, returning the hit paths relative to
    /// the first root, sorted, and the final progress.
    fn search(spec: SearchSpec) -> (Vec<String>, SearchProgress) {
        let root = spec.roots[0].clone();
        let compiled = spec.compile().unwrap();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let sink_hits = hits.clone();
        let sink: SearchSink = Arc::new(move |event| {
            if let SearchEvent::Hits(batch) = event {
                sink_hits.lock().unwrap().extend(batch);
            }
        });
        let progress = run(compiled, sink, Arc::new(AtomicBool::new(false)));
        let mut names: Vec<String> = hits
            .lock()
            .unwrap()
            .iter()
            .map(|h| relative_name(&root, &h.shown()))
            .collect();
        names.sort();
        (names, progress)
    }

    fn write(path: &Path, content: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        File::create(path).unwrap().write_all(content).unwrap();
    }

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write(&p.join("a.rs"), b"fn main() { println!(\"hello\"); }\n");
        write(&p.join("b.txt"), b"nothing to see\n");
        write(&p.join("sub/c.rs"), b"// HELLO there\n");
        write(&p.join("sub/deep/d.rs"), b"no greeting\n");
        write(&p.join("sub/deep/big.bin"), &vec![b'x'; 10_000]);
        write(&p.join(".hidden/e.rs"), b"hello\n");
        write(&p.join(".dot.rs"), b"\n");
        write(&p.join("node_modules/f.rs"), b"hello\n");
        dir
    }

    fn spec_for(dir: &tempfile::TempDir) -> SearchSpec {
        SearchSpec {
            roots: vec![dir.path().to_path_buf()],
            ..SearchSpec::default()
        }
    }

    /// Every folder has the number 0: each is walked, and once, also with a
    /// symlink to a folder above it, or two to one folder, or overlapping
    /// roots.
    #[test]
    fn folders_without_a_number_are_walked_once_each() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("no-numbers");
        write(&root.join("a.rs"), b"");
        write(&root.join("sub/b.rs"), b"");
        write(&root.join("sub/deep/c.rs"), b"");
        write(&root.join("other/d.rs"), b"");
        std::os::unix::fs::symlink("..", root.join("sub/up")).unwrap();
        std::os::unix::fs::symlink("../other", root.join("sub/again")).unwrap();
        for follow_symlinks in [false, true] {
            let (names, progress) = search(SearchSpec {
                name: "*.rs".into(),
                follow_symlinks,
                roots: vec![root.clone(), root.join("sub")],
                ..SearchSpec::default()
            });
            assert_eq!(progress.dirs, 4, "{follow_symlinks} {names:?}");
            assert_eq!(names.len(), 4, "{follow_symlinks} {names:?}");
        }
    }

    #[test]
    fn mask_search_walks_the_whole_tree() {
        let dir = tree();
        let (names, progress) = search(SearchSpec {
            name: "*.rs".into(),
            ..spec_for(&dir)
        });
        assert_eq!(
            names,
            [
                ".dot.rs",
                ".hidden/e.rs",
                "a.rs",
                "node_modules/f.rs",
                "sub/c.rs",
                "sub/deep/d.rs"
            ]
        );
        assert_eq!(progress.hits, 6);
        assert_eq!(progress.dirs, 5);
        assert_eq!(progress.errors, 0);
    }

    #[test]
    fn directories_match_names_too_unless_files_only() {
        let dir = tree();
        let (names, _) = search(SearchSpec {
            name: "deep".into(),
            ..spec_for(&dir)
        });
        assert_eq!(names, ["sub/deep"]);
        let (names, _) = search(SearchSpec {
            name: "deep".into(),
            kind: KindFilter::FilesOnly,
            ..spec_for(&dir)
        });
        assert!(names.is_empty());
        let (names, _) = search(SearchSpec {
            kind: KindFilter::DirsOnly,
            ..spec_for(&dir)
        });
        assert_eq!(names, [".hidden", "node_modules", "sub", "sub/deep"]);
    }

    #[test]
    fn hidden_entries_can_be_left_out() {
        let dir = tree();
        let (names, _) = search(SearchSpec {
            name: "*.rs".into(),
            include_hidden: false,
            ..spec_for(&dir)
        });
        assert_eq!(
            names,
            ["a.rs", "node_modules/f.rs", "sub/c.rs", "sub/deep/d.rs"]
        );
    }

    #[test]
    fn excluded_directories_are_not_entered() {
        let dir = tree();
        let (names, _) = search(SearchSpec {
            name: "*.rs | node_modules/ .hidden/".into(),
            ..spec_for(&dir)
        });
        assert_eq!(names, [".dot.rs", "a.rs", "sub/c.rs", "sub/deep/d.rs"]);
    }

    #[test]
    fn depth_limit() {
        let dir = tree();
        let (names, _) = search(SearchSpec {
            name: "*.rs".into(),
            max_depth: Some(0),
            ..spec_for(&dir)
        });
        assert_eq!(names, [".dot.rs", "a.rs"]);
        let (names, _) = search(SearchSpec {
            name: "*.rs".into(),
            max_depth: Some(1),
            ..spec_for(&dir)
        });
        assert_eq!(
            names,
            [
                ".dot.rs",
                ".hidden/e.rs",
                "a.rs",
                "node_modules/f.rs",
                "sub/c.rs"
            ]
        );
    }

    #[test]
    fn content_search_case_insensitive_by_default() {
        let dir = tree();
        let (names, progress) = search(SearchSpec {
            name: "*.rs".into(),
            content: Some(ContentSpec {
                text: "hello".into(),
                ..ContentSpec::default()
            }),
            include_hidden: false,
            ..spec_for(&dir)
        });
        assert_eq!(names, ["a.rs", "node_modules/f.rs", "sub/c.rs"]);
        assert!(progress.bytes > 0);
    }

    #[test]
    fn content_search_not_containing() {
        let dir = tree();
        let (names, _) = search(SearchSpec {
            name: "*.rs | .hidden/ node_modules/".into(),
            content: Some(ContentSpec {
                text: "hello".into(),
                not_containing: true,
                ..ContentSpec::default()
            }),
            ..spec_for(&dir)
        });
        assert_eq!(names, [".dot.rs", "sub/deep/d.rs"]);
    }

    #[test]
    fn content_search_never_reports_directories() {
        let dir = tree();
        let (names, _) = search(SearchSpec {
            content: Some(ContentSpec {
                text: "no greeting".into(),
                encodings: ContentEncodings::Utf8AndUtf16,
                ..ContentSpec::default()
            }),
            ..spec_for(&dir)
        });
        assert_eq!(names, ["sub/deep/d.rs"]);
    }

    #[test]
    fn size_filter_excludes_directories() {
        let dir = tree();
        let (names, _) = search(SearchSpec {
            size_min: Some(5_000),
            ..spec_for(&dir)
        });
        assert_eq!(names, ["sub/deep/big.bin"]);
        let (names, _) = search(SearchSpec {
            name: "*.rs".into(),
            size_max: Some(5),
            ..spec_for(&dir)
        });
        assert_eq!(names, [".dot.rs"]);
    }

    #[test]
    fn date_filter() {
        let dir = tree();
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        File::options()
            .write(true)
            .open(dir.path().join("b.txt"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let (names, _) = search(SearchSpec {
            modified_before: Some(1_000_000_100),
            ..spec_for(&dir)
        });
        assert_eq!(names, ["b.txt"]);
        let (names, _) = search(SearchSpec {
            name: "*.txt".into(),
            modified_after: Some(1_000_000_100),
            ..spec_for(&dir)
        });
        assert!(names.is_empty());
    }

    #[test]
    fn symlinks_are_listed_not_followed_by_default() {
        let dir = tree();
        std::os::unix::fs::symlink(dir.path().join("sub"), dir.path().join("link")).unwrap();
        let (names, _) = search(SearchSpec {
            name: "c.rs link".into(),
            ..spec_for(&dir)
        });
        assert_eq!(names, ["link", "sub/c.rs"]);
    }

    #[test]
    fn following_symlinks_survives_a_loop() {
        let dir = tree();
        // sub/deep/up -> sub: a loop once followed.
        std::os::unix::fs::symlink(dir.path().join("sub"), dir.path().join("sub/deep/up")).unwrap();
        let (names, progress) = search(SearchSpec {
            name: "c.rs".into(),
            follow_symlinks: true,
            ..spec_for(&dir)
        });
        // Found once: the walk never re-enters `sub` through the link.
        assert_eq!(names, ["sub/c.rs"]);
        assert_eq!(progress.dirs, 5);
    }

    #[test]
    fn overlapping_roots_walk_each_directory_once() {
        let dir = tree();
        let (names, _) = search(SearchSpec {
            roots: vec![dir.path().to_path_buf(), dir.path().join("sub")],
            name: "c.rs".into(),
            ..SearchSpec::default()
        });
        assert_eq!(names, ["sub/c.rs"]);
    }

    #[test]
    fn a_missing_root_is_an_error_not_a_hang() {
        let dir = tree();
        let (names, progress) = search(SearchSpec {
            roots: vec![dir.path().join("nope")],
            ..SearchSpec::default()
        });
        assert!(names.is_empty());
        assert_eq!(progress.errors, 1);
    }

    #[test]
    fn unreadable_directories_are_counted() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tree();
        let locked = dir.path().join("sub/deep");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let readable_anyway = fs::read_dir(&locked).is_ok(); // running as root
        let (names, progress) = search(SearchSpec {
            name: "*.rs".into(),
            include_hidden: false,
            ..spec_for(&dir)
        });
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        if !readable_anyway {
            assert_eq!(names, ["a.rs", "node_modules/f.rs", "sub/c.rs"]);
            assert_eq!(progress.errors, 1);
        }
    }

    /// The large file takes minutes to read.
    #[test]
    fn a_full_search_leaves_the_files_being_read() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("a/large.txt"), b"");
        let large = File::create(dir.path().join("a/large.txt")).unwrap();
        large.set_len(1 << 40).unwrap();
        for i in 0..100 {
            write(&dir.path().join(format!("b/{i}.txt")), b"needle");
        }
        let compiled = SearchSpec {
            roots: vec![dir.path().to_path_buf()],
            content: Some(ContentSpec {
                text: "needle".into(),
                skip_binary: false,
                ..ContentSpec::default()
            }),
            ..SearchSpec::default()
        }
        .compile()
        .unwrap()
        .with_limits(HitLimits {
            count: 10,
            ..HitLimits::DEFAULT
        });
        let end = run(compiled, Arc::new(|_| {}), Arc::default());
        assert_eq!((end.hits, end.more), (10, true));
        assert!(end.bytes < 1 << 40);
    }

    #[test]
    fn cancelling_stops_the_walk_and_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..50 {
            write(&dir.path().join(format!("d{i}/f.txt")), b"x");
        }
        let compiled = SearchSpec {
            roots: vec![dir.path().to_path_buf()],
            ..SearchSpec::default()
        }
        .compile()
        .unwrap();
        let finished = Arc::new(Mutex::new(None));
        let sink_finished = finished.clone();
        let sink: SearchSink = Arc::new(move |event| {
            if let SearchEvent::Finished { cancelled, .. } = event {
                *sink_finished.lock().unwrap() = Some(cancelled);
            }
        });
        let progress = run(compiled, sink, Arc::new(AtomicBool::new(true)));
        assert_eq!(*finished.lock().unwrap(), Some(true));
        assert_eq!(progress.dirs, 0);
    }

    #[test]
    fn start_streams_to_the_sink_and_finishes() {
        let dir = tree();
        let compiled = SearchSpec {
            name: "*.rs".into(),
            ..spec_for(&dir)
        }
        .compile()
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let sink: SearchSink = Arc::new(move |event| {
            let _ = tx.lock().unwrap().send(event);
        });
        let handle = start(compiled, sink);
        let mut hits = 0;
        loop {
            match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                SearchEvent::Hits(batch) => hits += batch.len(),
                SearchEvent::Finished { cancelled, .. } => {
                    assert!(!cancelled);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(hits, 6);
        assert!(!handle.is_cancelled());
        drop(handle);
    }

    #[test]
    fn hit_metadata_is_the_panel_subset() {
        let dir = tree();
        let compiled = SearchSpec {
            name: "big.bin".into(),
            ..spec_for(&dir)
        }
        .compile()
        .unwrap();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let sink_hits = hits.clone();
        let sink: SearchSink = Arc::new(move |event| {
            if let SearchEvent::Hits(batch) = event {
                sink_hits.lock().unwrap().extend(batch);
            }
        });
        run(compiled, sink, Arc::new(AtomicBool::new(false)));
        let hits = hits.lock().unwrap();
        let meta = &hits[0].metadata;
        assert_eq!(meta.kind, EntryKind::File);
        assert_eq!(meta.size, 10_000);
        assert!(meta.modified.is_some() && meta.mode.is_some());
        assert!(meta.identity().is_some() && !meta.name_is_lossy);
        assert!(meta.uid.is_none() && meta.accessed.is_none());
    }

    #[test]
    fn relative_names() {
        assert_eq!(relative_name(Path::new("/a"), Path::new("/a/b/c")), "b/c");
        assert_eq!(relative_name(Path::new("/a"), Path::new("/x/y")), "/x/y");
    }
}
