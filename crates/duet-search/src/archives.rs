// SPDX-License-Identifier: MIT
//! Searching inside archives (T-6.1.11): an archive the walk comes across
//! is searched like a folder.
//!
//! Off unless [`crate::CompiledSearch::in_archives`] turned it on: every
//! file of every archive has to be unpacked for a content search.
//!
//! # Which files
//!
//! Those whose *name* [`ArchiveSearch::new`]'s `opens` accepts -- in the
//! application, what Enter opens as a folder. So a package or a document
//! that happens to be a zip (`.deb`, `.jar`, `.docx`) is a file here as it
//! is in a panel, and no other file is opened to see what it is. What kind
//! of archive it is, its content decides.
//!
//! One whose name the mask excludes, as a file (`| old.zip`) or as a folder
//! (`| old.zip/`), is not looked into.
//!
//! An archive counts for the filters twice: as a file, like before, and
//! then as a folder whose entries are matched by name, kind, size, date,
//! hidden and content. The depth limit counts folders on disk; an archive
//! is searched whole. Links in an archive are listed and not followed, with
//! `follow_symlinks` too: what they lead to is in the same archive. An
//! archive with several names (hard links, followed symlinks) is searched
//! under the first one found.
//!
//! # What it takes
//!
//! Folders come first; archives are searched one at a time, by one of the
//! workers, while nothing else is left to do for it. The mounts are in a
//! table of their own, for background work (`MountTableConfig::background`):
//! no index cache, and memory and disk apart from what panels use. An
//! archive is closed when it is done.
//!
//! Files are read in stored order (`FileSystem::read_locality`), so a solid
//! archive is unpacked once, and once more if it holds archives. The list
//! of files to read costs about their names, next to the archive's index,
//! which is counted. What is found is limited ([`crate::HitLimits`]).
//!
//! # Hostile archives
//!
//! What one archive may hold and expand to, the provider checks
//! (`ArchiveLimits`), and how deep they nest, the table. Archives in
//! archives multiply that, so all that is unpacked and listed below one
//! file on disk has a limit as well ([`Budget`]), by the same settings.
//!
//! # What could not be searched
//!
//! Is counted, and reported by [`crate::SearchEvent::ArchiveSkipped`], once per
//! archive. Nobody is asked for a password: the table has no source of
//! secrets.

use std::io::{self, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use duet_archive::{ArchiveLimits, Formats};
use duet_types::{EntryKind, ErrorKind, Metadata, MountId, Scheme, UnixPathBuf, VPath, VfsError};
use duet_vfs::local::is_ui_thread;
use duet_vfs::mount::CacheDirRefused;
use duet_vfs::{
    AsyncReadSeek, ListFields, ListOpts, LocalFs, MountLease, MountTable, MountTableConfig,
};
use futures_util::StreamExt as _;
use tokio::io::AsyncReadExt as _;
use tokio::runtime::Handle;

use crate::content::FileVerdict;
use crate::spec::KindFilter;
use crate::walk::{Place, SearchHit, Shared, Worker};

/// How soon a wait for an archive sees that the search was cancelled.
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// Files of one archive that may fail to be read (for another reason than
/// a password) before the rest of it is given up: in a damaged solid
/// archive each one can cost a pass over all that is before the damage.
const MAX_FAILED_FILES: u32 = 16;

/// Hits wait for no file larger than this to be read.
const SMALL_FILE: u64 = 256 * 1024;

const LIST: ListOpts = ListOpts {
    fields: ListFields::SIZE
        .union(ListFields::MODIFIED)
        .union(ListFields::MODE),
    follow_symlinks: false,
};

/// How often hits keep the path of the archive on disk: to show it, and in
/// the mount, whose string has room for twice its length.
const OUTER_PATHS: usize = 3;

/// Reported archives beyond this many are only counted.
const MAX_SKIPPED_EVENTS: u64 = 1000;

/// An archive that was not searched, or not all of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedArchive {
    /// As [`SearchHit::shown`].
    pub path: PathBuf,
    /// Where it really is, for one in another archive; `None` for a file on
    /// disk.
    pub in_archive: Option<VPath>,
    /// `NeedsPassword`, `Memory`, `Space`, `Permission`, `Retryable` (it
    /// changed meanwhile), or `Fatal`: damaged, over a limit, or no archive
    /// at all in spite of its name.
    pub reason: ErrorKind,
    pub message: String,
    /// The reason is not the archive but the folder for Duet's temporary
    /// copies, which is not used.
    pub cache_dir: Option<CacheDirRefused>,
    /// Some of its files were searched, or their names were.
    pub partly: bool,
}

/// Whether, and how, a search goes into archives. Cloning shares it.
///
/// Dropping the last clone removes the table's temporary files; on the UI
/// thread, that is left to the runtime.
#[derive(Clone)]
pub struct ArchiveSearch {
    inner: Arc<Inner>,
}

struct Inner {
    table: MountTable,
    formats: Formats,
    limits: ArchiveLimits,
    opens: Box<dyn Fn(&str) -> bool + Send + Sync>,
    runtime: Handle,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if is_ui_thread() {
            let table = self.table.clone();
            self.runtime.spawn_blocking(move || table.shutdown());
        } else {
            self.table.shutdown();
        }
    }
}

impl std::fmt::Debug for ArchiveSearch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveSearch")
            .field("table", &self.inner.table)
            .finish()
    }
}

impl ArchiveSearch {
    /// `opens`: whether a file of this name is an archive to look into.
    /// `config` and `limits` are what the settings allow; the parts of
    /// `config` that keep a search out of the way of panels are set here.
    /// `runtime` is the core's, with its timer on.
    pub fn new(
        config: MountTableConfig,
        limits: ArchiveLimits,
        runtime: Handle,
        opens: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Result<Self, Box<VfsError>> {
        let config = MountTableConfig {
            index_cache: 0,
            background: true,
            ..config
        };
        let table = MountTable::with_runtime(config, runtime.clone());
        table.register_root(MountId::local(), Arc::new(LocalFs));
        let formats = Formats::builtin();
        formats.register_all(&table, limits)?;
        Ok(ArchiveSearch {
            inner: Arc::new(Inner {
                table,
                formats,
                limits,
                opens: Box::new(opens),
                runtime,
            }),
        })
    }

    /// The table the archives are opened through.
    pub fn table(&self) -> &MountTable {
        &self.inner.table
    }

    /// Whether to look into a file of this name.
    pub(crate) fn opens(&self, name: &str) -> bool {
        (self.inner.opens)(name)
    }
}

/// Why an archive is left before its end.
enum Stop {
    Cancelled,
    /// The [`Budget`] is used up, for the reason given: ends the whole
    /// search of the file on disk.
    Spent(String),
    Failed(Box<VfsError>),
}

impl From<Box<VfsError>> for Stop {
    fn from(e: Box<VfsError>) -> Self {
        Stop::Failed(e)
    }
}

fn fatal(message: impl Into<String>) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Fatal, message))
}

/// What the search of one file on disk may still unpack and list, archives
/// in it and in those included.
struct Budget {
    bytes: u64,
    entries: u64,
    /// `bytes` at the beginning.
    allowed: u64,
}

impl Budget {
    fn new(limits: &ArchiveLimits, on_disk: u64) -> Self {
        let allowed = on_disk
            .saturating_mul(limits.max_ratio)
            .max(limits.ratio_floor)
            .min(limits.max_total_size);
        Budget {
            bytes: allowed,
            entries: limits.max_nodes,
            allowed,
        }
    }

    fn unpacked(&mut self, bytes: u64) -> Result<(), Stop> {
        self.bytes = self.bytes.checked_sub(bytes).ok_or_else(|| {
            Stop::Spent(format!(
                "with the archives inside it, it unpacks to more than {} MiB",
                self.allowed >> 20
            ))
        })?;
        Ok(())
    }

    fn listed(&mut self, entries: u64) -> Result<(), Stop> {
        self.entries = self.entries.checked_sub(entries).ok_or_else(|| {
            Stop::Spent("with the archives inside it, it has too many entries".into())
        })?;
        Ok(())
    }
}

/// The folders of an archive, each by the one it is in and its name: with
/// their whole paths a small archive could take gigabytes.
#[derive(Default)]
struct Folders(Vec<(u32, Box<str>)>);

impl Folders {
    const ROOT: u32 = u32::MAX;

    fn add(&mut self, parent: u32, name: &str) -> u32 {
        self.0.push((parent, name.into()));
        // (There are fewer entries in an archive.)
        self.0.len() as u32 - 1
    }

    /// The path of `name` in `folder`; of the folder itself, if empty.
    fn path(&self, mut folder: u32, name: &str) -> Result<UnixPathBuf, Box<VfsError>> {
        let mut names = Vec::new();
        while folder != Self::ROOT {
            let (parent, name) = &self.0[folder as usize];
            names.push(&**name);
            folder = *parent;
        }
        let mut path = String::new();
        for name in names.into_iter().rev().chain([name]) {
            if !name.is_empty() || path.is_empty() {
                path.push('/');
                path.push_str(name);
            }
        }
        UnixPathBuf::new(&path).map_err(|e| fatal(e.to_string()))
    }
}

/// A file to read.
struct Found {
    /// Where the archive keeps it.
    place: Option<u64>,
    size: u64,
    folder: u32,
    name: Box<str>,
    /// It passes every filter but that for its content.
    is_match: bool,
    is_archive: bool,
}

/// The search of one file on disk, and of the archives inside it.
pub(crate) struct Dive<'a, 'b> {
    worker: &'a mut Worker<'b>,
    archives: &'a ArchiveSearch,
    budget: Budget,
    /// The file on disk.
    file: Arc<Path>,
    /// Of the archives open now, one in the other: what the path of each
    /// takes, which all hits in it share. 0 once one of them was charged
    /// with it.
    owed: Vec<u64>,
}

/// Searches the archive `file`, of `size` bytes.
pub(crate) fn search(worker: &mut Worker<'_>, archives: &ArchiveSearch, file: &Path, size: u64) {
    let shared = worker.shared;
    let mut dive = Dive {
        budget: Budget::new(&archives.inner.limits, size),
        worker,
        archives,
        file: file.into(),
        owed: Vec::new(),
    };
    shared.set_archive(Some(file));
    // A parser that panics takes its own archive down, not the search.
    let stopped = catch_unwind(AssertUnwindSafe(|| dive.on_disk(file)));
    match stopped {
        Ok(Ok(()) | Err(Stop::Cancelled)) => {}
        Ok(Err(Stop::Spent(why))) => dive.skipped(file, None, &fatal(why), true),
        // Gone since it was listed: as with any other file, no news.
        Ok(Err(Stop::Failed(e))) if e.kind() == ErrorKind::NotFound && is_gone(file) => {}
        Ok(Err(Stop::Failed(e))) => dive.skipped(file, None, &e, false),
        Err(_) => dive.skipped(file, None, &fatal("Duet failed to read it"), true),
    }
    shared.set_archive(None);
}

fn is_gone(file: &Path) -> bool {
    std::fs::metadata(file).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

/// `file` as the mount table takes it.
fn on_table(file: &Path) -> Result<VPath, Box<VfsError>> {
    // `..` means the folder above here, but the mount table would take
    // it for the one before in the text; not the same behind a symlink.
    let climbs = file
        .components()
        .any(|c| c == std::path::Component::ParentDir);
    let resolved = match climbs {
        true => std::fs::canonicalize(file),
        false => std::path::absolute(file),
    };
    let resolved = resolved.map_err(|e| Box::new(VfsError::from_io(e)))?;
    let path = resolved.to_str().and_then(|t| UnixPathBuf::new(t).ok());
    let path = path.ok_or_else(|| fatal("its path is not valid UTF-8"))?;
    Ok(VPath::local(path))
}

impl Dive<'_, '_> {
    fn on_disk(&mut self, file: &Path) -> Result<(), Stop> {
        let path = on_table(file)?;
        let table = &self.archives.inner.table;
        let root = self.wait(table.mount(&MountId::local(), "search"))??;
        let formats = &self.archives.inner.formats;
        let scheme = self.wait(formats.detect_at(root.fs().as_ref(), &path))??;
        self.archive(path, scheme, file, 0)
    }

    /// Runs `work` on the runtime and waits for it, or for the search to be
    /// cancelled; it is dropped then.
    fn wait<T>(&self, work: impl Future<Output = T>) -> Result<T, Stop> {
        wait(&self.archives.inner.runtime, self.worker.shared, work)
    }

    /// `at`: where it is, if in another archive.
    fn skipped(&self, path: &Path, at: Option<VPath>, e: &VfsError, partly: bool) {
        self.worker.shared.skipped(
            SkippedArchive {
                path: path.to_path_buf(),
                in_archive: at,
                reason: e.kind(),
                message: e.message().to_string(),
                cache_dir: std::error::Error::source(e)
                    .and_then(|source| source.downcast_ref())
                    .cloned(),
                partly,
            },
            MAX_SKIPPED_EVENTS,
        );
    }

    /// Searches the archive `file`, of the format `scheme`. `shown` is its
    /// path as the user knows it, `unpacks` what it takes to unpack it.
    /// `Failed` if it cannot be opened; what fails later is reported here.
    fn archive(
        &mut self,
        file: VPath,
        scheme: Option<&str>,
        shown: &Path,
        unpacks: u64,
    ) -> Result<(), Stop> {
        self.worker.shared.set_archive(Some(shown));
        let ArchiveSearch { inner } = self.archives;
        let (depth, max) = (file.mount().depth() + 1, inner.table.config().max_nesting);
        if depth > max {
            return Err(Stop::Failed(fatal(format!(
                "it is nested {depth} levels deep, and the limit is {max} (vfs.max_nesting)"
            ))));
        }
        self.budget.unpacked(unpacks)?;
        let scheme = scheme.and_then(|s| Scheme::new(s).ok());
        let scheme = scheme.ok_or_else(|| fatal("it is not an archive Duet can open"))?;
        let at = (depth > 1).then(|| file.clone());
        // The paths of the archives around it are shared: `file` has the
        // mount of its lease, whose parent is behind an `Arc`. That of the
        // file on disk is kept three times: `OUTER_PATHS`.
        let own_path = match at {
            Some(_) => file.inner().as_str().len(),
            None => OUTER_PATHS * self.file.as_os_str().len(),
        };
        let own_path = (size_of::<VPath>() + own_path) as u64;
        let id = MountId::Nested {
            scheme,
            parent: Arc::new(file),
        };
        // Cancelled, the open is dropped, and stops reading at once.
        let lease = self.wait(inner.table.mount(&id, "search"))??;
        self.worker
            .shared
            .stats
            .archives
            .fetch_add(1, Ordering::Relaxed);
        let mut trouble = Trouble::default();
        self.owed.push(own_path);
        let end = self.contents(&lease, shown, &mut trouble);
        self.owed.pop();
        // In the panel's words.
        let hidden = match lease.hidden_members() {
            0 => None,
            1 => Some("1 entry not shown (unsafe or duplicate name)".to_string()),
            n => Some(format!("{n} entries not shown (unsafe or duplicate names)")),
        };
        if let Some(hidden) = hidden {
            trouble.first.get_or_insert_with(|| fatal(hidden));
        }
        // (Once the budget is spent, the file on disk is reported for that.)
        if let Some(e) = trouble.first
            && !matches!(end, Err(Stop::Spent(_)))
        {
            self.skipped(shown, at, &e, true);
        }
        end
    }

    fn contents(
        &mut self,
        lease: &MountLease,
        shown: &Path,
        trouble: &mut Trouble,
    ) -> Result<(), Stop> {
        let mut inside = Vec::new();
        let (folders, files) = self.list(lease, trouble)?;
        for found in files {
            let path = folders.path(found.folder, &found.name)?;
            let head = self.read(lease, path, &found, trouble)?;
            if trouble.failed >= MAX_FAILED_FILES {
                return Ok(());
            }
            if let Some(head) = head {
                let formats = &self.archives.inner.formats;
                inside.push((
                    found.size,
                    formats.detect(&head, Some(&found.name)),
                    (found.folder, found.name),
                ));
            }
        }
        // After the files: going back for each of them would unpack a solid
        // archive once per archive in it.
        for (size, scheme, (folder, name)) in inside {
            let path = folders.path(folder, &name)?;
            let shown = shown_in(shown, &path);
            let path = VPath::new(lease.id().clone(), path);
            self.worker.flush();
            match self.archive(path.clone(), scheme, &shown, size) {
                Err(Stop::Failed(e)) => self.skipped(&shown, Some(path), &e, false),
                other => other?,
            }
        }
        Ok(())
    }

    /// Walks the archive's folders. What the entries say of themselves is
    /// matched here; returned, in stored order, are the files to read.
    fn list(
        &mut self,
        lease: &MountLease,
        trouble: &mut Trouble,
    ) -> Result<(Folders, Vec<Found>), Stop> {
        let shared = self.worker.shared;
        let search = &shared.search;
        let mut files = Vec::new();
        let mut folders = Folders::default();
        let mut to_list = vec![Folders::ROOT];
        while let Some(folder) = to_list.pop() {
            let folder_path = folders.path(folder, "")?;
            let at = VPath::new(lease.id().clone(), folder_path.clone());
            let mut chunks = lease.fs().read_dir(&at, LIST);
            shared.stats.dirs.fetch_add(1, Ordering::Relaxed);
            while let Some(chunk) = self.wait(chunks.next())? {
                let entries = match chunk {
                    Ok(entries) => entries,
                    Err(e) => {
                        trouble.with(e);
                        break;
                    }
                };
                self.budget.listed(entries.len() as u64)?;
                for entry in entries {
                    shared.stats.entries.fetch_add(1, Ordering::Relaxed);
                    let name = entry.name.as_bytes();
                    if !search.include_hidden && name.first() == Some(&b'.') {
                        continue;
                    }
                    let is_dir = entry.metadata.kind == EntryKind::Directory;
                    if is_dir && search.name.prunes_dir(name) {
                        continue;
                    }
                    if is_dir {
                        to_list.push(folders.add(folder, &entry.name));
                    }
                    let kind_ok = match search.kind {
                        KindFilter::Any => true,
                        KindFilter::FilesOnly => !is_dir,
                        KindFilter::DirsOnly => is_dir,
                    };
                    let modified = entry.metadata.modified.map(|t| t.secs);
                    let is_match = kind_ok
                        && search.name.matches(name)
                        && search.admits(is_dir, entry.metadata.size, modified);
                    let is_file = entry.metadata.kind == EntryKind::File;
                    let is_archive = is_file
                        && !search.name.excludes_archive(name)
                        && self.archives.opens(&entry.name);
                    let to_read = is_file && is_match && search.content.is_some();
                    let is_hit = is_match && search.content.is_none();
                    if !(is_archive || to_read || is_hit) {
                        continue;
                    }
                    let Ok(path) = folder_path.join(&entry.name) else {
                        continue;
                    };
                    let at = VPath::new(lease.id().clone(), path);
                    if is_archive || to_read {
                        files.push(Found {
                            place: lease.fs().read_locality(&at),
                            size: entry.metadata.size,
                            folder,
                            name: entry.name.into_boxed_str(),
                            is_match,
                            is_archive,
                        });
                    }
                    if is_hit {
                        self.hit(at, entry.metadata);
                    }
                }
                if shared.cancelled() {
                    return Err(Stop::Cancelled);
                }
            }
        }
        files.sort_by_key(|f| f.place);
        Ok((folders, files))
    }

    /// Searches the content of one file, or only reads how it begins. The
    /// latter is returned if it may be an archive.
    fn read(
        &mut self,
        lease: &MountLease,
        path: UnixPathBuf,
        found: &Found,
        trouble: &mut Trouble,
    ) -> Result<Option<Vec<u8>>, Stop> {
        let shared = self.worker.shared;
        let ArchiveSearch { inner } = self.archives;
        let at = VPath::new(lease.id().clone(), path);
        self.worker.flush_before(found.size > SMALL_FILE);
        let file = match self.wait(lease.fs().open_read(&at))? {
            Ok(file) => file,
            Err(e) => {
                trouble.with(e);
                return Ok(None);
            }
        };
        let mut file = Unpacking {
            file,
            runtime: &inner.runtime,
            shared,
            left: self.budget.bytes,
            read: 0,
            spent: false,
            head: Vec::new(),
            head_len: match found.is_archive {
                true => inner.formats.probe_len(),
                false => 0,
            },
        };
        let mut verdict = Ok(FileVerdict::Skipped);
        if let Some(content) = shared.search.content.as_ref().filter(|_| found.is_match) {
            let (buf, bytes) = (&mut self.worker.buf, &shared.stats.bytes);
            verdict = content.check(&mut file, buf, bytes, &|| shared.cancelled());
        }
        let head = file.head();
        let (read, spent) = (file.read, file.spent);
        drop(file);
        if shared.cancelled() {
            return Err(Stop::Cancelled);
        }
        self.budget.unpacked(if spent { u64::MAX } else { read })?;
        let matched = match verdict {
            Ok(verdict) => verdict == FileVerdict::Match,
            Err(e) => {
                trouble.with(Box::new(VfsError::from_io(e)));
                return Ok(None);
            }
        };
        if matched {
            match self.wait(lease.fs().stat(&at, false))? {
                Ok(metadata) => self.hit(at, metadata),
                Err(e) => trouble.with(e),
            }
        }
        match head {
            Ok(head) => Ok(found.is_archive.then_some(head)),
            Err(e) => {
                trouble.with(Box::new(VfsError::from_io(e)));
                Ok(None)
            }
        }
    }

    fn hit(&mut self, at: VPath, metadata: Metadata) {
        let file = self.file.clone();
        let owed = self.owed.iter_mut().map(std::mem::take).sum();
        let place = Place::Archive { file, at };
        self.worker.hit(SearchHit { place, metadata }, owed);
    }
}

/// What went wrong in one archive that is open.
#[derive(Default)]
struct Trouble {
    first: Option<Box<VfsError>>,
    /// Files that failed to be read, but for the want of a password.
    failed: u32,
}

impl Trouble {
    fn with(&mut self, e: Box<VfsError>) {
        if !matches!(e.kind(), ErrorKind::NeedsPassword | ErrorKind::BadPassword) {
            self.failed += 1;
        }
        self.first.get_or_insert(e);
    }
}

/// `path` in the archive shown as `archive`, as the panel's header and a
/// typed path have it: `/home/u/a.zip/docs/x`.
fn shown_in(archive: &Path, path: &UnixPathBuf) -> PathBuf {
    let mut shown = archive.to_path_buf();
    shown.extend(path.components());
    shown
}

fn wait<T>(runtime: &Handle, shared: &Shared, work: impl Future<Output = T>) -> Result<T, Stop> {
    let cancelled = async {
        while !shared.cancelled() {
            tokio::time::sleep(CANCEL_POLL).await;
        }
    };
    runtime.block_on(async {
        tokio::select! {
            biased;
            () = cancelled => Err(Stop::Cancelled),
            done = work => Ok(done),
        }
    })
}

/// A file in an archive, read by a thread that waits for it: until its
/// end, the budget's, or the search's.
struct Unpacking<'a> {
    file: Box<dyn AsyncReadSeek>,
    runtime: &'a Handle,
    shared: &'a Shared,
    left: u64,
    read: u64,
    spent: bool,
    /// The first bytes of it, up to `head_len`, as they come by.
    head: Vec<u8>,
    head_len: usize,
}

impl Unpacking<'_> {
    /// The first `head_len` bytes, or fewer if there are no more.
    fn head(&mut self) -> io::Result<Vec<u8>> {
        let mut buf = [0; 4096];
        while self.head.len() < self.head_len && self.read(&mut buf)? > 0 {}
        Ok(std::mem::take(&mut self.head))
    }
}

impl Read for Unpacking<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = wait(self.runtime, self.shared, self.file.read(buf));
        let n = read.map_err(|_| io::Error::other("the search was cancelled"))??;
        self.read += n as u64;
        let head = (self.head_len - self.head.len()).min(n);
        self.head.extend_from_slice(&buf[..head]);
        if self.read > self.left {
            self.spent = true;
            return Err(io::Error::other("the archive unpacks to too much"));
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_path_is_from_here() {
        let here = std::env::current_dir().unwrap();
        let at = on_table(Path::new("a.zip")).unwrap();
        let here = here.join("a.zip");
        assert_eq!(at, VPath::local(here.to_str().unwrap().parse().unwrap()));
    }
}
