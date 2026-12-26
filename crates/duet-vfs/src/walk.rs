//! A generic, cancellable, streaming tree walk over [`FileSystem::read_dir`]
//! (design.md §9.1's traversal layer; T-6.1.13's branch view is its first
//! user).
//!
//! [`walk`] lists a directory and everything below it on any backend --
//! local disk today, an archive or a remote later -- and sends what it
//! finds in batches through a bounded channel, so memory stays bounded by
//! the channel's capacity times the batch size whatever the tree's size,
//! and a slow consumer slows the walk down instead of piling entries up.
//!
//! - **Cancellation**: dropping the receiver stops the walk at once, even
//!   while it waits on a slow `read_dir`.
//! - **Loop safety**: directory symlinks are never followed (`read_dir`
//!   runs with `follow_symlinks: false`; a link is reported as a link).
//!   Where the backend reports `(dev, ino)`, a directory already visited
//!   (a bind mount of an ancestor) is not entered twice.
//! - **One filesystem** by default: a directory on another device than
//!   the root (a mount point) is reported and not entered
//!   ([`WalkOptions::one_filesystem`]).
//! - **Skipped directories are reported**, never silently dropped
//!   ([`WalkEvent::Skipped`], [`SkipReason`]): unreadable, on another
//!   filesystem, already visited, or with a name that is not UTF-8. Only
//!   an unreadable root fails the walk.
//!
//! Entries are named by their path relative to the root, `/`-separated
//! (`sub/dir/file.txt`). The walk is depth-first and pre-order: a
//! directory's own entries, then its subdirectories in listing order.

use std::collections::HashSet;
use std::pin::pin;

use duet_types::{EntryKind, ErrorKind, Metadata, Result, VPath};
use futures_util::StreamExt as _;
use futures_util::future::{Either, select};
use tokio::sync::mpsc;

use crate::{FileSystem, ListFields, ListOpts};

/// The default number of entries per [`WalkEvent::Entries`] batch.
pub const DEFAULT_BATCH: usize = 1024;

/// What [`walk`] lists and how it batches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkOptions {
    /// The metadata to fetch for each entry. `follow_symlinks` is ignored:
    /// the walk never follows links. [`ListFields::INODE`] is fetched for
    /// directories' loop and filesystem checks either way; `dev`/`ino`
    /// are passed on only when asked for here.
    pub fields: ListFields,
    /// Entries per batch (at least 1).
    pub batch: usize,
    /// Report directories as entries too, not only descend into them.
    pub include_dirs: bool,
    /// Skip dot-files and do not descend into dot-directories.
    pub skip_hidden: bool,
    /// Skip what a running job has not finished yet ([`crate::unfinished`]):
    /// for a list the user is shown.
    pub skip_unfinished: bool,
    /// Do not descend into a directory on another filesystem or mount
    /// than the root's (`find -xdev`, and more): a mount point -- `/proc`,
    /// a network or FUSE mount, another drive, or a bind mount of the
    /// same filesystem (same device, another mount id, from
    /// [`FileSystem::device_of`]) -- is reported
    /// ([`SkipReason::OtherFilesystem`]) and not entered. Costs one
    /// `device_of` per directory. Where the root's device is unknown, the
    /// first directory below it stands in; where a backend reports
    /// neither, every directory counts as the root's. On by default.
    pub one_filesystem: bool,
}

impl Default for WalkOptions {
    fn default() -> Self {
        WalkOptions {
            fields: ListFields::empty(),
            batch: DEFAULT_BATCH,
            include_dirs: false,
            skip_hidden: false,
            skip_unfinished: false,
            one_filesystem: true,
        }
    }
}

/// One entry found by [`walk`].
#[derive(Debug, Clone, PartialEq)]
pub struct WalkEntry {
    /// The path relative to the walk's root, `/`-separated.
    pub path: String,
    pub metadata: Metadata,
}

/// Why [`walk`] did not list a directory below the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// Listing it failed (or stopped part-way), with this error.
    Unreadable(ErrorKind),
    /// It is on another filesystem than the root
    /// ([`WalkOptions::one_filesystem`]).
    OtherFilesystem,
    /// Its `(dev, ino)` was already visited: a bind mount of an ancestor,
    /// or a backend whose inode numbers collide (overlayfs, some NFS).
    AlreadyVisited,
    /// Its name is not valid UTF-8, so no path to it can be built yet
    /// (`VPath` carries text, not raw bytes).
    UndecodableName,
}

/// What [`walk`] sends.
#[derive(Debug, Clone, PartialEq)]
pub enum WalkEvent {
    /// Up to [`WalkOptions::batch`] entries.
    Entries(Vec<WalkEntry>),
    /// A directory below the root that was not listed (or not fully): its
    /// path relative to the root (empty for the root itself), and why.
    Skipped { path: String, reason: SkipReason },
}

/// How a walk ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WalkSummary {
    /// Entries sent (files, links, ... and directories with `include_dirs`).
    pub entries: u64,
    /// Directories listed, the root included.
    pub dirs: u64,
    /// Directories that could not be listed ([`SkipReason::Unreadable`]).
    pub unreadable: u64,
    /// Directories skipped as already visited ([`SkipReason::AlreadyVisited`]).
    pub loops: u64,
    /// Directories on another filesystem, not entered.
    pub other_filesystem: u64,
    /// Directories whose name is not UTF-8, not entered.
    pub undecodable: u64,
    /// The receiver went away before the walk was over.
    pub cancelled: bool,
}

impl WalkSummary {
    fn count(&mut self, reason: SkipReason) {
        match reason {
            SkipReason::Unreadable(_) => self.unreadable += 1,
            SkipReason::OtherFilesystem => self.other_filesystem += 1,
            SkipReason::AlreadyVisited => self.loops += 1,
            SkipReason::UndecodableName => self.undecodable += 1,
        }
    }
}

/// Walks `root` on `fs`, sending what it finds to `tx` (see the module
/// documentation). Returns once the tree is done -- dropping `tx`, which
/// ends the receiver's stream -- or `tx`'s receiver is dropped
/// (`cancelled`).
///
/// # Errors
/// The root itself cannot be listed: the first `read_dir` error on it,
/// before anything was sent. An error part-way through the root's own
/// listing is reported as [`WalkEvent::Skipped`] with an empty path.
pub async fn walk(
    fs: &dyn FileSystem,
    root: &VPath,
    options: WalkOptions,
    tx: mpsc::Sender<WalkEvent>,
) -> Result<WalkSummary> {
    let batch_size = options.batch.max(1);
    let opts = ListOpts {
        fields: options.fields | ListFields::INODE,
        follow_symlinks: false,
    };
    let keep_inode = options.fields.contains(ListFields::INODE);
    let mut summary = WalkSummary::default();
    let mut visited: HashSet<(u64, u64)> = HashSet::new();
    // The root's filesystem and mount: `device_of` reports the mount id
    // where the backend can (a bind mount of the same filesystem has the
    // same `st_dev` but its own mount id), `stat` the device otherwise.
    let mut root_ident = fs.device_of(root).await.unwrap_or_default();
    if let Ok(meta) = fs.stat(root, true).await {
        root_ident.dev = root_ident.dev.or(meta.dev);
        if let (Some(dev), Some(ino)) = (meta.dev, meta.ino) {
            visited.insert((dev, ino));
        }
    }
    let root_dev = root_ident.dev;
    // (relative path, absolute path) of the directories still to list.
    let mut stack: Vec<(String, VPath)> = vec![(String::new(), root.clone())];
    let mut batch: Vec<WalkEntry> = Vec::with_capacity(batch_size);
    let mut subdirs: Vec<(String, VPath)> = Vec::new();
    let mut skipped: Vec<(String, SkipReason)> = Vec::new();
    let mut is_root = true;

    while let Some((rel, dir)) = stack.pop() {
        // One filesystem, one mount: a directory below the root whose
        // device or mount id differs is a mount point, not entered.
        if options.one_filesystem && !is_root {
            // Gone or unreadable (`Err`): `read_dir` reports it below.
            if let Ok(ident) = fs.device_of(&dir).await {
                if root_ident.dev.is_none() {
                    // The root's device is unknown: the first
                    // directory below it stands in for it.
                    root_ident = ident;
                } else if differs(root_ident.dev, ident.dev)
                    || differs(root_ident.mount_id, ident.mount_id)
                {
                    summary.count(SkipReason::OtherFilesystem);
                    let event = WalkEvent::Skipped {
                        path: rel,
                        reason: SkipReason::OtherFilesystem,
                    };
                    if tx.send(event).await.is_err() {
                        summary.cancelled = true;
                        return Ok(summary);
                    }
                    continue;
                }
            }
        }
        summary.dirs += 1;
        let mut stream = fs.read_dir(&dir, opts);
        let mut listed_any = false;
        loop {
            // Waits on the next chunk, or on the receiver going away --
            // whichever comes first, so a cancel is not held up by a
            // slow listing.
            let next = {
                let chunk = pin!(stream.next());
                let closed = pin!(tx.closed());
                match select(chunk, closed).await {
                    Either::Left((chunk, _)) => chunk,
                    Either::Right(_) => {
                        summary.cancelled = true;
                        return Ok(summary);
                    }
                }
            };
            let Some(chunk) = next else {
                break;
            };
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(err) => {
                    if is_root && !listed_any {
                        return Err(err);
                    }
                    skipped.push((rel.clone(), SkipReason::Unreadable(err.kind())));
                    break;
                }
            };
            listed_any = true;
            for entry in chunk {
                if options.skip_hidden && entry.name.starts_with('.') {
                    continue;
                }
                if options.skip_unfinished && crate::unfinished::is_in_use(&entry.name) {
                    continue;
                }
                let path = if rel.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{rel}/{}", entry.name)
                };
                let mut metadata = entry.metadata;
                if metadata.kind == EntryKind::Directory {
                    let other_fs = options.one_filesystem && differs(root_dev, metadata.dev);
                    let fresh = match (metadata.dev, metadata.ino) {
                        (Some(dev), Some(ino)) => visited.insert((dev, ino)),
                        _ => true,
                    };
                    if other_fs {
                        skipped.push((path.clone(), SkipReason::OtherFilesystem));
                    } else if !fresh {
                        skipped.push((path.clone(), SkipReason::AlreadyVisited));
                    } else if metadata.name_is_lossy {
                        // A backend decoding names lossily: the path built
                        // from it would name nothing (or something else).
                        skipped.push((path.clone(), SkipReason::UndecodableName));
                    } else {
                        match dir.join(&entry.name) {
                            Ok(child) => subdirs.push((path.clone(), child)),
                            Err(_) => skipped
                                .push((path.clone(), SkipReason::Unreadable(ErrorKind::Fatal))),
                        }
                    }
                }
                if metadata.kind == EntryKind::Directory && !options.include_dirs {
                    continue;
                }
                if !keep_inode {
                    metadata.dev = None;
                    metadata.ino = None;
                }
                batch.push(WalkEntry { path, metadata });
                summary.entries += 1;
                if batch.len() >= batch_size {
                    let full = std::mem::replace(&mut batch, Vec::with_capacity(batch_size));
                    if tx.send(WalkEvent::Entries(full)).await.is_err() {
                        summary.cancelled = true;
                        return Ok(summary);
                    }
                }
            }
        }
        for (path, reason) in skipped.drain(..) {
            summary.count(reason);
            if tx.send(WalkEvent::Skipped { path, reason }).await.is_err() {
                summary.cancelled = true;
                return Ok(summary);
            }
        }
        is_root = false;
        // Pre-order, in listing order: the first subdirectory listed is
        // the next one popped.
        stack.extend(subdirs.drain(..).rev());
    }
    if !batch.is_empty() && tx.send(WalkEvent::Entries(batch)).await.is_err() {
        summary.cancelled = true;
    }
    Ok(summary)
}

/// Both known, and not equal.
fn differs<T: PartialEq>(a: Option<T>, b: Option<T>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a != b)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use duet_types::UnixPathBuf;

    use super::*;
    use crate::LocalFs;
    use crate::memfs::MemFs;

    fn local(path: &std::path::Path) -> VPath {
        VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap())
    }

    /// Runs a walk to the end, collecting everything it sent.
    async fn collect(
        fs: &dyn FileSystem,
        root: &VPath,
        options: WalkOptions,
    ) -> (Result<WalkSummary>, Vec<WalkEvent>) {
        let (tx, mut rx) = mpsc::channel(4);
        let walk = walk(fs, root, options, tx);
        let drain = async {
            let mut events = Vec::new();
            while let Some(event) = rx.recv().await {
                events.push(event);
            }
            events
        };
        futures_util::future::join(walk, drain).await
    }

    fn paths(events: &[WalkEvent]) -> Vec<String> {
        let mut out: Vec<String> = events
            .iter()
            .flat_map(|e| match e {
                WalkEvent::Entries(entries) => entries.iter().map(|e| e.path.clone()).collect(),
                WalkEvent::Skipped { .. } => Vec::new(),
            })
            .collect();
        out.sort();
        out
    }

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir_all(p.join("a/b")).unwrap();
        std::fs::create_dir_all(p.join(".hid")).unwrap();
        std::fs::write(p.join("top.txt"), b"1").unwrap();
        std::fs::write(p.join("a/one.txt"), b"1").unwrap();
        std::fs::write(p.join("a/b/two.txt"), b"1").unwrap();
        std::fs::write(p.join("a/.dot"), b"1").unwrap();
        std::fs::write(p.join(".hid/in.txt"), b"1").unwrap();
        dir
    }

    #[tokio::test]
    async fn lists_every_file_by_relative_path() {
        let dir = tree();
        let (summary, events) = collect(&LocalFs, &local(dir.path()), WalkOptions::default()).await;
        let summary = summary.unwrap();
        assert_eq!(
            paths(&events),
            [
                ".hid/in.txt",
                "a/.dot",
                "a/b/two.txt",
                "a/one.txt",
                "top.txt"
            ]
        );
        assert_eq!(summary.entries, 5);
        assert_eq!(summary.dirs, 4);
        assert!(!summary.cancelled);
        // dev/ino were fetched for the loop check only.
        for event in &events {
            if let WalkEvent::Entries(entries) = event {
                assert!(entries.iter().all(|e| e.metadata.ino.is_none()));
            }
        }
    }

    #[tokio::test]
    async fn include_dirs_and_skip_hidden() {
        let dir = tree();
        let options = WalkOptions {
            include_dirs: true,
            skip_hidden: true,
            ..WalkOptions::default()
        };
        let (_, events) = collect(&LocalFs, &local(dir.path()), options).await;
        assert_eq!(
            paths(&events),
            ["a", "a/b", "a/b/two.txt", "a/one.txt", "top.txt"]
        );
    }

    #[tokio::test]
    async fn what_a_job_is_writing_is_skipped_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let (busy, left) = (".duet-partial-9-1-walk-a", ".duet-partial-9-2-walk-a");
        for name in [busy, left] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        let _in_use = crate::unfinished::in_use(busy);
        for (skip_unfinished, expected) in [(false, vec![busy, left]), (true, vec![left])] {
            let options = WalkOptions {
                skip_unfinished,
                ..WalkOptions::default()
            };
            let (_, events) = collect(&LocalFs, &local(dir.path()), options).await;
            assert_eq!(paths(&events), expected);
        }
    }

    #[tokio::test]
    async fn batches_hold_at_most_the_batch_size() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..25 {
            std::fs::write(dir.path().join(format!("f{i}")), b"").unwrap();
        }
        let options = WalkOptions {
            batch: 10,
            ..WalkOptions::default()
        };
        let (_, events) = collect(&LocalFs, &local(dir.path()), options).await;
        let sizes: Vec<usize> = events
            .iter()
            .map(|e| match e {
                WalkEvent::Entries(entries) => entries.len(),
                WalkEvent::Skipped { .. } => 0,
            })
            .collect();
        assert_eq!(sizes, [10, 10, 5]);
    }

    #[tokio::test]
    async fn directory_symlinks_are_not_followed_so_a_loop_ends() {
        let dir = tree();
        // a/b/up -> the root: following it would never end.
        std::os::unix::fs::symlink(dir.path(), dir.path().join("a/b/up")).unwrap();
        std::os::unix::fs::symlink("..", dir.path().join("a/parent")).unwrap();
        let (summary, events) = collect(&LocalFs, &local(dir.path()), WalkOptions::default()).await;
        let summary = summary.unwrap();
        let found = paths(&events);
        assert!(found.contains(&"a/b/up".to_string()), "{found:?}");
        assert!(found.contains(&"a/parent".to_string()), "{found:?}");
        assert_eq!(found.len(), 7);
        assert_eq!(summary.dirs, 4);
    }

    #[tokio::test]
    async fn an_unreadable_subdirectory_is_reported_and_skipped() {
        let dir = tree();
        let locked = dir.path().join("a/b");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root ignores permissions: nothing to test then.
        if std::fs::read_dir(&locked).is_ok() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let (summary, events) = collect(&LocalFs, &local(dir.path()), WalkOptions::default()).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let summary = summary.unwrap();
        assert_eq!(summary.unreadable, 1);
        assert!(events.contains(&WalkEvent::Skipped {
            path: "a/b".into(),
            reason: SkipReason::Unreadable(ErrorKind::Permission),
        }));
        assert_eq!(
            paths(&events),
            [".hid/in.txt", "a/.dot", "a/one.txt", "top.txt"]
        );
    }

    #[tokio::test]
    async fn an_unreadable_root_fails_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let (summary, events) = collect(&LocalFs, &local(&missing), WalkOptions::default()).await;
        assert_eq!(summary.unwrap_err().kind(), ErrorKind::NotFound);
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn dropping_the_receiver_cancels_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        for d in 0..20 {
            let sub = dir.path().join(format!("d{d}"));
            std::fs::create_dir(&sub).unwrap();
            for f in 0..50 {
                std::fs::write(sub.join(format!("f{f}")), b"").unwrap();
            }
        }
        let (tx, mut rx) = mpsc::channel(1);
        let root = local(dir.path());
        let options = WalkOptions {
            batch: 8,
            ..WalkOptions::default()
        };
        let walker = walk(&LocalFs, &root, options, tx);
        let consumer = async {
            // Take one batch, then hang up.
            let first = rx.recv().await;
            drop(rx);
            first
        };
        let (summary, first) = futures_util::future::join(walker, consumer).await;
        let summary = summary.unwrap();
        assert!(matches!(first, Some(WalkEvent::Entries(_))));
        assert!(summary.cancelled);
        assert!(summary.entries < 1000, "{summary:?}");
    }

    /// T-6.1.13's measured numbers for a real 200k-file tree (400
    /// directories of 500 files, on `/dev/shm` when there is one): the
    /// time to the first batch and to the end of the walk, with the
    /// branch view's fields and batch size. Ignored by default (creating
    /// the tree takes a while); run with
    /// `cargo test -p duet-vfs --release --lib walking_200k -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "measurement: creates 200k files"]
    async fn walking_200k_files() {
        let base = std::path::Path::new("/dev/shm");
        let dir = if base.is_dir() {
            tempfile::tempdir_in(base).unwrap()
        } else {
            tempfile::tempdir().unwrap()
        };
        for d in 0..400 {
            let sub = dir.path().join(format!("d{d:03}/s{}", d % 7));
            std::fs::create_dir_all(&sub).unwrap();
            for f in 0..500 {
                std::fs::write(sub.join(format!("file_{f:04}.txt")), b"").unwrap();
            }
        }
        let options = WalkOptions {
            fields: ListFields::MODIFIED | ListFields::MODE,
            batch: 512,
            ..WalkOptions::default()
        };
        let (tx, mut rx) = mpsc::channel(16);
        let root = local(dir.path());
        let started = std::time::Instant::now();
        let walker = tokio::spawn(async move { walk(&LocalFs, &root, options, tx).await });
        let mut first = None;
        let mut total = 0;
        while let Some(event) = rx.recv().await {
            if let WalkEvent::Entries(entries) = event {
                first.get_or_insert_with(|| started.elapsed());
                total += entries.len();
            }
        }
        let elapsed = started.elapsed();
        let summary = walker.await.unwrap().unwrap();
        assert_eq!(total, 200_000);
        assert_eq!(summary.entries, 200_000);
        println!(
            "walk of 200k files: first batch after {:?}, all in {elapsed:?} ({} dirs)",
            first.unwrap(),
            summary.dirs
        );
    }

    /// A `MemFs` that reports another device for the directories in
    /// `mounts`, and whose `read_dir` of `hang` never yields.
    struct Scripted {
        inner: MemFs,
        mounts: Vec<&'static str>,
        /// Directories reported with one shared inode number.
        twins: Vec<&'static str>,
        /// Directories on the same device but another mount (a bind
        /// mount), as `device_of` reports them.
        binds: Vec<&'static str>,
        hang: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl FileSystem for Scripted {
        fn scheme(&self) -> &'static str {
            "scripted"
        }
        fn caps(&self) -> duet_types::Caps {
            self.inner.caps()
        }
        fn caps_for(&self, p: &VPath) -> duet_types::Caps {
            self.inner.caps_for(p)
        }
        fn read_dir(
            &self,
            p: &VPath,
            opts: ListOpts,
        ) -> futures_core::stream::BoxStream<'_, Result<Vec<crate::DirEntry>>> {
            if self.hang == Some(p.inner().as_str()) {
                return Box::pin(futures_util::stream::pending());
            }
            let dir = p.inner().as_str().to_string();
            let mounts = self.mounts.clone();
            let twins = self.twins.clone();
            Box::pin(self.inner.read_dir(p, opts).map(move |chunk| {
                chunk.map(|entries| {
                    entries
                        .into_iter()
                        .map(|mut e| {
                            let full = format!("{dir}/{}", e.name);
                            if mounts.contains(&full.as_str()) {
                                e.metadata.dev = Some(7);
                            }
                            if twins.contains(&full.as_str()) {
                                e.metadata.ino = Some(999_999);
                            }
                            e
                        })
                        .collect()
                })
            }))
        }
        async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
            self.inner.stat(p, follow).await
        }
        async fn device_of(&self, p: &VPath) -> Result<crate::DeviceIdentity> {
            let bound = self.binds.contains(&p.inner().as_str());
            Ok(crate::DeviceIdentity {
                dev: self.inner.stat(p, true).await?.dev,
                mount_id: Some(if bound { 2 } else { 1 }),
            })
        }
        async fn volume_stats(&self, p: &VPath) -> Result<crate::VolumeStats> {
            self.inner.volume_stats(p).await
        }
        async fn open_read(&self, p: &VPath) -> Result<Box<dyn crate::AsyncReadSeek>> {
            self.inner.open_read(p).await
        }
        async fn open_write(
            &self,
            p: &VPath,
            o: crate::WriteOpts,
        ) -> Result<Box<dyn crate::AsyncWriteCommit>> {
            self.inner.open_write(p, o).await
        }
        async fn create_dir(&self, p: &VPath, mode: Option<crate::Mode>) -> Result<()> {
            self.inner.create_dir(p, mode).await
        }
        async fn remove(&self, p: &VPath, kind: crate::RemoveKind) -> Result<()> {
            self.inner.remove(p, kind).await
        }
        async fn rename(&self, from: &VPath, to: &VPath, flags: crate::RenameFlags) -> Result<()> {
            self.inner.rename(from, to, flags).await
        }
        async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
            self.inner.link(source, dest).await
        }
        async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
            self.inner.symlink(target, link_path).await
        }
        async fn set_meta(&self, p: &VPath, m: &duet_types::MetaPatch) -> Result<()> {
            self.inner.set_meta(p, m).await
        }
        fn watch(
            &self,
            p: &VPath,
        ) -> Result<futures_core::stream::BoxStream<'_, crate::ChangeEvent>> {
            self.inner.watch(p)
        }
        async fn server_side_copy(
            &self,
            from: &VPath,
            to: &VPath,
            on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
        ) -> Result<crate::CopyOutcome> {
            self.inner.server_side_copy(from, to, on_progress).await
        }
    }

    fn scripted_tree(mounts: Vec<&'static str>, hang: Option<&'static str>) -> Scripted {
        let fs = MemFs::new();
        fs.put("/r/x.txt", b"x");
        fs.put("/r/mnt/far.txt", b"f");
        fs.put("/r/mnt/deeper/z.txt", b"z");
        fs.put("/r/s/y.txt", b"y");
        Scripted {
            inner: fs,
            mounts,
            twins: Vec::new(),
            binds: Vec::new(),
            hang,
        }
    }

    fn mem_root() -> VPath {
        VPath::local(UnixPathBuf::new("/r").unwrap())
    }

    #[tokio::test]
    async fn a_directory_on_another_filesystem_is_reported_not_entered() {
        let fs = scripted_tree(vec!["/r/mnt"], None);
        let (summary, events) = collect(&fs, &mem_root(), WalkOptions::default()).await;
        let summary = summary.unwrap();
        assert_eq!(paths(&events), ["s/y.txt", "x.txt"]);
        assert_eq!(summary.other_filesystem, 1);
        assert!(events.contains(&WalkEvent::Skipped {
            path: "mnt".into(),
            reason: SkipReason::OtherFilesystem,
        }));
        // Allowed to cross: it is entered.
        let options = WalkOptions {
            one_filesystem: false,
            ..WalkOptions::default()
        };
        let (summary, events) = collect(&fs, &mem_root(), options).await;
        assert_eq!(
            paths(&events),
            ["mnt/deeper/z.txt", "mnt/far.txt", "s/y.txt", "x.txt"]
        );
        assert_eq!(summary.unwrap().other_filesystem, 0);
    }

    /// A bind mount of the same filesystem below the root: same device,
    /// another mount id -- not entered either.
    #[tokio::test]
    async fn a_bind_mount_below_the_root_is_not_entered() {
        let mut fs = scripted_tree(Vec::new(), None);
        fs.binds = vec!["/r/mnt"];
        let (summary, events) = collect(&fs, &mem_root(), WalkOptions::default()).await;
        assert_eq!(paths(&events), ["s/y.txt", "x.txt"]);
        assert_eq!(summary.unwrap().other_filesystem, 1);
    }

    #[tokio::test]
    async fn cancelling_while_a_listing_never_answers_ends_the_walk() {
        let fs = scripted_tree(Vec::new(), Some("/r/s"));
        let (tx, mut rx) = mpsc::channel(8);
        let root = mem_root();
        let options = WalkOptions {
            batch: 1,
            ..WalkOptions::default()
        };
        let walker = walk(&fs, &root, options, tx);
        let consumer = async {
            // Everything outside `/r/s` (three files), then let the walk
            // settle into waiting on `/r/s`, then hang up.
            for _ in 0..3 {
                assert!(rx.recv().await.is_some());
            }
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            drop(rx);
        };
        // A hang here (the test timing out) is the failure.
        let (summary, ()) = futures_util::future::join(walker, consumer).await;
        assert!(summary.unwrap().cancelled);
    }

    #[tokio::test]
    async fn an_already_visited_directory_is_reported() {
        // `mnt` and `s` share an inode, as a bind mount (or overlayfs)
        // shows one directory twice.
        let mut fs = scripted_tree(Vec::new(), None);
        fs.twins = vec!["/r/mnt", "/r/s"];
        let (summary, events) = collect(&fs, &mem_root(), WalkOptions::default()).await;
        let summary = summary.unwrap();
        assert_eq!(summary.loops, 1);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(
                    e,
                    WalkEvent::Skipped {
                        reason: SkipReason::AlreadyVisited,
                        ..
                    }
                ))
                .count(),
            1
        );
        assert_eq!(paths(&events).len(), 3);
    }

    #[tokio::test]
    async fn a_folder_with_a_non_utf8_name_is_reported_as_such() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join(std::ffi::OsStr::from_bytes(b"bad\xff"));
        std::fs::create_dir(&bad).unwrap();
        std::fs::write(bad.join("inside.txt"), b"").unwrap();
        // One that is really called what the other is shown as.
        std::fs::create_dir(dir.path().join("bad\u{FFFD}")).unwrap();
        std::fs::write(dir.path().join("bad\u{FFFD}/real.txt"), b"").unwrap();
        std::fs::write(dir.path().join("ok.txt"), b"").unwrap();
        let (summary, events) = collect(&LocalFs, &local(dir.path()), WalkOptions::default()).await;
        let summary = summary.unwrap();
        assert_eq!(summary.undecodable, 1);
        assert_eq!(summary.unreadable, 0);
        assert!(events.iter().any(|e| matches!(
            e,
            WalkEvent::Skipped {
                reason: SkipReason::UndecodableName,
                ..
            }
        )));
        assert_eq!(paths(&events), ["bad\u{FFFD}/real.txt", "ok.txt"]);
    }

    /// The walk is backend-independent: the same tree on `MemFs`.
    #[tokio::test]
    async fn walks_any_backend() {
        let fs = MemFs::new();
        fs.put("/r/x.txt", b"x");
        fs.put("/r/s/y.txt", b"y");
        fs.put("/r/s/t/z.txt", b"z");
        fs.put_symlink("/r/s/loop", "/r");
        let root = VPath::local(UnixPathBuf::new("/r").unwrap());
        let (summary, events) = collect(&fs, &root, WalkOptions::default()).await;
        assert_eq!(paths(&events), ["s/loop", "s/t/z.txt", "s/y.txt", "x.txt"]);
        assert_eq!(summary.unwrap().dirs, 3);
    }
}
