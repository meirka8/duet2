// SPDX-License-Identifier: MIT
//! Items with the same name, from different folders, carried into one.
//!
//! A panel fed from Find Files, or the branch view, lists files from many
//! folders at once; F5/F6 puts every one of them into the one destination
//! folder under its own name. Three `mod.rs` then want one path. Before
//! the fix each replaced the one before it under "overwrite all", and a
//! move removed every source after its copy: one file of three survived.
//!
//! What must hold now, whatever the policy (`crates/duet-ops/src/planner.rs`,
//! "Items with the same name"; `executor.rs`, "A job never overwrites its
//! own output"):
//!
//! - every item arrives, the first under its own name and the others under
//!   `name (N).ext`, and the report lists each renamed one;
//! - no source is lost, in a copy or a move, on one device or across two;
//! - a job never replaces an entry it wrote itself -- not when two of its
//!   copies race for one name, not when a conflict answer's alternate name
//!   is another item's own, not when a filesystem that ignores case makes
//!   `README.md` and `readme.md` one entry, and not in a re-run or resume
//!   of the job either;
//! - a destination that existed before the job still goes through the
//!   ordinary conflict policy and prompt, unchanged.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use duet_ops::{
    CancelToken, ConflictPolicy, ConflictPrompt, ConflictResolution, ConflictResolver, Durability,
    ExecutionControl, JobId, JobKind, JobReport, Journal, Plan, PlanOptions, Step, execute,
    plan_copy, plan_from_report, plan_move,
};
use duet_types::{
    Caps, ErrorKind, MetaPatch, Metadata, Result as VfsResult, UnixPathBuf, VPath, VfsError,
};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DeviceIdentity, DirEntry,
    FileSystem, ListOpts, LocalFs, Mode, RemoveKind, RenameFlags, SyncFsOutcome, SyncHandle,
    VolumeStats, WriteOpts,
};
use futures_util::stream::BoxStream;

use crate::harness::{World, block_on, pattern, vp, write_file};
use crate::model::{Node, Tree, check_finished, check_no_content_lost, real};
use crate::scenarios::{self, SameName};
use crate::sigkill_matrix::check_all_carried_over;

/// The folder name below which [`FoldCaseFs`] ignores case.
pub const NOCASE: &str = "nocase";

/// `LocalFs`, except that below every [`NOCASE`] folder names are stored
/// and looked up folded -- lower case, trailing dots dropped (vfat,
/// exFAT), the five canonical decompositions that end in ASCII applied
/// (`;` for U+037E, `` ` `` for U+1FEF, `=`/`<`/`>` + U+0338 for
/// U+2260/U+226E/U+226F), `e` + combining acute composed to `é` -- a vfat
/// stick or an ext4 casefolding folder, as far as this suite needs one:
/// `README.md` and `readme.md`, `notes.` and `notes`, `a\u{37e}b.txt` and
/// `a;b.txt`, NFC and NFD `café.txt` name one entry there, and `stat` of
/// either reports that entry's inode.
#[derive(Default)]
pub struct FoldCaseFs {
    /// `sync` of the [`NOCASE`] folder itself fails with `EIO`: a copy's
    /// directory entry cannot be made durable after its rename.
    pub fail_folder_sync: bool,
    /// After this many successful renames, every inode number below a
    /// [`NOCASE`] folder is reported shifted: what vfat and exFAT do to an
    /// inode that was evicted from the cache and loaded again (`iunique`).
    pub renumber_after_renames: Option<usize>,
    renames: std::sync::atomic::AtomicUsize,
    /// After each of this many first `stat`s below a [`NOCASE`] folder
    /// everything there gets another number: the kernel dropping its cache
    /// between any two looks at an entry.
    pub evictions: usize,
    /// Everything below a [`NOCASE`] folder gets another number when a
    /// replacing rename starts ([`Self::replace_delay`]).
    pub evict_in_replace: bool,
    looks: std::sync::atomic::AtomicUsize,
    evicted: std::sync::atomic::AtomicU64,
    /// A rename to a path ending in this that replaces nothing waits until
    /// [`Self::evict_in_replace`] has happened.
    pub late: Option<&'static str>,
    /// Once something was renamed, listings show the first name as the second:
    /// a rename to another case, which FAT does and this one only simulates.
    pub shown_as: Option<(&'static str, &'static str)>,
    /// `stat` numbers every name apart, two links to one file as well.
    pub number_apart: bool,
    /// `stat` numbers all files alike.
    pub one_number: bool,
    /// `stat` has no number for a path that ends so ("": for any).
    pub no_number: Option<&'static str>,
    /// Right after the first rename another program saves a file of the same
    /// size at the old name.
    pub saved_after: bool,
    /// Just before the first rename into a [`NOCASE`] folder, another job
    /// makes that very rename, or (`true`) has made it with another file that
    /// had the old name for a while.
    pub same_job_twice: Option<bool>,
    /// A rename that replaces what is at its destination (no `NO_REPLACE`)
    /// waits this long first: widens the window in which two replacing
    /// twins could both decide.
    pub replace_delay: Option<std::time::Duration>,
    /// The first rename into a [`NOCASE`] folder happens and then reports
    /// `EIO`, as a remote rename whose reply was lost.
    pub lose_first_reply: bool,
    lost: std::sync::atomic::AtomicBool,
    /// The first rename into a [`NOCASE`] folder happens and then reports
    /// "already exists", as NFS answers a retransmitted rename whose first
    /// try did it.
    pub retransmit_first_rename: bool,
    retransmitted: std::sync::atomic::AtomicBool,
    /// Answers "no" to [`FileSystem::exchange_replace_supported`], as a
    /// filesystem without `RENAME_EXCHANGE` does: replaces take the
    /// destination folder's turn.
    pub no_exchange: bool,
    /// Just before the first copy is swapped into a [`NOCASE`] folder,
    /// another program replaces what is at the destination with this.
    pub before_exchange: Option<Outsider>,
    /// Answers "yes" to [`FileSystem::exchange_replace_supported`] even
    /// while renumbering inodes: what the allowlist keeps out, forced in.
    pub claim_exchange: bool,
    /// Makes the exchange path into a [`NOCASE`] folder fail one way.
    pub exchange_fault: Option<ExchangeFault>,
    exchanges: std::sync::atomic::AtomicUsize,
    /// Removals of partials that were asked for after an exchange.
    removals: std::sync::atomic::AtomicUsize,
    exchanged: std::sync::atomic::AtomicBool,
}

/// What another program puts at a destination ([`FoldCaseFs::before_exchange`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outsider {
    /// A file of its own.
    File,
    /// A directory holding `precious.txt`.
    Dir,
    /// The job's own output of this name, from the same folder, moved
    /// over the destination.
    JobOutput(&'static str),
    /// Nothing: the destination is removed.
    Gone,
}

/// How [`FoldCaseFs::exchange_fault`] makes the exchange path fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExchangeFault {
    /// Every exchange is refused without effect (`EINVAL`, a kernel
    /// without it).
    Refused,
    /// The first exchange happens and then reports `EIO`.
    AnswerLost,
    /// After an exchange, `entry_identity` of a partial fails with `EIO`.
    IdentityOfPartialFails,
    /// After an exchange, removing a partial fails with `EIO`.
    RemoveOfPartialFails,
    /// The same, but only the first time.
    FirstRemoveOfPartialFails,
    /// The second exchange (the swap back) is refused with `EIO`.
    SwapBackFails,
    /// The first exchange happens and reports `EIO`, and `entry_identity`
    /// of a partial then fails too: whether it swapped cannot be told.
    AnswerLostThenIdentityFails,
}

fn eio() -> Box<VfsError> {
    Box::new(VfsError::from_io(std::io::Error::from_raw_os_error(5)))
}

impl FoldCaseFs {
    /// `p` is a partial below a [`NOCASE`] folder and an exchange has run.
    fn partial_after_exchange(&self, p: &VPath) -> bool {
        let text = p.inner().as_str();
        text.contains(&format!("/{NOCASE}/"))
            && text.contains(".duet-partial-")
            && self.exchanges.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    fn renumbered(&self, p: &VPath, mut meta: Metadata) -> Metadata {
        if self.one_number {
            meta.ino = Some(7);
        }
        if self.number_apart {
            let name = blake3::hash(p.inner().as_str().as_bytes());
            let first = name.as_bytes().first_chunk().unwrap();
            meta.ino = Some(u64::from_le_bytes(*first));
        }
        if self
            .no_number
            .is_some_and(|end| p.inner().as_str().ends_with(end))
        {
            meta.ino = None;
        }
        let after = self.renumber_after_renames.unwrap_or(usize::MAX);
        if self.renames.load(std::sync::atomic::Ordering::SeqCst) >= after
            && p.inner().as_str().contains(&format!("/{NOCASE}/"))
        {
            meta.ino = meta.ino.map(|ino| ino + 1_000_000_000);
        }
        if p.inner().as_str().contains(&format!("/{NOCASE}/")) {
            use std::sync::atomic::Ordering::SeqCst;
            let evicted = self.evicted.load(SeqCst);
            meta.ino = meta.ino.map(|ino| ino + evicted * 10_000_000_000);
            // (A look at the folder itself does not use one up.)
            if !p.inner().as_str().ends_with("/dst")
                && self.looks.fetch_add(1, SeqCst) < self.evictions
            {
                self.evicted.fetch_add(1, SeqCst);
            }
        }
        meta
    }
}

fn fold(path: &VPath) -> VPath {
    let text = path.inner().as_str();
    let marker = format!("/{NOCASE}/");
    match text.find(&marker) {
        Some(at) => {
            let (head, tail) = text.split_at(at + marker.len());
            let folded: Vec<String> = tail
                .split('/')
                .map(|component| {
                    // vfat and exFAT drop trailing dots from every name.
                    let trimmed = component.trim_end_matches('.');
                    let component = if trimmed.is_empty() {
                        component
                    } else {
                        trimmed
                    };
                    component
                        .to_lowercase()
                        // The canonical (NFD) decompositions that end in
                        // ASCII, as a normalising casefold folder applies
                        // them...
                        .replace('\u{37e}', ";")
                        .replace('\u{1fef}', "`")
                        .replace('\u{2260}', "=\u{338}")
                        .replace('\u{226e}', "<\u{338}")
                        .replace('\u{226f}', ">\u{338}")
                        // ...and NFC for the one this suite composes.
                        .replace("e\u{301}", "\u{e9}")
                })
                .collect();
            VPath::new(
                path.mount().clone(),
                UnixPathBuf::new(&format!("{head}{}", folded.join("/"))).unwrap(),
            )
        }
        None => path.clone(),
    }
}

#[async_trait]
impl FileSystem for FoldCaseFs {
    fn scheme(&self) -> &'static str {
        LocalFs.scheme()
    }
    fn caps(&self) -> Caps {
        LocalFs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, VfsResult<Vec<DirEntry>>> {
        use futures_util::StreamExt;
        let shown = |mut entries: Vec<DirEntry>| {
            if let Some((name, shown)) = self.shown_as
                && self.renames.load(std::sync::atomic::Ordering::SeqCst) > 0
            {
                for entry in entries.iter_mut().filter(|entry| entry.name == name) {
                    entry.name = shown.into();
                }
            }
            entries
        };
        LocalFs
            .read_dir(&fold(p), opts)
            .map(move |entries| entries.map(shown))
            .boxed()
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        Ok(self.renumbered(p, LocalFs.stat(&fold(p), follow).await?))
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        LocalFs.volume_stats(&fold(p)).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        LocalFs.open_read(&fold(p)).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        LocalFs.open_write(&fold(p), o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        LocalFs.create_dir(&fold(p), mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        if self.partial_after_exchange(p) {
            let earlier = self
                .removals
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.exchange_fault {
                Some(ExchangeFault::RemoveOfPartialFails) => return Err(eio()),
                Some(ExchangeFault::FirstRemoveOfPartialFails) if earlier == 0 => {
                    return Err(eio());
                }
                _ => {}
            }
        }
        LocalFs.remove(&fold(p), kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        if self.saved_after && !self.lost.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let size = std::fs::metadata(real(from)).unwrap().len();
            LocalFs.rename(&fold(from), &fold(to), flags).await?;
            write_file(&real(from), &vec![b's'; size as usize]);
            return Ok(());
        }
        if let Some(another) = self.same_job_twice
            && to.inner().as_str().contains(&format!("/{NOCASE}/"))
            && !self.lost.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            if another {
                write_file(&real(&fold(to)), b"theirs");
            } else {
                std::fs::rename(real(from), real(&fold(to))).expect("the other job");
            }
        }
        if let Some(outsider) = self.before_exchange
            && flags.contains(RenameFlags::EXCHANGE)
            && to.inner().as_str().contains(&format!("/{NOCASE}/"))
            && !self
                .exchanged
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let at = real(&fold(to));
            match outsider {
                Outsider::File => {
                    std::fs::remove_file(&at).expect("outsider: remove");
                    write_file(&at, b"the outsider's own file");
                }
                Outsider::Dir => {
                    std::fs::remove_file(&at).expect("outsider: remove");
                    write_file(&at.join("precious.txt"), b"precious");
                }
                Outsider::Gone => std::fs::remove_file(&at).expect("outsider: remove"),
                Outsider::JobOutput(name) => {
                    // The job's copies of small files may run side by side:
                    // wait for that output to be published.
                    let output = at.with_file_name(name);
                    let mut moved = std::fs::rename(&output, &at);
                    for _ in 0..1000 {
                        if moved.is_ok() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        moved = std::fs::rename(&output, &at);
                    }
                    moved.expect("outsider: move");
                }
            }
        }
        let exchange = flags.contains(RenameFlags::EXCHANGE)
            && to.inner().as_str().contains(&format!("/{NOCASE}/"));
        if exchange {
            let n = self
                .exchanges
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.exchange_fault {
                Some(ExchangeFault::Refused) => {
                    return Err(Box::new(VfsError::from_io(
                        std::io::Error::from_raw_os_error(22),
                    )));
                }
                Some(ExchangeFault::SwapBackFails) if n == 1 => return Err(eio()),
                Some(ExchangeFault::AnswerLost | ExchangeFault::AnswerLostThenIdentityFails)
                    if n == 0 =>
                {
                    LocalFs.rename(&fold(from), &fold(to), flags).await?;
                    return Err(eio());
                }
                _ => {}
            }
        }
        if self
            .late
            .is_some_and(|name| to.inner().as_str().ends_with(name))
            && flags.contains(RenameFlags::NO_REPLACE)
        {
            for _ in 0..500 {
                if self.evicted.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        if let Some(delay) = self.replace_delay
            && !flags.contains(RenameFlags::NO_REPLACE)
        {
            if self.evict_in_replace {
                self.evicted
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            tokio::time::sleep(delay).await;
        }
        LocalFs.rename(&fold(from), &fold(to), flags).await?;
        self.renames
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.retransmit_first_rename
            && to.inner().as_str().contains(&format!("/{NOCASE}/"))
            && !to.inner().as_str().contains(".duet-partial")
            && !self
                .retransmitted
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(Box::new(VfsError::new(
                ErrorKind::Conflict,
                "exists (answer to a retransmitted rename)",
            )));
        }
        if self.lose_first_reply
            && to.inner().as_str().contains(&format!("/{NOCASE}/"))
            && !to.inner().as_str().contains(".duet-partial")
            && !self.lost.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(Box::new(VfsError::from_io(
                std::io::Error::from_raw_os_error(5),
            )));
        }
        Ok(())
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        LocalFs.link(&fold(source), &fold(dest)).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        LocalFs.symlink(target, &fold(link_path)).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
        LocalFs.set_meta(&fold(p), m).await
    }
    fn watch(&self, p: &VPath) -> VfsResult<BoxStream<'_, ChangeEvent>> {
        LocalFs.watch(&fold(p))
    }
    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> VfsResult<CopyOutcome> {
        LocalFs
            .server_side_copy(&fold(from), &fold(to), on_progress)
            .await
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        if self.fail_folder_sync && p.inner().as_str().ends_with(&format!("/{NOCASE}")) {
            return Err(Box::new(VfsError::from_io(
                std::io::Error::from_raw_os_error(5),
            )));
        }
        LocalFs.sync(&fold(p)).await
    }
    async fn entry_is_only_a_name(&self, _: &VPath) -> bool {
        true
    }
    async fn sync_fs(&self, p: &VPath) -> VfsResult<SyncFsOutcome> {
        LocalFs.sync_fs(&fold(p)).await
    }
    async fn sync_handle(&self, p: &VPath) -> VfsResult<Option<Box<dyn SyncHandle>>> {
        LocalFs.sync_handle(&fold(p)).await
    }
    fn sync_handles_supported(&self) -> bool {
        LocalFs.sync_handles_supported()
    }
    async fn device_of(&self, p: &VPath) -> VfsResult<DeviceIdentity> {
        LocalFs.device_of(&fold(p)).await
    }
    async fn entry_identity(&self, p: &VPath) -> VfsResult<duet_vfs::EntryIdentity> {
        if matches!(
            self.exchange_fault,
            Some(
                ExchangeFault::IdentityOfPartialFails | ExchangeFault::AnswerLostThenIdentityFails
            )
        ) && self.partial_after_exchange(p)
        {
            return Err(eio());
        }
        let meta = self.stat(p, false).await?;
        Ok(duet_vfs::EntryIdentity {
            dev: meta.dev,
            ino: meta.ino,
            is_dir: Some(meta.is_dir()),
            made: meta.created.map(|created| (meta.kind, created)),
            mount: None,
        })
    }
    /// What the folder underneath answers -- unless this one renumbers
    /// inodes (vfat, exFAT) or is told to say no.
    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        !self.no_exchange
            && (self.claim_exchange || self.renumber_after_renames.is_none())
            && LocalFs.exchange_replace_supported(&fold(p)).await
    }
    /// (Of the folder that is there: no answer is a no, and then a failure
    /// that another test simulates on the same drive counts for this one.)
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        LocalFs.journal_is_certain(&fold(p)).await
    }
}

/// `LocalFs`, except that every read of `failing` fails with `EIO` while
/// `failing` is set -- a source that cannot be read this time.
struct FailReadsOf {
    failing: Mutex<Option<VPath>>,
}

impl FailReadsOf {
    fn check(&self, p: &VPath) -> VfsResult<()> {
        if self.failing.lock().unwrap().as_ref() == Some(p) {
            return Err(Box::new(
                VfsError::new(ErrorKind::Fatal, "injected read error").with_path(p.clone()),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl FileSystem for FailReadsOf {
    fn scheme(&self) -> &'static str {
        LocalFs.scheme()
    }
    fn caps(&self) -> Caps {
        LocalFs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, VfsResult<Vec<DirEntry>>> {
        LocalFs.read_dir(p, opts)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        LocalFs.stat(p, follow).await
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        self.check(p)?;
        LocalFs.open_read(p).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        LocalFs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        LocalFs.create_dir(p, mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        LocalFs.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        self.check(from)?;
        LocalFs.rename(from, to, flags).await
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        LocalFs.link(source, dest).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        LocalFs.symlink(target, link_path).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
        LocalFs.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> VfsResult<BoxStream<'_, ChangeEvent>> {
        LocalFs.watch(p)
    }
    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> VfsResult<CopyOutcome> {
        self.check(from)?;
        LocalFs.server_side_copy(from, to, on_progress).await
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        LocalFs.sync(p).await
    }
    async fn sync_fs(&self, p: &VPath) -> VfsResult<SyncFsOutcome> {
        LocalFs.sync_fs(p).await
    }
    async fn device_of(&self, p: &VPath) -> VfsResult<DeviceIdentity> {
        LocalFs.device_of(p).await
    }
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        LocalFs.journal_is_certain(p).await
    }
}

/// A conflict resolver that answers from a script and remembers every
/// prompt. A prompt beyond the script is a test failure.
struct Scripted {
    answers: Mutex<VecDeque<ConflictResolution>>,
    prompts: Mutex<Vec<ConflictPrompt>>,
}

impl Scripted {
    fn new(answers: Vec<ConflictResolution>) -> Arc<Scripted> {
        Arc::new(Scripted {
            answers: Mutex::new(answers.into()),
            prompts: Mutex::new(Vec::new()),
        })
    }

    fn prompts(&self) -> Vec<ConflictPrompt> {
        self.prompts.lock().unwrap().clone()
    }
}

impl ConflictResolver for Scripted {
    fn resolve(&self, prompt: &ConflictPrompt) -> ConflictResolution {
        self.prompts.lock().unwrap().push(prompt.clone());
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("a prompt nobody expected: {prompt:?}"))
    }
}

fn run(
    fs: Arc<dyn FileSystem>,
    world: &World,
    job: u64,
    kind: JobKind,
    plan: Plan,
    concurrency: usize,
    resolver: Option<Arc<dyn ConflictResolver>>,
) -> JobReport {
    let journal = Journal::open(JobId(job), &world.state).expect("open journal");
    block_on(async move {
        let (events, _keep) = tokio::sync::mpsc::unbounded_channel();
        execute(
            fs,
            JobId(job),
            kind,
            plan,
            journal,
            concurrency,
            events,
            ExecutionControl::new(),
            resolver,
        )
        .await
    })
}

/// Of two twins `a` and `b` (sources) planned to `a_dest` and another
/// name, which one won and which was refused -- read from the one
/// `Conflict` failure in `report`. Copies of a batch start as tasks of
/// their own, so either may publish first.
#[track_caller]
fn winner_and_loser<'p>(
    report: &duet_ops::JobReport,
    a: &'p Path,
    a_dest: &Path,
    b: &'p Path,
) -> (&'p Path, &'p Path) {
    let refused: Vec<_> = report
        .errors
        .iter()
        .filter(|e| e.kind == ErrorKind::Conflict)
        .collect();
    assert_eq!(refused.len(), 1, "exactly one twin is refused: {report:?}");
    if real(refused[0].path.as_ref().expect("a refusal names its path")) == a_dest {
        (b, a)
    } else {
        (a, b)
    }
}

fn content(tree: &Tree, path: &Path) -> Option<(u64, [u8; 32])> {
    match tree.get(path) {
        Some(Node::File { len, hash, .. }) => Some((*len, *hash)),
        _ => None,
    }
}

#[track_caller]
fn assert_holds(tree: &Tree, path: &Path, before: &Tree, source: &Path) {
    let want = content(before, source).expect("the source existed before the job");
    assert_eq!(
        content(tree, path),
        Some(want),
        "{} must hold exactly what {} held",
        path.display(),
        source.display()
    );
}

/// The whole contract for a fixture run once, fault-free: finished as the
/// plan says, every item carried over to its own name, nothing lost, no
/// error or skip, and the report naming every renamed item.
#[track_caller]
fn check_clean_run(shape: SameName, kind: JobKind, across_devices: bool) {
    let world = if across_devices {
        World::with_second_device()
    } else {
        World::new()
    };
    let scenario = scenarios::same_name(&world, shape, kind, across_devices);
    let before = world.capture();
    let report = run(
        Arc::new(LocalFs),
        &world,
        1,
        kind,
        scenario.plan.clone(),
        4,
        None,
    );
    let context = format!("{shape:?} {kind:?} across devices: {across_devices}");
    assert!(
        report.errors.is_empty() && report.skipped.is_empty(),
        "{context}: {report:?}"
    );
    let after = world.capture();
    check_finished(&before, &scenario.plan, &after)
        .unwrap_or_else(|why| panic!("{context}: {why}"));
    check_all_carried_over(&scenario, &before, &after)
        .unwrap_or_else(|why| panic!("{context}: {why}"));
    check_no_content_lost(&before, &after, &[]).unwrap_or_else(|why| panic!("{context}: {why}"));
    assert_eq!(report.renamed.len(), 2, "{context}: {report:?}");
    let verb = if kind == JobKind::Move {
        "moved"
    } else {
        "copied"
    };
    for (renamed, planned) in report.renamed.iter().zip(&scenario.plan.renamed) {
        assert_eq!(renamed.dest, planned.dest);
        assert!(
            renamed.reason.contains(&format!("was {verb} as"))
                && renamed
                    .reason
                    .contains("another item in this job is also named"),
            "{context}: {}",
            renamed.reason
        );
    }
    assert!(
        after.partials().is_empty(),
        "{context}: {:?}",
        after.partials()
    );
}

/// The bug as it was reported: F6 of three `mod.rs` with "overwrite all".
#[test]
fn f6_move_of_three_mod_rs_from_different_folders_with_overwrite_all_keeps_all_three() {
    check_clean_run(SameName::Files, JobKind::Move, false);
    check_clean_run(SameName::Files, JobKind::Move, true);
}

#[test]
fn f5_copy_of_three_mod_rs_from_different_folders_with_overwrite_all_keeps_all_three() {
    check_clean_run(SameName::Files, JobKind::Copy, false);
    check_clean_run(SameName::Files, JobKind::Copy, true);
}

/// Two folders called `src` and a file called `src`: each is carried over
/// whole under a name of its own (symlink inside included), never merged.
#[test]
fn folders_and_a_file_of_the_same_name_are_each_carried_over_whole() {
    for kind in [JobKind::Copy, JobKind::Move] {
        for across in [false, true] {
            check_clean_run(SameName::Folders, kind, across);
        }
    }
}

/// Under "ask", the items of the job are never compared with each other:
/// no prompt at all when the destination is empty, and exactly the one
/// prompt -- about the file that was there -- when it is not.
#[test]
fn ask_prompts_only_about_a_destination_that_existed_before_the_job() {
    let world = World::new();
    let scenario = scenarios::same_name(&world, SameName::Files, JobKind::Move, false);
    let resolver = Scripted::new(Vec::new());
    let report = run(
        Arc::new(LocalFs),
        &world,
        1,
        JobKind::Move,
        scenario.plan,
        4,
        Some(resolver.clone()),
    );
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(resolver.prompts().is_empty(), "{:?}", resolver.prompts());

    // Again, with a `mod.rs` already in the destination.
    let world = World::new();
    let dst = world.root.join("dst");
    write_file(&dst.join("mod.rs"), &pattern(99, 1234));
    let scenario = scenarios::same_name(&world, SameName::Files, JobKind::Move, false);
    let before = world.capture();
    let resolver = Scripted::new(vec![ConflictResolution::apply_to_all(
        ConflictPolicy::Overwrite,
    )]);
    let report = run(
        Arc::new(LocalFs),
        &world,
        1,
        JobKind::Move,
        scenario.plan,
        4,
        Some(resolver.clone()),
    );
    assert!(report.errors.is_empty(), "{report:?}");
    let prompts = resolver.prompts();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert_eq!(real(&prompts[0].dest), dst.join("mod.rs"));
    assert_eq!(real(&prompts[0].source), world.root.join("a/mod.rs"));
    let after = world.capture();
    // The user chose to replace the file that was there; the job's own
    // items are all there.
    assert_holds(
        &after,
        &dst.join("mod.rs"),
        &before,
        &world.root.join("a/mod.rs"),
    );
    assert_holds(
        &after,
        &dst.join("mod (2).rs"),
        &before,
        &world.root.join("b/mod.rs"),
    );
    assert_holds(
        &after,
        &dst.join("mod (3).rs"),
        &before,
        &world.root.join("c/mod.rs"),
    );
}

/// "Skip" for a name that existed before the job skips that item alone,
/// exactly as before: the file that was there and the skipped source stay
/// as they were, and the other two items arrive.
#[test]
fn skip_for_a_destination_that_existed_before_the_job_is_unchanged() {
    let world = World::with_second_device();
    let dst = world.far().join("dst");
    write_file(&dst.join("mod.rs"), &pattern(99, 1234));
    let mut scenario = scenarios::same_name(&world, SameName::Files, JobKind::Move, true);
    scenario.plan.options.default_conflict = ConflictPolicy::Skip;
    let before = world.capture();
    let report = run(
        Arc::new(LocalFs),
        &world,
        1,
        JobKind::Move,
        scenario.plan,
        4,
        None,
    );
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    let after = world.capture();
    assert_eq!(
        after.get(&dst.join("mod.rs")),
        before.get(&dst.join("mod.rs"))
    );
    let a = world.root.join("a/mod.rs");
    assert_eq!(
        after.get(&a),
        before.get(&a),
        "the skipped item keeps its source"
    );
    assert_holds(
        &after,
        &dst.join("mod (2).rs"),
        &before,
        &world.root.join("b/mod.rs"),
    );
    assert_holds(
        &after,
        &dst.join("mod (3).rs"),
        &before,
        &world.root.join("c/mod.rs"),
    );
    check_no_content_lost(&before, &after, &[]).unwrap();
}

/// The executor's backstop, for a plan that gives two steps one
/// destination (not what `plan_copy`/`plan_move` produce, but what any
/// other plan could): two copies of one batch racing for one name, under
/// "overwrite all", in every durability mode. Exactly one wins; the other
/// fails and replaces nothing; in a move, the loser keeps its source.
#[test]
fn two_copies_racing_for_one_name_never_replace_each_other() {
    for durability in [Durability::Batched, Durability::PerFile, Durability::None] {
        for round in 0..12 {
            for moving in [false, true] {
                let world = World::new();
                let a = world.root.join("a/mod.rs");
                let b = world.root.join("b/mod.rs");
                write_file(&a, &pattern(70 + round, 40_000));
                write_file(&b, &pattern(80 + round, 30_000));
                let dest = world.root.join("dst/mod.rs");
                std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
                let mut steps = vec![
                    Step::CopyFile {
                        source: vp(&a),
                        dest: vp(&dest),
                        size: 40_000,
                        conflict: None,
                    },
                    Step::CopyFile {
                        source: vp(&b),
                        dest: vp(&dest),
                        size: 30_000,
                        conflict: None,
                    },
                ];
                if moving {
                    for (i, source) in [&a, &b].into_iter().enumerate() {
                        steps.push(Step::Remove {
                            target: vp(source),
                            mode: duet_ops::RemoveMode::File,
                            depends_on: Some(i as u32),
                        });
                    }
                }
                let plan = Plan::new(
                    steps,
                    PlanOptions {
                        default_conflict: ConflictPolicy::Overwrite,
                        durability,
                        ..PlanOptions::default()
                    },
                );
                let before = world.capture();
                let kind = if moving { JobKind::Move } else { JobKind::Copy };
                let report = run(Arc::new(LocalFs), &world, 1, kind, plan, 4, None);
                let context = format!("{durability:?} round {round} move {moving}");
                assert_eq!(report.errors.len(), 1, "{context}: {report:?}");
                let error = &report.errors[0];
                assert_eq!(error.kind, ErrorKind::Conflict, "{context}: {error:?}");
                assert!(
                    error.message.contains("already written by this job"),
                    "{context}: {error:?}"
                );
                let after = world.capture();
                let (winner, loser) = if error.step_index == 1 {
                    (&a, &b)
                } else {
                    (&b, &a)
                };
                assert_holds(&after, &dest, &before, winner);
                assert_eq!(
                    after.get(loser),
                    before.get(loser),
                    "{context}: the item that lost keeps its source"
                );
                check_no_content_lost(&before, &after, &[]).unwrap_or_else(|why| {
                    panic!("{context}: {why}");
                });
                assert!(
                    after.partials().is_empty(),
                    "{context}: {:?}",
                    after.partials()
                );
            }
        }
    }
}

/// The auditor's case: `dst/mod.rs` was there before the job; the planner
/// sends `a/mod.rs` to `mod.rs` and `b/mod.rs` to `mod (2).rs`; the user
/// answers "auto-rename" for `a`. That answer must not take `mod (2).rs`,
/// the name the plan gives `b` -- `a` goes to `mod (3).rs` and `b` arrives
/// at its own name. Then `b`'s source is made unreadable for the first
/// run, and "re-run failed" with "overwrite" must still not touch `a`'s
/// copy, whose source a move has removed.
#[test]
fn an_auto_rename_answer_never_takes_a_name_the_plan_gives_another_item() {
    for across in [false, true] {
        for b_fails_first in [false, true] {
            let world = if across {
                World::with_second_device()
            } else {
                World::new()
            };
            let dst = if across {
                world.far().join("dst")
            } else {
                world.root.join("dst")
            };
            write_file(&dst.join("mod.rs"), &pattern(90, 500));
            let a = world.root.join("a/mod.rs");
            let b = world.root.join("b/mod.rs");
            write_file(&a, &pattern(91, 5000));
            write_file(&b, &pattern(92, 6000));
            let plan = block_on(plan_move(
                &LocalFs,
                &[vp(&a), vp(&b)],
                &vp(&dst),
                PlanOptions::default(),
                &CancelToken::new(),
            ))
            .unwrap();
            assert_eq!(plan.renamed.len(), 1);
            let before = world.capture();
            let fs = Arc::new(FailReadsOf {
                failing: Mutex::new(b_fails_first.then(|| vp(&b))),
            });
            let resolver =
                Scripted::new(vec![ConflictResolution::once(ConflictPolicy::AutoRename)]);
            let report = run(
                fs.clone(),
                &world,
                1,
                JobKind::Move,
                plan.clone(),
                1,
                Some(resolver.clone()),
            );
            let context = format!("across {across} b fails first {b_fails_first}");
            assert_eq!(
                resolver.prompts().len(),
                1,
                "{context}: {:?}",
                resolver.prompts()
            );
            let after = world.capture();
            assert_eq!(
                after.get(&dst.join("mod.rs")),
                before.get(&dst.join("mod.rs"))
            );
            assert_holds(&after, &dst.join("mod (3).rs"), &before, &a);
            assert_eq!(report.landed.len(), 1, "{context}: {report:?}");
            assert_eq!(real(&report.landed[0].dest), dst.join("mod (3).rs"));
            if !b_fails_first {
                assert!(report.errors.is_empty(), "{context}: {report:?}");
                assert_holds(&after, &dst.join("mod (2).rs"), &before, &b);
                check_no_content_lost(&before, &after, &[]).unwrap();
                continue;
            }
            assert_eq!(
                after.get(&b),
                before.get(&b),
                "{context}: b keeps its source"
            );
            *fs.failing.lock().unwrap() = None;
            let rerun = plan_from_report(&plan, &report);
            assert!(
                rerun.claimed.contains(&vp(&dst.join("mod (3).rs"))),
                "{context}: {rerun:?}"
            );
            let resolver = Scripted::new(vec![ConflictResolution::apply_to_all(
                ConflictPolicy::Overwrite,
            )]);
            let report = run(fs, &world, 2, JobKind::Move, rerun, 1, Some(resolver));
            assert!(report.errors.is_empty(), "{context}: {report:?}");
            let finished = world.capture();
            assert_holds(&finished, &dst.join("mod (3).rs"), &before, &a);
            assert_holds(&finished, &dst.join("mod (2).rs"), &before, &b);
            assert_eq!(
                finished.get(&dst.join("mod.rs")),
                before.get(&dst.join("mod.rs"))
            );
            check_no_content_lost(&before, &finished, &[]).unwrap();
        }
    }
}

/// The literal case: an item called `x (2).txt` and an "auto-rename" answer
/// for `x.txt`. The answer goes to `x (3).txt`; both items arrive; a
/// re-run under "overwrite" changes nothing.
#[test]
fn an_auto_rename_answer_skips_a_name_another_item_is_literally_called() {
    let world = World::with_second_device();
    let dst = world.far().join("dst");
    write_file(&dst.join("x.txt"), &pattern(90, 500));
    let a = world.root.join("a/x.txt");
    let b = world.root.join("b/x (2).txt");
    write_file(&a, &pattern(91, 5000));
    write_file(&b, &pattern(92, 6000));
    let plan = block_on(plan_move(
        &LocalFs,
        &[vp(&a), vp(&b)],
        &vp(&dst),
        PlanOptions {
            durability: Durability::PerFile,
            ..PlanOptions::default()
        },
        &CancelToken::new(),
    ))
    .unwrap();
    assert!(
        plan.renamed.is_empty(),
        "the two names differ: {:?}",
        plan.renamed
    );
    let before = world.capture();
    let resolver = Scripted::new(vec![ConflictResolution::once(ConflictPolicy::AutoRename)]);
    let report = run(
        Arc::new(LocalFs),
        &world,
        1,
        JobKind::Move,
        plan.clone(),
        1,
        Some(resolver.clone()),
    );
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(resolver.prompts().len(), 1, "{:?}", resolver.prompts());
    let after = world.capture();
    assert_eq!(
        after.get(&dst.join("x.txt")),
        before.get(&dst.join("x.txt"))
    );
    assert_holds(&after, &dst.join("x (3).txt"), &before, &a);
    assert_holds(&after, &dst.join("x (2).txt"), &before, &b);

    // A re-run of everything the plan holds, under "overwrite": what the
    // first run put at `x (3).txt` is claimed and is not replaced.
    let everything = duet_ops::JobReport {
        errors: (0..plan.steps.len() as u32)
            .map(|step_index| duet_ops::StepFailure {
                step_index,
                path: None,
                kind: ErrorKind::Fatal,
                message: String::new(),
            })
            .collect(),
        landed: report.landed.clone(),
        ..duet_ops::JobReport::default()
    };
    let rerun = plan_from_report(&plan, &everything);
    assert!(
        rerun.claimed.contains(&vp(&dst.join("x (3).txt"))),
        "{rerun:?}"
    );
    let _ = run(
        Arc::new(LocalFs),
        &world,
        2,
        JobKind::Move,
        rerun,
        1,
        Some(Scripted::new(vec![ConflictResolution::apply_to_all(
            ConflictPolicy::Overwrite,
        )])),
    );
    let again = world.capture();
    assert_holds(&again, &dst.join("x (3).txt"), &before, &a);
    assert_holds(&again, &dst.join("x (2).txt"), &before, &b);
    check_no_content_lost(&before, &again, &[]).unwrap();
}

/// `README.md` and `readme.md` are two names to the planner and one entry
/// to a vfat stick. The second is refused, whatever the policy, in the run
/// and in a re-run of what failed; nothing is lost.
#[test]
fn case_twins_on_a_filesystem_that_ignores_case_never_replace_each_other() {
    for kind in [JobKind::Move, JobKind::Copy] {
        let world = World::new();
        let a = world.root.join("a/README.md");
        let b = world.root.join("b/readme.md");
        write_file(&a, &pattern(60, 7000));
        write_file(&b, &pattern(61, 9000));
        let dst = world.root.join(NOCASE);
        std::fs::create_dir_all(&dst).unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(FoldCaseFs::default());
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let sources = [vp(&a), vp(&b)];
        let plan = block_on(async {
            match kind {
                JobKind::Move => {
                    plan_move(&*fs, &sources, &vp(&dst), options, &CancelToken::new()).await
                }
                _ => plan_copy(&*fs, &sources, &vp(&dst), options, &CancelToken::new()).await,
            }
        })
        .unwrap();
        let before = world.capture();
        let report = run(Arc::clone(&fs), &world, 1, kind, plan.clone(), 4, None);
        let context = format!("{kind:?}");
        let refused: Vec<_> = report
            .errors
            .iter()
            .filter(|e| e.kind == ErrorKind::Conflict)
            .collect();
        assert_eq!(refused.len(), 1, "{context}: {report:?}");
        let after = world.capture();
        // One entry on the stick, holding whichever of the two won.
        let stored = dst.join("readme.md");
        let winner = if real(refused[0].path.as_ref().unwrap()) == dst.join("readme.md") {
            &a
        } else {
            &b
        };
        let loser = if winner == &a { &b } else { &a };
        assert_holds(&after, &stored, &before, winner);
        assert_eq!(
            after.get(loser),
            before.get(loser),
            "{context}: loser keeps its source"
        );
        check_no_content_lost(&before, &after, &[]).unwrap();

        // "Re-run failed": a new job, to which the first one's output is a
        // file that was there -- except that the plan says it is the job's.
        let rerun = plan_from_report(&plan, &report);
        assert!(!rerun.claimed.is_empty(), "{context}: {rerun:?}");
        let report = run(Arc::clone(&fs), &world, 2, kind, rerun, 4, None);
        assert!(
            report.errors.iter().any(|e| e.kind == ErrorKind::Conflict),
            "{context}: {report:?}"
        );
        let again = world.capture();
        assert_holds(&again, &stored, &before, winner);
        assert_eq!(again.get(loser), before.get(loser));
        check_no_content_lost(&before, &again, &[]).unwrap();
    }
}

/// An item that failed is re-run under the name the plan gave it, and the
/// re-run's report still says where it went; the items that did arrive
/// are not touched.
#[test]
fn a_rerun_of_a_renamed_item_uses_its_planned_name_and_overwrites_nothing() {
    let world = World::with_second_device();
    let scenario = scenarios::same_name(&world, SameName::Files, JobKind::Move, true);
    let dst = world.far().join("dst");
    let c = world.root.join("c/mod.rs");
    let fs = Arc::new(FailReadsOf {
        failing: Mutex::new(Some(vp(&c))),
    });
    let before = world.capture();
    let report = run(
        fs.clone(),
        &world,
        1,
        JobKind::Move,
        scenario.plan.clone(),
        4,
        None,
    );
    assert!(!report.errors.is_empty(), "{report:?}");
    assert_eq!(
        report.renamed.len(),
        1,
        "only b's renamed copy arrived: {report:?}"
    );
    let after = world.capture();
    assert_eq!(
        after.get(&c),
        before.get(&c),
        "c could not be read and keeps its source"
    );
    assert!(after.get(&dst.join("mod (3).rs")).is_none());

    *fs.failing.lock().unwrap() = None;
    let rerun = plan_from_report(&scenario.plan, &report);
    assert!(
        rerun.steps.iter().any(|step| matches!(
            step,
            Step::CopyFile { dest, .. } if real(dest) == dst.join("mod (3).rs")
        )),
        "{rerun:?}"
    );
    let report = run(fs, &world, 2, JobKind::Move, rerun, 4, None);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.renamed.len(), 1, "{report:?}");
    assert_eq!(real(&report.renamed[0].dest), dst.join("mod (3).rs"));
    let finished = world.capture();
    check_all_carried_over(&scenario, &before, &finished).unwrap();
    check_no_content_lost(&before, &finished, &[]).unwrap();
}

/// Two symlinks called `link` (with different targets) and a file called
/// `link`: each arrives as itself -- a link with its own text, the file
/// with its content -- under a name of its own.
#[test]
fn symlinks_of_the_same_name_each_arrive_as_themselves() {
    for kind in [JobKind::Copy, JobKind::Move] {
        for across in [false, true] {
            let world = if across {
                World::with_second_device()
            } else {
                World::new()
            };
            let root = world.root.clone();
            std::fs::create_dir_all(root.join("a")).unwrap();
            std::fs::create_dir_all(root.join("b")).unwrap();
            std::os::unix::fs::symlink("../first/target", root.join("a/link")).unwrap();
            std::os::unix::fs::symlink("second", root.join("b/link")).unwrap();
            write_file(&root.join("c/link"), &pattern(65, 3333));
            let dst = if across {
                world.far().join("dst")
            } else {
                root.join("dst")
            };
            std::fs::create_dir_all(&dst).unwrap();
            let sources = [
                vp(&root.join("a/link")),
                vp(&root.join("b/link")),
                vp(&root.join("c/link")),
            ];
            let options = PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            };
            let plan = block_on(async {
                if kind == JobKind::Move {
                    plan_move(&LocalFs, &sources, &vp(&dst), options, &CancelToken::new()).await
                } else {
                    plan_copy(&LocalFs, &sources, &vp(&dst), options, &CancelToken::new()).await
                }
            })
            .unwrap();
            let before = world.capture();
            let report = run(Arc::new(LocalFs), &world, 1, kind, plan, 4, None);
            let context = format!("{kind:?} across devices: {across}");
            assert!(
                report.errors.is_empty() && report.skipped.is_empty(),
                "{context}: {report:?}"
            );
            assert_eq!(report.renamed.len(), 2, "{context}: {report:?}");
            assert_eq!(
                std::fs::read_link(dst.join("link")).unwrap(),
                Path::new("../first/target"),
                "{context}"
            );
            assert_eq!(
                std::fs::read_link(dst.join("link (2)")).unwrap(),
                Path::new("second"),
                "{context}"
            );
            assert_eq!(
                std::fs::read(dst.join("link (3)")).unwrap(),
                pattern(65, 3333),
                "{context}"
            );
            let moved = kind == JobKind::Move;
            for source in ["a/link", "b/link", "c/link"] {
                assert_eq!(
                    std::fs::symlink_metadata(root.join(source)).is_err(),
                    moved,
                    "{context}: {source}"
                );
            }
            check_no_content_lost(&before, &world.capture(), &[]).unwrap();
        }
    }
}

/// NFC and NFD `café.txt` are two names to the planner and to a case fold,
/// and one entry on a folder that normalises (ext4/f2fs casefolding). The
/// second is refused by inode, whatever the policy; in a move its source
/// stays.
#[test]
fn nfc_and_nfd_twins_on_a_normalising_folder_never_replace_each_other() {
    for kind in [JobKind::Move, JobKind::Copy] {
        let world = World::new();
        let a = world.root.join("a/caf\u{e9}.txt");
        let b = world.root.join("b/cafe\u{301}.txt");
        write_file(&a, &pattern(62, 7000));
        write_file(&b, &pattern(63, 9000));
        let dst = world.root.join(NOCASE);
        std::fs::create_dir_all(&dst).unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(FoldCaseFs::default());
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            // One copy at a time and published in order: `a` first.
            durability: Durability::PerFile,
            ..PlanOptions::default()
        };
        let sources = [vp(&a), vp(&b)];
        let plan = block_on(async {
            match kind {
                JobKind::Move => {
                    plan_move(&*fs, &sources, &vp(&dst), options, &CancelToken::new()).await
                }
                _ => plan_copy(&*fs, &sources, &vp(&dst), options, &CancelToken::new()).await,
            }
        })
        .unwrap();
        assert!(plan.renamed.is_empty(), "two names to the planner");
        let before = world.capture();
        let report = run(Arc::clone(&fs), &world, 1, kind, plan, 1, None);
        let context = format!("{kind:?}");
        let (winner, loser) = winner_and_loser(&report, &a, &dst.join("caf\u{e9}.txt"), &b);
        let after = world.capture();
        assert_holds(&after, &dst.join("caf\u{e9}.txt"), &before, winner);
        assert_eq!(
            after.get(loser),
            before.get(loser),
            "{context}: the refused twin keeps its source"
        );
        check_no_content_lost(&before, &after, &[]).unwrap();
    }
}

/// One twin's copy is renamed into place and then its folder cannot be
/// flushed: the step fails, but what it published is the job's. The other
/// twin must not replace it.
#[test]
fn a_published_copy_whose_flush_failed_is_still_never_replaced() {
    let world = World::new();
    let a = world.root.join("a/README.md");
    let b = world.root.join("b/readme.md");
    write_file(&a, &pattern(64, 7000));
    write_file(&b, &pattern(65, 9000));
    let dst = world.root.join(NOCASE);
    std::fs::create_dir_all(&dst).unwrap();
    let fs: Arc<dyn FileSystem> = Arc::new(FoldCaseFs {
        fail_folder_sync: true,
        ..FoldCaseFs::default()
    });
    let plan = block_on(plan_copy(
        &*fs,
        &[vp(&a), vp(&b)],
        &vp(&dst),
        PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            durability: Durability::PerFile,
            ..PlanOptions::default()
        },
        &CancelToken::new(),
    ))
    .unwrap();
    let before = world.capture();
    // Whichever copy publishes first fails its flush; the other twin must
    // be refused, so the protected content is the first one's.
    let report = run(Arc::clone(&fs), &world, 1, JobKind::Copy, plan, 1, None);
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.kind == ErrorKind::Conflict && e.message.contains("already written")),
        "{report:?}"
    );
    let (winner, loser) = winner_and_loser(&report, &a, &dst.join("README.md"), &b);
    let after = world.capture();
    assert_holds(&after, &dst.join("readme.md"), &before, winner);
    assert_eq!(after.get(loser), before.get(loser));
    check_no_content_lost(&before, &after, &[]).unwrap();
}

/// The race made deterministic: step 0 is held just before it publishes
/// until step 1 has published the same name; then step 0 publishes, meets
/// step 1's entry, and must be refused -- in a child process, with the
/// executor's own crash point holding it.
#[test]
fn a_copy_held_before_its_publish_while_another_takes_the_name_is_refused() {
    use crate::harness::{Child, ChildEnd, ChildSpec, JOB};
    for durability in [Durability::Batched, Durability::PerFile] {
        for moving in [false, true] {
            let world = World::new();
            let a = world.root.join("a/mod.rs");
            let b = world.root.join("b/mod.rs");
            write_file(&a, &pattern(70, 40_000));
            write_file(&b, &pattern(80, 30_000));
            let dest = world.root.join("dst/mod.rs");
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            let mut steps = vec![
                Step::CopyFile {
                    source: vp(&a),
                    dest: vp(&dest),
                    size: 40_000,
                    conflict: None,
                },
                Step::CopyFile {
                    source: vp(&b),
                    dest: vp(&dest),
                    size: 30_000,
                    conflict: None,
                },
            ];
            if moving {
                for (i, source) in [&a, &b].into_iter().enumerate() {
                    steps.push(Step::Remove {
                        target: vp(source),
                        mode: duet_ops::RemoveMode::File,
                        depends_on: Some(i as u32),
                    });
                }
            }
            let plan = Plan::new(
                steps,
                PlanOptions {
                    default_conflict: ConflictPolicy::Overwrite,
                    durability,
                    ..PlanOptions::default()
                },
            );
            let kind = if moving { JobKind::Move } else { JobKind::Copy };
            let spec = ChildSpec {
                plan,
                kind,
                job_id: JOB,
                state_dir: world.state.clone(),
                concurrency: 4,
                backend: crate::harness::Backend::Local,
                linger: false,
            };
            let hold = world.state.join("hold");
            std::fs::create_dir_all(&hold).unwrap();
            let before = world.capture();
            let child =
                Child::spawn_holding(&world, &spec, Some("copy.before_publish@0"), Some(&hold));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !(hold.join("reached").exists() && dest.exists()) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "step 0 never held, or step 1 never published"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            std::fs::write(hold.join("release"), b"").unwrap();
            let report = match child.wait() {
                ChildEnd::Finished(report) => report,
                ChildEnd::Killed => panic!("a held child is released, not killed"),
            };
            let context = format!("{durability:?} move {moving}");
            assert_eq!(report.errors.len(), 1, "{context}: {report:?}");
            assert_eq!(report.errors[0].step_index, 0, "{context}: {report:?}");
            assert_eq!(report.errors[0].kind, ErrorKind::Conflict, "{context}");
            let after = world.capture();
            assert_holds(&after, &dest, &before, &b);
            assert_eq!(
                after.get(&a),
                before.get(&a),
                "{context}: a keeps its source"
            );
            assert!(
                after.partials().is_empty(),
                "{context}: {:?}",
                after.partials()
            );
            check_no_content_lost(&before, &after, &[]).unwrap();
        }
    }
}

/// A hard-linked pair whose first copy an "auto-rename" answer put at
/// `a (2).bin`: the second name is linked to that copy, never to the file
/// that was at `a.bin`.
#[test]
fn a_hardlink_follows_its_copy_to_an_auto_renamed_name() {
    let world = World::new();
    let src = world.root.join("src");
    write_file(&src.join("a.bin"), &pattern(66, 4000));
    std::fs::hard_link(src.join("a.bin"), src.join("b.bin")).unwrap();
    let dst = world.root.join("dst");
    write_file(&dst.join("a.bin"), &pattern(67, 1000));
    let plan = block_on(plan_copy(
        &LocalFs,
        &[vp(&src.join("a.bin")), vp(&src.join("b.bin"))],
        &vp(&dst),
        PlanOptions {
            default_conflict: ConflictPolicy::AutoRename,
            ..PlanOptions::default()
        },
        &CancelToken::new(),
    ))
    .unwrap();
    assert!(
        plan.steps
            .iter()
            .any(|step| matches!(step, Step::Link { .. }))
    );
    let before = world.capture();
    let report = run(Arc::new(LocalFs), &world, 1, JobKind::Copy, plan, 4, None);
    assert!(report.errors.is_empty(), "{report:?}");
    let after = world.capture();
    assert_eq!(
        after.get(&dst.join("a.bin")),
        before.get(&dst.join("a.bin"))
    );
    use std::os::unix::fs::MetadataExt;
    let renamed = std::fs::metadata(dst.join("a (2).bin")).unwrap();
    let linked = std::fs::metadata(dst.join("b.bin")).unwrap();
    assert_eq!(
        renamed.ino(),
        linked.ino(),
        "b.bin must be a link to a (2).bin"
    );
    assert_eq!(std::fs::metadata(dst.join("a.bin")).unwrap().nlink(), 1);
}

/// Something else takes `mod (2).rs` -- the name the planner gave `b` --
/// between planning and running, under "overwrite all": `b` moves on to
/// the next free name; the stranger's file is not touched.
#[test]
fn a_planner_chosen_name_taken_meanwhile_is_never_overwritten() {
    for across in [false, true] {
        let world = if across {
            World::with_second_device()
        } else {
            World::new()
        };
        let scenario = scenarios::same_name(&world, SameName::Files, JobKind::Move, across);
        let dst = if across {
            world.far().join("dst")
        } else {
            world.root.join("dst")
        };
        write_file(&dst.join("mod (2).rs"), &pattern(98, 777));
        let before = world.capture();
        let report = run(
            Arc::new(LocalFs),
            &world,
            1,
            JobKind::Move,
            scenario.plan,
            4,
            None,
        );
        let context = format!("across {across}");
        assert!(report.errors.is_empty(), "{context}: {report:?}");
        let after = world.capture();
        assert_eq!(
            after.get(&dst.join("mod (2).rs")),
            before.get(&dst.join("mod (2).rs")),
            "{context}"
        );
        let b = world.root.join("b/mod.rs");
        // Auto-rename numbers from the name it met: `mod (2) (2).rs`.
        let b_arrived = content(&after, &dst.join("mod (2) (2).rs")) == content(&before, &b);
        assert!(b_arrived, "{context}: {:#?}", after.nodes);
        check_no_content_lost(&before, &after, &[]).unwrap();
    }
}

/// The safety audit's blocker: case-twin *folders* (`a/Docs`, `b/docs`)
/// moved under "overwrite all" onto a filesystem that makes them one. The
/// first run refuses `b`'s `x.txt`; "re-run failed" with "overwrite" must
/// not replace `a`'s `x.txt`, whose source the move removed -- although
/// the two paths differ in a *folder* name. On one device and across two.
#[test]
fn case_twin_folders_rerun_under_overwrite_never_replaces_the_first_items_files() {
    for across in [false, true] {
        let world = if across {
            World::with_second_device()
        } else {
            World::new()
        };
        write_file(&world.root.join("a/Docs/x.txt"), &pattern(71, 3000));
        write_file(&world.root.join("b/docs/x.txt"), &pattern(72, 4000));
        let dst = if across {
            world.far().join(NOCASE)
        } else {
            world.root.join(NOCASE)
        };
        std::fs::create_dir_all(&dst).unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(FoldCaseFs::default());
        let plan = block_on(plan_move(
            &*fs,
            &[
                vp(&world.root.join("a/Docs")),
                vp(&world.root.join("b/docs")),
            ],
            &vp(&dst),
            PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            },
            &CancelToken::new(),
        ))
        .unwrap();
        let before = world.capture();
        let report = run(
            Arc::clone(&fs),
            &world,
            1,
            JobKind::Move,
            plan.clone(),
            1,
            None,
        );
        let context = format!("across {across}");
        let refused: Vec<_> = report
            .errors
            .iter()
            .filter(|e| e.kind == ErrorKind::Conflict)
            .collect();
        assert_eq!(refused.len(), 1, "{context}: {report:?}");
        // Whichever copy published first won; the other was refused.
        // Under batched durability either can be first.
        let (winner, loser) =
            if real(refused[0].path.as_ref().unwrap()).starts_with(dst.join("docs")) {
                (
                    world.root.join("a/Docs/x.txt"),
                    world.root.join("b/docs/x.txt"),
                )
            } else {
                (
                    world.root.join("b/docs/x.txt"),
                    world.root.join("a/Docs/x.txt"),
                )
            };
        let stored = dst.join("docs/x.txt");
        let after = world.capture();
        assert_eq!(
            content(&after, &stored),
            content(&before, &winner),
            "{context}"
        );
        assert!(
            after.get(&winner).is_none(),
            "{context}: the winner was moved"
        );
        assert_eq!(
            after.get(&loser),
            before.get(&loser),
            "{context}: the loser keeps its source"
        );

        let rerun = plan_from_report(&plan, &report);
        let report = run(
            Arc::clone(&fs),
            &world,
            2,
            JobKind::Move,
            rerun,
            1,
            Some(Scripted::new(vec![ConflictResolution::apply_to_all(
                ConflictPolicy::Overwrite,
            )])),
        );
        let finished = world.capture();
        assert_eq!(
            content(&finished, &stored),
            content(&before, &winner),
            "{context}: the re-run must not replace the winner's copy: {report:?}"
        );
        assert_eq!(finished.get(&loser), before.get(&loser), "{context}");
        check_no_content_lost(&before, &finished, &[]).unwrap();
    }
}

/// vfat and exFAT number an inode when they load it: a file written early
/// in a job, evicted under memory pressure and loaded again, has another
/// number. The twin that meets it later must still be refused -- the job
/// compares, at that moment, the entries it created under the same key.
#[test]
fn a_case_twin_is_refused_even_after_the_first_ones_inode_was_renumbered() {
    let world = World::new();
    let a = world.root.join("a/README.md");
    let b = world.root.join("b/readme.md");
    write_file(&a, &pattern(73, 7000));
    write_file(&b, &pattern(74, 9000));
    let dst = world.root.join(NOCASE);
    std::fs::create_dir_all(&dst).unwrap();
    let fs: Arc<dyn FileSystem> = Arc::new(FoldCaseFs {
        renumber_after_renames: Some(1),
        ..FoldCaseFs::default()
    });
    let plan = block_on(plan_move(
        &*fs,
        &[vp(&a), vp(&b)],
        &vp(&dst),
        PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        },
        &CancelToken::new(),
    ))
    .unwrap();
    let before = world.capture();
    let report = run(Arc::clone(&fs), &world, 1, JobKind::Move, plan, 1, None);
    assert!(
        report.errors.iter().any(|e| e.kind == ErrorKind::Conflict),
        "{report:?}"
    );
    let after = world.capture();
    assert_holds(&after, &dst.join("readme.md"), &before, &a);
    assert_eq!(after.get(&b), before.get(&b), "b keeps its source");
    check_no_content_lost(&before, &after, &[]).unwrap();
}

/// The kernel drops its cache between any two looks at an entry: no number
/// the job compares was read from the same load. One twin still never
/// replaces the other's copy, whose source a move has removed.
#[test]
fn twins_are_known_while_every_look_gives_another_number() {
    for (a, b) in [("README.md", "readme.md"), ("notes.", "notes")] {
        for kind in [JobKind::Copy, JobKind::Move] {
            // The numbers settle at a different look each time.
            for evictions in 0..40 {
                twins_named_onto_a_file_that_was_there(
                    kind,
                    Durability::None,
                    Arc::new(FoldCaseFs {
                        no_exchange: true,
                        evictions,
                        ..FoldCaseFs::default()
                    }),
                    50_000 + evictions as u64 * 3,
                    (a, b),
                    b,
                );
            }
        }
    }
}

/// A driver that gives every name its own number (sshfs) to a server that
/// ignores case: two numbers do not say that `readme.md` is not the
/// `README.md` the job has just written, or that `docs` is not `Docs`.
#[test]
fn twins_are_known_where_every_name_has_a_number_of_its_own() {
    let fs = || {
        Arc::new(FoldCaseFs {
            no_exchange: true,
            number_apart: true,
            ..FoldCaseFs::default()
        })
    };
    for kind in [JobKind::Copy, JobKind::Move] {
        for (a, b) in [("README.md", "readme.md"), ("notes.", "notes")] {
            let durability = Durability::None;
            twins_named_onto_a_file_that_was_there(kind, durability, fs(), 70_000, (a, b), b);
        }
        let world = World::with_second_device();
        twins_onto(
            kind,
            Durability::None,
            fs(),
            70_000,
            &world,
            (
                &world.root.join("a/Docs/x.txt"),
                &world.root.join("b/docs/x.txt"),
            ),
            &world.far().join(NOCASE).join("dst/docs/x.txt"),
            [
                vp(&world.root.join("a/Docs")),
                vp(&world.root.join("b/docs")),
            ],
            true,
        );
    }
}

/// `a.txt` renamed to `A.txt` with "overwrite", the number changing between
/// any two looks: there is one file, so nobody is told to delete "the other".
#[test]
fn another_case_is_no_second_link_while_every_look_gives_another_number() {
    use duet_ops::{Plan, PlanOptions, Step};
    for (evictions, renamed) in (0..80).flat_map(|n| [(n, false), (n, true)]) {
        let world = World::new();
        let dir = world.root.join(NOCASE);
        let from = dir.join("a.txt");
        write_file(&from, b"mine");
        let step = Step::Rename {
            source: vp(&from),
            dest: vp(&dir.join("A.txt")),
            conflict: Some(ConflictPolicy::Overwrite),
            depends_on: None,
        };
        let plan = Plan::new(vec![step], PlanOptions::default());
        let fs = Arc::new(FoldCaseFs {
            evictions,
            shown_as: renamed.then_some(("a.txt", "A.txt")),
            no_exchange: true,
            ..FoldCaseFs::default()
        });
        let job = crate::harness::run_job(fs, &world.state, 1, JobKind::Move, plan, 1);
        assert!(job.errors.is_empty(), "{evictions}: {job:?}");
        if renamed {
            assert!(job.skipped.is_empty(), "{evictions}: {job:?}");
        } else {
            let [skipped] = &job.skipped[..] else {
                panic!("{evictions}: {job:?}");
            };
            let why = &skipped.reason;
            assert!(why.contains("the same name"), "{evictions}: {why}");
        }
        assert_eq!(std::fs::read(&from).unwrap(), b"mine");
    }
}

/// `Docs/a.txt` renamed onto `docs/a.txt` where the two folders are one: the
/// file is in "both" listings, and there is one of it all the same, however
/// many hard links it has.
#[test]
fn one_folder_in_two_spellings_holds_no_second_link() {
    use duet_ops::{Plan, PlanOptions, Step};
    let world = World::new();
    let dir = world.root.join(NOCASE);
    let from = dir.join("docs/a.txt");
    write_file(&from, b"mine");
    std::fs::hard_link(&from, world.root.join("another link")).unwrap();
    let step = Step::Rename {
        source: vp(&from),
        dest: vp(&dir.join("Docs/a.txt")),
        conflict: Some(ConflictPolicy::Overwrite),
        depends_on: None,
    };
    let plan = Plan::new(vec![step], PlanOptions::default());
    let fs = Arc::new(FoldCaseFs {
        no_exchange: true,
        ..FoldCaseFs::default()
    });
    let job = crate::harness::run_job(fs, &world.state, 1, JobKind::Move, plan, 1);
    let [skipped] = &job.skipped[..] else {
        panic!("{job:?}");
    };
    assert!(skipped.reason.contains("the same name"), "{job:?}");
    assert!(!skipped.reason.contains("delete"), "{job:?}");
    assert_eq!(std::fs::read(&from).unwrap(), b"mine");
}

/// The destination folder gets another number while one twin holds its
/// turn: the other, which only then asks for the folder, waits all the same.
#[test]
fn a_folder_renumbered_while_its_turn_is_held_keeps_the_other_twin_out() {
    // Several times: the two do not always overlap.
    for kind in [JobKind::Copy, JobKind::Move].repeat(4) {
        twins_named_onto_a_file_that_was_there(
            kind,
            Durability::None,
            Arc::new(FoldCaseFs {
                no_exchange: true,
                evict_in_replace: true,
                replace_delay: Some(std::time::Duration::from_millis(150)),
                late: Some("/readme.md"),
                ..FoldCaseFs::default()
            }),
            60_000,
            ("README.md", "readme.md"),
            "readme.md",
        );
    }
}

/// A file moved onto itself through two names of its folder is refused
/// though its number changes between the looks at the two.
#[test]
fn an_item_onto_itself_is_refused_while_every_look_gives_another_number() {
    let world = World::new();
    let file = world.root.join(NOCASE).join("dir/a.txt");
    write_file(&file, &pattern(75, 900));
    for evictions in 0..12 {
        let fs = FoldCaseFs {
            evictions,
            ..FoldCaseFs::default()
        };
        let planned = block_on(plan_move(
            &fs,
            &[vp(&file)],
            &vp(&world.root.join(NOCASE).join("DIR")),
            PlanOptions::default(),
            &CancelToken::new(),
        ));
        assert!(
            matches!(planned, Err(duet_ops::PlannerError::SameFile { .. })),
            "{evictions}: {planned:?}"
        );
    }
}

/// A re-run of a big copy into a folder full of the user's files, with
/// "overwrite": every redone step meets a file of the user's, and every
/// conflict must cost one identification of the destination, not one per
/// file the first run wrote.
#[test]
fn a_rerun_into_a_folder_full_of_the_users_files_is_not_quadratic() {
    const FILES: usize = 4000;
    let world = World::new();
    let src = world.root.join("src");
    for i in 0..FILES {
        write_file(&src.join(format!("f{i:05}")), &pattern(i as u64, 64));
    }
    let dst = world.root.join("dst");
    std::fs::create_dir_all(&dst).unwrap();
    let plan = block_on(plan_copy(
        &LocalFs,
        &[vp(&src)],
        &vp(&dst),
        PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            durability: Durability::None,
            ..PlanOptions::default()
        },
        &CancelToken::new(),
    ))
    .unwrap();
    let report = run(
        Arc::new(LocalFs),
        &world,
        1,
        JobKind::Copy,
        plan.clone(),
        4,
        None,
    );
    assert!(report.errors.is_empty(), "{report:?}");
    // Pretend every other copy failed, and the user put files of their own
    // where those copies were.
    let failed: Vec<duet_ops::StepFailure> = plan
        .steps
        .iter()
        .enumerate()
        .filter_map(|(i, step)| match step {
            Step::CopyFile { dest, .. } if i % 2 == 0 => {
                write_file(&real(dest), b"the user's own");
                Some(duet_ops::StepFailure {
                    step_index: i as u32,
                    path: None,
                    kind: ErrorKind::Fatal,
                    message: String::new(),
                })
            }
            _ => None,
        })
        .collect();
    let redone = failed.len();
    let rerun = plan_from_report(
        &plan,
        &duet_ops::JobReport {
            errors: failed,
            ..duet_ops::JobReport::default()
        },
    );
    assert!(rerun.claimed.len() >= FILES / 2, "{}", rerun.claimed.len());
    let counting = Arc::new(CountingFs::default());
    let report = run(counting.clone(), &world, 2, JobKind::Copy, rerun, 4, None);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.files_completed as usize, redone);
    // Linear: a handful of identifications per redone file plus one per
    // claimed file, once. Checking every claimed file at every conflict
    // would be `redone` x `claimed` -- four million here.
    let probes = counting.probes();
    assert!(
        probes <= 10 * FILES as u64,
        "{probes} stat/entry_identity calls for {redone} conflicts over {} claimed files",
        FILES - redone
    );
}

/// `LocalFs` that counts its `stat` and `entry_identity` calls.
#[derive(Default)]
struct CountingFs {
    stats: std::sync::atomic::AtomicU64,
}

impl CountingFs {
    fn probes(&self) -> u64 {
        self.stats.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn count(&self) {
        self.stats.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl FileSystem for CountingFs {
    fn scheme(&self) -> &'static str {
        LocalFs.scheme()
    }
    fn caps(&self) -> Caps {
        LocalFs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, VfsResult<Vec<DirEntry>>> {
        LocalFs.read_dir(p, opts)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        self.count();
        LocalFs.stat(p, follow).await
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        LocalFs.open_read(p).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        LocalFs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        LocalFs.create_dir(p, mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        LocalFs.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        LocalFs.rename(from, to, flags).await
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        LocalFs.link(source, dest).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        LocalFs.symlink(target, link_path).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
        LocalFs.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> VfsResult<BoxStream<'_, ChangeEvent>> {
        LocalFs.watch(p)
    }
    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> VfsResult<CopyOutcome> {
        LocalFs.server_side_copy(from, to, on_progress).await
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        LocalFs.sync(p).await
    }
    async fn sync_fs(&self, p: &VPath) -> VfsResult<SyncFsOutcome> {
        LocalFs.sync_fs(p).await
    }
    async fn sync_handle(&self, p: &VPath) -> VfsResult<Option<Box<dyn SyncHandle>>> {
        LocalFs.sync_handle(p).await
    }
    fn sync_handles_supported(&self) -> bool {
        LocalFs.sync_handles_supported()
    }
    async fn device_of(&self, p: &VPath) -> VfsResult<DeviceIdentity> {
        LocalFs.device_of(p).await
    }
    async fn entry_identity(&self, p: &VPath) -> VfsResult<duet_vfs::EntryIdentity> {
        self.count();
        LocalFs.entry_identity(p).await
    }
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        LocalFs.journal_is_certain(p).await
    }
}

/// A file system on which the first alternate a copy is published under
/// fails (retryably), and the file that was in the way is gone by the next
/// attempt -- so the retry publishes at the planned name.
struct FirstAlternateFails {
    obstacle: VPath,
    failed: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl FileSystem for FirstAlternateFails {
    fn scheme(&self) -> &'static str {
        LocalFs.scheme()
    }
    fn caps(&self) -> Caps {
        LocalFs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, VfsResult<Vec<DirEntry>>> {
        LocalFs.read_dir(p, opts)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        LocalFs.stat(p, follow).await
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        LocalFs.open_read(p).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        LocalFs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        LocalFs.create_dir(p, mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        LocalFs.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        if to.inner().as_str().ends_with(" (2).bin")
            && !self.failed.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            LocalFs.remove(&self.obstacle, RemoveKind::File).await?;
            return Err(Box::new(VfsError::new(
                ErrorKind::Retryable,
                "injected transient failure",
            )));
        }
        LocalFs.rename(from, to, flags).await
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        LocalFs.link(source, dest).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        LocalFs.symlink(target, link_path).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> VfsResult<()> {
        LocalFs.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> VfsResult<BoxStream<'_, ChangeEvent>> {
        LocalFs.watch(p)
    }
    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> VfsResult<CopyOutcome> {
        LocalFs.server_side_copy(from, to, on_progress).await
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        LocalFs.sync(p).await
    }
    async fn sync_fs(&self, p: &VPath) -> VfsResult<SyncFsOutcome> {
        LocalFs.sync_fs(p).await
    }
    async fn device_of(&self, p: &VPath) -> VfsResult<DeviceIdentity> {
        LocalFs.device_of(p).await
    }
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        LocalFs.journal_is_certain(p).await
    }
}

/// The audit's stale `Landed`: attempt 1 journals an alternate and fails;
/// attempt 2 publishes at the planned name. The journal must end with a
/// `Landed` naming the planned destination, so a resume or re-run follows
/// that, and a rebuilt `SetMeta` acts on the planned destination -- never
/// on the stale alternate.
#[test]
fn a_later_attempt_at_the_planned_name_supersedes_a_stale_landed_record() {
    let world = World::new();
    let source = world.root.join("src/a.bin");
    write_file(&source, &pattern(75, 3000));
    let dst = world.root.join("dst");
    write_file(&dst.join("a.bin"), &pattern(76, 100));
    let plan = block_on(plan_copy(
        &LocalFs,
        &[vp(&source)],
        &vp(&dst),
        PlanOptions {
            default_conflict: ConflictPolicy::AutoRename,
            durability: Durability::PerFile,
            ..PlanOptions::default()
        },
        &CancelToken::new(),
    ))
    .unwrap();
    let fs = Arc::new(FirstAlternateFails {
        obstacle: vp(&dst.join("a.bin")),
        failed: std::sync::atomic::AtomicBool::new(false),
    });
    let before = world.capture();
    let report = run(fs, &world, 1, JobKind::Copy, plan.clone(), 1, None);
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(report.landed.is_empty(), "it came home: {report:?}");
    let after = world.capture();
    assert_eq!(after.get(&dst.join("a.bin")), before.get(&source));
    assert!(after.get(&dst.join("a (2).bin")).is_none());

    let landed: Vec<_> = crate::model::read_journal(&world.state, 1)
        .into_iter()
        .filter_map(|record| match record {
            duet_ops::JournalRecord::Landed { dest, .. } => Some(real(&dest)),
            _ => None,
        })
        .collect();
    assert_eq!(
        landed,
        vec![dst.join("a (2).bin"), dst.join("a.bin")],
        "the stale alternate, then the planned name"
    );
    // What a resume would see: the last `Landed` wins, and a rebuilt
    // `SetMeta` of the copy acts on the planned destination.
    let mut journaled = plan.clone();
    journaled.landed = vec![duet_ops::Landing {
        step_index: 0,
        dest: vp(&dst.join("a.bin")),
    }];
    let set_meta = journaled
        .steps
        .iter()
        .position(|step| matches!(step, Step::SetMeta { .. }))
        .unwrap() as u32;
    let rebuilt = plan_from_report(
        &journaled,
        &duet_ops::JobReport {
            errors: vec![duet_ops::StepFailure {
                step_index: set_meta,
                path: None,
                kind: ErrorKind::Fatal,
                message: String::new(),
            }],
            ..duet_ops::JobReport::default()
        },
    );
    assert!(matches!(
        &rebuilt.steps[0],
        Step::SetMeta { target, .. } if real(target) == dst.join("a.bin")
    ));
}

/// The fixture of the audit's blocker: a vfat-like folder that already
/// holds a `readme.md` of the user's; `a/README.md` and `b/readme.md`
/// carried there with "overwrite all". Both twins' no-replace renames fail
/// on the user's file; the replace path must let only one of them replace
/// it -- the other meets the first's copy and is refused.
fn twins_onto_a_file_that_was_there(
    kind: JobKind,
    durability: Durability,
    fs: Arc<FoldCaseFs>,
    seed: u64,
) {
    twins_named_onto_a_file_that_was_there(
        kind,
        durability,
        fs,
        seed,
        ("README.md", "readme.md"),
        "readme.md",
    );
}

/// [`twins_onto_a_file_that_was_there`] for any pair of names that the
/// folding filesystem makes one entry, the user's file already there
/// under `users_name`.
fn twins_named_onto_a_file_that_was_there(
    kind: JobKind,
    durability: Durability,
    fs: Arc<FoldCaseFs>,
    seed: u64,
    (a_name, b_name): (&str, &str),
    users_name: &str,
) {
    let world = World::with_second_device();
    let a = world.root.join("a").join(a_name);
    let b = world.root.join("b").join(b_name);
    let dst = world.far().join(NOCASE).join("dst");
    let users = dst.join(users_name);
    twins_onto(
        kind,
        durability,
        fs,
        seed,
        &world,
        (&a, &b),
        &users,
        [vp(&a), vp(&b)],
        true,
    );
}

/// `a` and `b`, which the folding filesystem makes one entry at `users`
/// (where a file of the user's is), carried there by copying or moving
/// `sources` under "overwrite all".
#[allow(clippy::too_many_arguments)]
fn twins_onto(
    kind: JobKind,
    durability: Durability,
    fs: Arc<FoldCaseFs>,
    seed: u64,
    world: &World,
    (a, b): (&Path, &Path),
    users: &Path,
    sources: [VPath; 2],
    strict: bool,
) {
    let dst = world.far().join(NOCASE).join("dst");
    write_file(a, &pattern(seed, 3000));
    write_file(b, &pattern(seed + 1, 4000));
    write_file(users, &pattern(seed + 2, 500));
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        durability,
        ..PlanOptions::default()
    };
    let plan = block_on(async {
        if kind == JobKind::Move {
            plan_move(&*fs, &sources, &vp(&dst), options, &CancelToken::new()).await
        } else {
            plan_copy(&*fs, &sources, &vp(&dst), options, &CancelToken::new()).await
        }
    })
    .unwrap();
    let before = world.capture();
    let report = run(fs, world, 1, kind, plan, 4, None);
    let context = format!("{kind:?} {durability:?} seed {seed}");
    if !strict {
        let after = world.capture();
        check_no_content_lost(&before, &after, &[users.to_path_buf()])
            .unwrap_or_else(|why| panic!("{context}: {why} -- {report:?}"));
        return;
    }
    let refused: Vec<_> = report
        .errors
        .iter()
        .filter(|e| e.kind == ErrorKind::Conflict)
        .collect();
    assert_eq!(
        refused.len(),
        1,
        "{context}: exactly one twin is refused: {report:?}"
    );
    let after = world.capture();
    let stored = content(&after, users);
    let (winner, loser) = if stored == content(&before, a) {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(
        stored,
        content(&before, winner),
        "{context}: one twin's copy is there"
    );
    assert_eq!(
        after.get(loser),
        before.get(loser),
        "{context}: the loser keeps its source"
    );
    // The user's file was replaced -- they chose "overwrite all" -- and
    // nothing else is gone.
    check_no_content_lost(&before, &after, &[users.to_path_buf()])
        .unwrap_or_else(|why| panic!("{context}: {why}"));
}

#[test]
fn case_twins_meeting_a_file_that_was_there_replace_it_once_never_each_other() {
    for kind in [JobKind::Copy, JobKind::Move] {
        for seed in 0..200 {
            twins_onto_a_file_that_was_there(
                kind,
                Durability::Batched,
                Arc::new(FoldCaseFs::default()),
                1000 + seed * 3,
            );
        }
    }
}

/// The same with every replacing rename held for 200 ms -- the window in
/// which both twins used to decide "not the job's" and both replace.
#[test]
fn case_twins_meeting_a_file_that_was_there_with_slow_replaces_never_both_replace() {
    for kind in [JobKind::Copy, JobKind::Move] {
        for durability in [Durability::Batched, Durability::PerFile, Durability::None] {
            twins_onto_a_file_that_was_there(
                kind,
                durability,
                Arc::new(FoldCaseFs {
                    replace_delay: Some(std::time::Duration::from_millis(200)),
                    ..FoldCaseFs::default()
                }),
                5000,
            );
        }
    }
}

/// A rename that took effect and then reported `EIO` (a remote rename whose
/// reply was lost): the step fails, but its entry is the job's, and the
/// twin that meets it later is refused.
#[test]
fn a_rename_whose_reply_was_lost_still_protects_what_it_published() {
    let world = World::new();
    let a = world.root.join("a/README.md");
    let b = world.root.join("b/readme.md");
    write_file(&a, &pattern(77, 3000));
    write_file(&b, &pattern(78, 4000));
    let dst = world.root.join(NOCASE);
    std::fs::create_dir_all(&dst).unwrap();
    let fs = Arc::new(FoldCaseFs {
        lose_first_reply: true,
        ..FoldCaseFs::default()
    });
    let plan = block_on(plan_copy(
        &*fs,
        &[vp(&a), vp(&b)],
        &vp(&dst),
        PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            durability: Durability::PerFile,
            ..PlanOptions::default()
        },
        &CancelToken::new(),
    ))
    .unwrap();
    let before = world.capture();
    let report = run(fs, &world, 1, JobKind::Copy, plan, 1, None);
    // The first rename into the folder -- whichever twin's it was -- took
    // effect and reported EIO; the other twin is refused.
    let (winner, loser) = winner_and_loser(&report, &a, &dst.join("README.md"), &b);
    let after = world.capture();
    assert_holds(&after, &dst.join("readme.md"), &before, winner);
    assert_eq!(after.get(loser), before.get(loser));
}

/// Two hard links of one file, moved on one device under case-twin names:
/// both renames carry the same inode. The second is refused; its failure
/// must not take back what the first published.
#[test]
fn hard_linked_twins_share_an_inode_and_the_refused_one_takes_nothing_back() {
    let world = World::new();
    let a = world.root.join("a/README.md");
    write_file(&a, &pattern(79, 3000));
    let b = world.root.join("b/readme.md");
    std::fs::create_dir_all(b.parent().unwrap()).unwrap();
    std::fs::hard_link(&a, &b).unwrap();
    let c = world.root.join("c/Readme.md");
    write_file(&c, &pattern(80, 2000));
    let dst = world.root.join(NOCASE);
    std::fs::create_dir_all(&dst).unwrap();
    let fs: Arc<dyn FileSystem> = Arc::new(FoldCaseFs::default());
    let plan = block_on(plan_move(
        &*fs,
        &[vp(&a), vp(&b), vp(&c)],
        &vp(&dst),
        PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        },
        &CancelToken::new(),
    ))
    .unwrap();
    let before = world.capture();
    let report = run(fs, &world, 1, JobKind::Move, plan, 1, None);
    let refused = report
        .errors
        .iter()
        .filter(|e| e.kind == ErrorKind::Conflict)
        .count();
    assert_eq!(refused, 2, "b and c are both refused: {report:?}");
    let after = world.capture();
    assert_holds(&after, &dst.join("readme.md"), &before, &a);
    assert_eq!(after.get(&c), before.get(&c), "c keeps its source");
    check_no_content_lost(&before, &after, &[]).unwrap();
}

/// NFS answers a retransmitted rename whose first try did it with "already
/// exists". The job looks before believing it: its own entry is at the
/// destination and gone from the source, so the step is done -- not
/// failed, and not taken back as "nothing happened".
#[test]
fn a_rename_answered_exists_after_it_took_effect_is_recognised_as_done() {
    for kind in [JobKind::Copy, JobKind::Move] {
        let world = World::new();
        let a = world.root.join("a/README.md");
        write_file(&a, &pattern(81, 3000));
        let dst = world.root.join(NOCASE);
        std::fs::create_dir_all(&dst).unwrap();
        let fs = Arc::new(FoldCaseFs {
            retransmit_first_rename: true,
            ..FoldCaseFs::default()
        });
        let sources = [vp(&a)];
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let plan = block_on(async {
            if kind == JobKind::Move {
                plan_move(&*fs, &sources, &vp(&dst), options, &CancelToken::new()).await
            } else {
                plan_copy(&*fs, &sources, &vp(&dst), options, &CancelToken::new()).await
            }
        })
        .unwrap();
        let before = world.capture();
        let report = run(fs, &world, 1, kind, plan, 1, None);
        assert!(report.errors.is_empty(), "{kind:?}: {report:?}");
        let after = world.capture();
        assert_holds(&after, &dst.join("readme.md"), &before, &a);
        check_no_content_lost(&before, &after, &[]).unwrap();
    }
}

/// The audit's counter-examples to "folding only changes letters": vfat
/// and exFAT drop trailing dots (`notes.` is `notes`), and a normalising
/// casefold folder makes `a\u{37e}b.txt` (Greek question mark) `a;b.txt`.
/// Both pairs meet a file of the user's under the folded name, 200 rounds
/// each, copy and move: exactly one twin replaces it, nothing is lost.
#[test]
fn twins_that_differ_in_punctuation_meeting_a_file_that_was_there_replace_it_once() {
    for (names, users) in [
        (("notes.", "notes"), "notes"),
        (("a\u{37e}b.txt", "a;b.txt"), "a;b.txt"),
    ] {
        for kind in [JobKind::Copy, JobKind::Move] {
            for seed in 0..200 {
                twins_named_onto_a_file_that_was_there(
                    kind,
                    Durability::Batched,
                    Arc::new(FoldCaseFs::default()),
                    7000 + seed * 3,
                    names,
                    users,
                );
            }
        }
    }
}

/// Every pair of twins the audits used -- case (`README.md`/`readme.md`),
/// vfat's trailing dot (`notes.`/`notes`), NFD's U+037E (`a\u{37e}b.txt`/
/// `a;b.txt`) and case-twin folders (`a/Docs`/`b/docs`, each holding
/// `x.txt`) -- meeting a file of the user's under the folded name, 200
/// rounds each, copy and move, every durability, replacing by
/// `RENAME_EXCHANGE` under the entry's turn and, on a filesystem said to
/// have no exchange, under the folder's: exactly one twin replaces the
/// user's file, the other is refused, nothing is lost.
///
/// 200 rounds take about an hour (the second device is a real disk, and
/// two of the durabilities `fsync`); the gate runs 3, and
/// `DUET_TWIN_ROUNDS=200` runs the audit's full count.
#[test]
fn every_kind_of_twin_meeting_a_file_that_was_there_replaces_it_once_by_either_turn() {
    let rounds: u64 = std::env::var("DUET_TWIN_ROUNDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(3);
    for no_exchange in [false, true] {
        for durability in [Durability::None, Durability::Batched, Durability::PerFile] {
            for kind in [JobKind::Copy, JobKind::Move] {
                for seed in 0..rounds {
                    let fs = || {
                        Arc::new(FoldCaseFs {
                            no_exchange,
                            ..FoldCaseFs::default()
                        })
                    };
                    let seed = 20_000 + seed * 3;
                    for (names, users) in [
                        (("README.md", "readme.md"), "readme.md"),
                        (("notes.", "notes"), "notes"),
                        (("a\u{37e}b.txt", "a;b.txt"), "a;b.txt"),
                    ] {
                        twins_named_onto_a_file_that_was_there(
                            kind,
                            durability,
                            fs(),
                            seed,
                            names,
                            users,
                        );
                    }
                    let world = World::with_second_device();
                    let a = world.root.join("a/Docs/x.txt");
                    let b = world.root.join("b/docs/x.txt");
                    let users = world.far().join(NOCASE).join("dst/docs/x.txt");
                    let sources = [
                        vp(&world.root.join("a/Docs")),
                        vp(&world.root.join("b/docs")),
                    ];
                    twins_onto(
                        kind,
                        durability,
                        fs(),
                        seed,
                        &world,
                        (&a, &b),
                        &users,
                        sources,
                        true,
                    );
                }
            }
        }
    }
}

/// Another program replaces the destination between the check under the
/// replaced entry's turn and the swap. What the swap takes out is then not
/// the file that was checked: it is swapped back and the replace starts
/// again. A file of the outsider's is then overwritten like any other; a
/// directory refuses the copy and stays where it is, whole -- never moved
/// under a scratch name.
#[test]
fn an_entry_changed_before_the_swap_is_swapped_back_and_looked_at_again() {
    for outsider in [Outsider::File, Outsider::Dir] {
        let world = World::new();
        let source = world.root.join("src/a.txt");
        write_file(&source, &pattern(11, 2000));
        let dst = world.root.join(NOCASE).join("dst");
        let dest = dst.join("a.txt");
        write_file(&dest, &pattern(12, 700));
        let fs = Arc::new(FoldCaseFs {
            before_exchange: Some(outsider),
            ..FoldCaseFs::default()
        });
        if !block_on(fs.exchange_replace_supported(&vp(&dst))) {
            eprintln!("skipped: the test filesystem has no RENAME_EXCHANGE replace");
            return;
        }
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Overwrite,
            ..PlanOptions::default()
        };
        let plan = block_on(plan_copy(
            &*fs,
            &[vp(&source)],
            &vp(&dst),
            options,
            &CancelToken::new(),
        ))
        .unwrap();
        let report = run(fs, &world, 1, JobKind::Copy, plan, 4, None);
        let partials: Vec<_> = std::fs::read_dir(&dst)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with(".duet-partial-"))
            .collect();
        assert!(
            partials.is_empty(),
            "{outsider:?}: left behind {partials:?}"
        );
        match outsider {
            Outsider::File => {
                assert!(report.errors.is_empty(), "{report:?}");
                assert_eq!(std::fs::read(&dest).unwrap(), pattern(11, 2000));
            }
            Outsider::Dir => {
                assert_eq!(report.errors.len(), 1, "{report:?}");
                assert_eq!(
                    std::fs::read(dest.join("precious.txt")).unwrap(),
                    b"precious",
                    "the outsider's folder stays where it was, whole"
                );
            }
            Outsider::JobOutput(_) | Outsider::Gone => unreachable!(),
        }
    }
}

/// Twins meeting a file of the user's on a filesystem that renumbers
/// inodes once the first publish has completed, forced onto entry turns
/// (the allowlist keeps vfat and exFAT out; this is what happens if one
/// got in): checks by inode number then cannot recognise anything, so
/// steps are refused or left failed with their copy kept -- but nothing is
/// lost, in a copy or a move. Inode numbers that change *inside* the swap
/// window are not covered (`known_issues.md`, "Overwrite by exchange").
#[test]
fn renumbering_under_entry_turns_refuses_rather_than_loses() {
    for kind in [JobKind::Copy, JobKind::Move] {
        for seed in 0..12 {
            let world = World::with_second_device();
            let a = world.root.join("a/README.md");
            let b = world.root.join("b/readme.md");
            let users = world.far().join(NOCASE).join("dst/readme.md");
            twins_onto(
                kind,
                Durability::None,
                Arc::new(FoldCaseFs {
                    claim_exchange: true,
                    renumber_after_renames: Some(1),
                    replace_delay: Some(std::time::Duration::from_millis(100)),
                    ..FoldCaseFs::default()
                }),
                40_000 + seed * 3,
                &world,
                (&a, &b),
                &users,
                [vp(&a), vp(&b)],
                false,
            );
        }
    }
}

/// One copy of `src/a.txt` onto a file of the user's under "overwrite all"
/// on `fs`, `src/0.txt` copied too when `job_output_first`. The world, the destination folder and the report.
fn overwrite_once(
    fs: Arc<FoldCaseFs>,
    job_output_first: bool,
) -> (World, std::path::PathBuf, JobReport) {
    let world = World::new();
    let first = world.root.join("src/0.txt");
    let source = world.root.join("src/a.txt");
    write_file(&first, &pattern(31, 900));
    write_file(&source, &pattern(32, 2000));
    let dst = world.root.join(NOCASE).join("dst");
    write_file(&dst.join("a.txt"), &pattern(33, 700));
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        // Each copy publishes before the next starts (batched durability
        // would let `a.txt` overtake `0.txt` while it waits for its flush).
        durability: Durability::None,
        ..PlanOptions::default()
    };
    let sources: Vec<VPath> = if job_output_first {
        vec![vp(&first), vp(&source)]
    } else {
        vec![vp(&source)]
    };
    let plan = block_on(plan_copy(
        &*fs,
        &sources,
        &vp(&dst),
        options,
        &CancelToken::new(),
    ))
    .unwrap();
    // More than one at a time: the plan may put `a.txt` first, and an
    // outsider waiting for `0.txt` needs that copy to run meanwhile.
    let report = run(fs, &world, 1, JobKind::Copy, plan, 4, None);
    (world, dst, report)
}

/// The failures of the steps writing `a.txt` (the outsider that moves
/// `0.txt` away also fails that file's own `SetMeta`).
fn failures_at_a(report: &JobReport) -> Vec<&duet_ops::StepFailure> {
    report
        .errors
        .iter()
        .filter(|e| {
            e.path
                .as_ref()
                .is_some_and(|p| p.inner().as_str().ends_with("/a.txt"))
        })
        .collect()
}

fn partials_in(dst: &Path) -> Vec<Vec<u8>> {
    std::fs::read_dir(dst)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".duet-partial-")
        })
        .map(|e| std::fs::read(e.path()).unwrap())
        .collect()
}

fn exchange_available() -> bool {
    let world = World::new();
    let supported = block_on(LocalFs.exchange_replace_supported(&vp(&world.root)));
    if !supported {
        eprintln!("skipped: the test filesystem has no RENAME_EXCHANGE replace");
    }
    supported
}

/// Another program moves a file the job wrote (`0.txt`) over the
/// destination just before the swap: the swap takes that file out -- two
/// different entries, really exchanged -- and it is swapped back and the
/// step refused. Nothing the job wrote is lost.
#[test]
fn a_job_output_swapped_out_is_swapped_back_and_the_step_refused() {
    if !exchange_available() {
        return;
    }
    let (_world, dst, report) = overwrite_once(
        Arc::new(FoldCaseFs {
            before_exchange: Some(Outsider::JobOutput("0.txt")),
            ..FoldCaseFs::default()
        }),
        true,
    );
    let failures = failures_at_a(&report);
    assert_eq!(failures.len(), 1, "{report:?}");
    assert_eq!(failures[0].kind, ErrorKind::Conflict, "{report:?}");
    assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), pattern(31, 900));
    assert!(partials_in(&dst).is_empty());
}

/// Every way the exchange path can fail: the outcome is either a
/// finished overwrite, or a failed step that leaves whatever came out of
/// the destination under the partial's name -- never removed.
#[test]
fn every_failure_of_the_exchange_path_keeps_what_it_took_out() {
    if !exchange_available() {
        return;
    }
    let copy = pattern(32, 2000);
    let users = pattern(33, 700);
    for fault in [
        ExchangeFault::Refused,
        ExchangeFault::AnswerLost,
        ExchangeFault::IdentityOfPartialFails,
        ExchangeFault::RemoveOfPartialFails,
        // (It could be removed the next time: nobody may try.)
        ExchangeFault::FirstRemoveOfPartialFails,
        ExchangeFault::AnswerLostThenIdentityFails,
    ] {
        let fs = Arc::new(FoldCaseFs {
            exchange_fault: Some(fault),
            ..FoldCaseFs::default()
        });
        let (_world, dst, report) = overwrite_once(Arc::clone(&fs) as _, false);
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), copy, "{fault:?}");
        match fault {
            ExchangeFault::Refused | ExchangeFault::AnswerLost => {
                assert!(report.errors.is_empty(), "{fault:?}: {report:?}");
                assert!(partials_in(&dst).is_empty(), "{fault:?}");
            }
            _ => {
                assert_eq!(report.errors.len(), 1, "{fault:?}: {report:?}");
                assert_eq!(partials_in(&dst), vec![users.clone()], "{fault:?}");
                let removals = fs.removals.load(std::sync::atomic::Ordering::SeqCst);
                let is_removal = matches!(
                    fault,
                    ExchangeFault::RemoveOfPartialFails | ExchangeFault::FirstRemoveOfPartialFails
                );
                assert_eq!(removals, usize::from(is_removal), "{fault:?}");
            }
        }
    }
    // The swap back of a job's own output fails: the copy stays at the
    // destination and the job's output under the partial's name.
    let (_world, dst, report) = overwrite_once(
        Arc::new(FoldCaseFs {
            before_exchange: Some(Outsider::JobOutput("0.txt")),
            exchange_fault: Some(ExchangeFault::SwapBackFails),
            ..FoldCaseFs::default()
        }),
        true,
    );
    assert_eq!(failures_at_a(&report).len(), 1, "{report:?}");
    assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), copy);
    assert_eq!(partials_in(&dst), vec![pattern(31, 900)]);
}

/// A link of either kind, "overwrite", over a file of the user's below a
/// [`NOCASE`] folder of `fs`: the world, the destination and the report.
fn link_over(fs: FoldCaseFs, symbolic: bool) -> (World, std::path::PathBuf, JobReport) {
    use duet_ops::{Plan, Step};
    let world = World::new();
    let source = world.root.join("src/a.txt");
    write_file(&source, &pattern(32, 2000));
    let dest = world.root.join(NOCASE).join("dst/a.txt");
    write_file(&dest, &pattern(33, 700));
    let step = match symbolic {
        true => Step::Symlink {
            target: source.to_str().unwrap().to_string(),
            link_path: vp(&dest),
            depends_on: None,
        },
        false => Step::Link {
            source: vp(&source),
            dest: vp(&dest),
            original: None,
            depends_on: None,
        },
    };
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let plan = Plan::new(vec![step], options);
    let report = run(Arc::new(fs), &world, 1, JobKind::Copy, plan, 1, None);
    (world, dest, report)
}

/// The link is there, by whichever kind.
fn is_the_link(world: &World, dest: &Path, symbolic: bool) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let source = world.root.join("src/a.txt");
    match symbolic {
        true => std::fs::read_link(dest).is_ok_and(|target| target == source),
        false => {
            let ino = |path: &Path| std::fs::symlink_metadata(path).unwrap().ino();
            ino(dest) == ino(&source)
        }
    }
}

/// Another program changes the destination just before a link is swapped in:
/// a file of its own is treated like the one that was there, a folder stays
/// whole and fails the step, and nothing is left lying around.
#[test]
fn what_another_program_puts_in_the_place_of_a_link_is_treated_as_for_a_copy() {
    if !exchange_available() {
        return;
    }
    for symbolic in [false, true] {
        for outsider in [Outsider::File, Outsider::Dir, Outsider::Gone] {
            let fs = FoldCaseFs {
                before_exchange: Some(outsider),
                ..FoldCaseFs::default()
            };
            let (world, dest, report) = link_over(fs, symbolic);
            let what = format!("{symbolic} {outsider:?}: {report:?}");
            assert!(partials_in(dest.parent().unwrap()).is_empty(), "{what}");
            if outsider == Outsider::Dir {
                assert_eq!(report.errors.len(), 1, "{what}");
                let said = &report.errors[0].message;
                assert!(said.contains("a.txt is a folder, and a file does not replace one"));
                assert!(!said.contains(".duet-partial-"), "{what}");
                let precious = std::fs::read(dest.join("precious.txt")).unwrap();
                assert_eq!(precious, b"precious", "{what}");
            } else {
                assert!(report.errors.is_empty(), "{what}");
                assert!(is_the_link(&world, &dest, symbolic), "{what}");
            }
        }
    }
}

/// As for a copy: what came out of the destination is removed or named, never
/// lost sight of.
#[test]
fn every_failure_of_a_links_swap_keeps_what_it_took_out() {
    if !exchange_available() {
        return;
    }
    for symbolic in [false, true] {
        for fault in [
            ExchangeFault::Refused,
            ExchangeFault::AnswerLost,
            ExchangeFault::IdentityOfPartialFails,
            ExchangeFault::RemoveOfPartialFails,
            ExchangeFault::FirstRemoveOfPartialFails,
            ExchangeFault::AnswerLostThenIdentityFails,
        ] {
            let fs = FoldCaseFs {
                exchange_fault: Some(fault),
                ..FoldCaseFs::default()
            };
            let (world, dest, report) = link_over(fs, symbolic);
            let what = format!("{symbolic} {fault:?}: {report:?}");
            assert!(is_the_link(&world, &dest, symbolic), "{what}");
            let left = partials_in(dest.parent().unwrap());
            if matches!(fault, ExchangeFault::Refused | ExchangeFault::AnswerLost) {
                assert!(report.errors.is_empty() && left.is_empty(), "{what}");
            } else {
                assert_eq!(left, [pattern(33, 700)], "{what}");
                assert_eq!(report.errors.len(), 1, "{what}");
                assert!(
                    report.errors[0].message.contains(".duet-partial-"),
                    "{what}"
                );
            }
        }
    }
}

/// The destination is removed between the check and the swap: the swap
/// is refused (nothing to swap with), and the copy is published with no
/// replace on the next look.
#[test]
fn a_destination_removed_before_the_swap_gets_the_copy_all_the_same() {
    if !exchange_available() {
        return;
    }
    let (_world, dst, report) = overwrite_once(
        Arc::new(FoldCaseFs {
            before_exchange: Some(Outsider::Gone),
            ..FoldCaseFs::default()
        }),
        false,
    );
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), pattern(32, 2000));
    assert!(partials_in(&dst).is_empty());
}

/// Two hard links to one file from before the job (snapshot folders, or F2
/// from one to the other) and a `Rename` between them, killed with its
/// conflict still open: on disk that is what a rename by link cut in half
/// looks like. Nothing tells the two apart, so a resume removes neither
/// name, whatever the policy, and says so.
#[test]
fn a_resumed_rename_removes_neither_of_two_names_of_one_file() {
    use duet_ops::{Plan, PlanOptions, RecoveryReport, Step};

    for policy in [
        ConflictPolicy::Skip,
        ConflictPolicy::Overwrite,
        ConflictPolicy::OverwriteIfOlder,
    ] {
        for folder in ["", duet_vfs::failpoint::NO_RENAME_FLAGS] {
            for (from, to) in [("mon/a", "tue/a"), ("mon/a", "mon/b")] {
                let world = World::new();
                let dir = world.root.join(folder);
                let (source, dest) = (dir.join(from), dir.join(to));
                write_file(&source, b"mine");
                std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
                std::fs::hard_link(&source, &dest).unwrap();
                let step = Step::Rename {
                    source: vp(&source),
                    dest: vp(&dest),
                    conflict: Some(policy),
                    depends_on: None,
                };
                let options = PlanOptions {
                    default_conflict: policy,
                    ..PlanOptions::default()
                };
                let report = RecoveryReport {
                    job_id: duet_ops::JobId(1),
                    kind: JobKind::Move,
                    plan: Plan::new(vec![step], options),
                    incomplete_steps: vec![0],
                    orphaned_partials: Vec::new(),
                    withdrawn: Vec::new(),
                    unsuccessful_steps: Vec::new(),
                    not_started_steps: Vec::new(),
                    last_outcome: None,
                };
                let what = format!("{policy:?} {folder:?} {from} to {to}");
                let resumed = block_on(duet_ops::prepare_resume(
                    &LocalFs,
                    &report,
                    crate::harness::no_journals(),
                ))
                .unwrap();
                assert_eq!(resumed.redo, [0], "{what}: the step is not done");
                let job = crate::harness::run_job(
                    crate::harness::Backend::Local.fs(),
                    &world.state,
                    2,
                    JobKind::Move,
                    resumed.plan,
                    1,
                );
                assert_eq!(std::fs::read(&source).unwrap(), b"mine", "{what}");
                assert_eq!(std::fs::read(&dest).unwrap(), b"mine", "{what}");
                assert_eq!(job.errors.len() + job.skipped.len(), 1, "{what}: {job:?}");
            }
        }
    }
}

/// A `Rename` that had finished, over a file it was told to overwrite, and a
/// file with a private name of the right form that is not Duet's: the resume
/// must not put it anywhere, least of all over the moved file.
#[test]
fn a_planted_private_file_is_neither_moved_nor_removed() {
    use duet_ops::{Plan, PlanOptions, RecoveryReport, Step};

    for old_name_taken in [false, true] {
        for discard in [false, true] {
            let world = World::new();
            let (source, dest) = (world.root.join("src/a"), world.root.join("dst/a"));
            let planted = world.root.join("src/.duet-partial-1f-a.renamed");
            write_file(&dest, b"moved");
            write_file(&planted, b"plant");
            // As much like the moved file as another file can be.
            for file in [&dest, &planted] {
                crate::harness::set_mtime(file, 1_700_000_000);
                let link = world.state.join(file.file_name().unwrap());
                std::fs::hard_link(file, link).unwrap();
            }
            if old_name_taken {
                write_file(&source, b"saved");
            }
            let step = Step::Rename {
                source: vp(&source),
                dest: vp(&dest),
                conflict: Some(ConflictPolicy::Overwrite),
                depends_on: None,
            };
            let options = PlanOptions {
                default_conflict: ConflictPolicy::Overwrite,
                ..PlanOptions::default()
            };
            let report = RecoveryReport {
                job_id: duet_ops::JobId(1),
                kind: JobKind::Move,
                plan: Plan::new(vec![step], options),
                incomplete_steps: vec![0],
                orphaned_partials: Vec::new(),
                withdrawn: Vec::new(),
                unsuccessful_steps: Vec::new(),
                not_started_steps: Vec::new(),
                last_outcome: None,
            };
            if discard {
                let left = block_on(duet_ops::discard_orphaned_partials(
                    &LocalFs,
                    &report,
                    crate::harness::no_journals(),
                ));
                assert_eq!(left.unwrap().left, [vp(&planted)]);
            } else {
                let resumed = block_on(duet_ops::prepare_resume(
                    &LocalFs,
                    &report,
                    crate::harness::no_journals(),
                ))
                .unwrap();
                let fs = crate::harness::Backend::Local.fs();
                let job =
                    crate::harness::run_job(fs, &world.state, 2, JobKind::Move, resumed.plan, 1);
                assert!(job.errors.is_empty(), "{job:?}");
                let named = job.skipped.iter().any(|s| s.path == vp(&planted));
                assert!(named, "{job:?}");
                assert_eq!(job.skipped.len(), 1 + usize::from(old_name_taken));
            }
            assert_eq!(std::fs::read(&dest).unwrap(), b"moved");
            assert_eq!(std::fs::read(&planted).unwrap(), b"plant");
            let old = std::fs::read(&source).ok();
            assert_eq!(old, old_name_taken.then(|| b"saved".to_vec()));
        }
    }
}

/// Renaming a file over another name of itself changes nothing, whether the
/// drive shows one inode number for both, one for each, or takes two
/// spellings for one entry. It is not called done, and "delete one of the
/// two" is said only where there are two.
#[test]
fn an_overwrite_that_changed_nothing_is_not_called_done() {
    use duet_ops::{Plan, PlanOptions, Step};

    for (to, numbered_apart) in [("b.txt", false), ("b.txt", true), ("A.txt", false)] {
        let world = World::new();
        let dir = world.root.join(NOCASE);
        let from = dir.join("a.txt");
        write_file(&from, b"mine");
        if to == "b.txt" {
            std::fs::hard_link(&from, dir.join(to)).unwrap();
        }
        let step = Step::Rename {
            source: vp(&from),
            dest: vp(&dir.join(to)),
            conflict: Some(ConflictPolicy::Overwrite),
            depends_on: None,
        };
        let plan = Plan::new(vec![step], PlanOptions::default());
        let fs = Arc::new(FoldCaseFs {
            number_apart: numbered_apart,
            // (Numbers are good on every drive that has it.)
            no_exchange: numbered_apart,
            ..FoldCaseFs::default()
        });
        let job = crate::harness::run_job(fs, &world.state, 1, JobKind::Move, plan, 1);
        let what = format!("{to} {numbered_apart}: {job:?}");
        assert!(job.errors.is_empty(), "{what}");
        assert_eq!(job.skipped.len(), 1, "{what}");
        let advice = job.skipped[0].reason.contains("delete one of the two");
        assert_eq!(advice, to == "b.txt" && !numbered_apart, "{what}");
        assert_eq!(std::fs::read(&from).unwrap(), b"mine");
    }
}

/// The move into the trash happened, but its answer was lost: the file is in
/// the trash, so its `.trashinfo` stays, whatever the job says.
#[test]
fn the_sidecar_of_a_file_that_did_get_into_the_trash_stays() {
    let world = World::new();
    let file = world.root.join("file");
    write_file(&file, b"mine");
    let (plan, entry) = crate::drive_trash::plan_trashing(&file, &world.root.join(NOCASE));
    // As the folder that ignores case has it.
    let home = world.root.join(NOCASE);
    std::fs::rename(home.join("Trash"), home.join("trash")).unwrap();
    let fs = Arc::new(FoldCaseFs {
        lose_first_reply: true,
        ..FoldCaseFs::default()
    });
    let kind = JobKind::Delete { permanent: false };
    let report = crate::harness::run_job(fs.clone(), &world.state, 1, kind, plan, 1);
    assert!(!report.errors.is_empty(), "{report:?}");
    assert!(!file.exists());
    for path in [&entry.content_path, &entry.info_path] {
        let found = block_on(fs.stat(&vp(path), false)).is_ok();
        assert!(found, "{}", path.display());
    }
}

/// Two jobs with the same trash entry, one step of each in turn: the first
/// has written the `.trashinfo`, the second one finds it and moves the file.
/// The first then finds the file gone, or its name in the trash taken; the
/// `.trashinfo` belongs to what is in the trash.
#[test]
fn a_sidecar_that_another_job_has_used_stays() {
    for another in [false, true] {
        let world = World::new();
        let file = world.root.join("file");
        write_file(&file, b"mine");
        let home = world.root.join(NOCASE);
        let (plan, entry) = crate::drive_trash::plan_trashing(&file, &home);
        // As the folder that ignores case has it.
        std::fs::rename(home.join("Trash"), home.join("trash")).unwrap();
        let fs = Arc::new(FoldCaseFs {
            same_job_twice: Some(another),
            ..FoldCaseFs::default()
        });
        let kind = JobKind::Delete { permanent: false };
        let report = crate::harness::run_job(fs.clone(), &world.state, 1, kind, plan, 1);
        // (That very file is in the trash: done, whoever did it.)
        let failed = report.errors.len() + report.skipped.len();
        assert_eq!(failed, usize::from(another), "{report:?}");
        for path in [&entry.content_path, &entry.info_path] {
            let found = block_on(fs.stat(&vp(path), false)).is_ok();
            assert!(found, "another file: {another}, {}", path.display());
        }
    }
}

/// Onto itself through a symlink on another drive, where the driver has no
/// numbers: the source would be copied over itself and then removed.
#[test]
fn a_file_without_a_number_is_not_moved_onto_itself() {
    use duet_ops::PlannerError;

    let world = World::with_second_device();
    let (dir, other) = (world.root.join("dir"), world.root.join("other"));
    write_file(&dir.join("f"), b"the only copy");
    write_file(&other.join("f"), b"old");
    let link = |name: &str, to: &Path| {
        let at = world.far().join(name);
        std::os::unix::fs::symlink(to, &at).unwrap();
        at
    };
    let fs = FoldCaseFs {
        no_number: Some(""),
        ..FoldCaseFs::default()
    };
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let sources = [vp(&dir.join("f"))];
    let cancel = CancelToken::new();
    for to in [dir.clone(), link("same", &dir)] {
        let moved = block_on(plan_move(&fs, &sources, &vp(&to), options, &cancel));
        let copied = block_on(plan_copy(&fs, &sources, &vp(&to), options, &cancel));
        for plan in [moved, copied] {
            assert!(
                matches!(plan, Err(PlannerError::SameFile { .. })),
                "{plan:?}"
            );
        }
    }
    // Another file of that name is still overwritten as asked.
    let to = link("another", &other);
    let plan = block_on(plan_move(&fs, &sources, &vp(&to), options, &cancel)).unwrap();
    let job = crate::harness::run_job(Arc::new(fs), &world.state, 1, JobKind::Move, plan, 1);
    assert!(job.errors.is_empty() && job.skipped.is_empty(), "{job:?}");
    assert_eq!(std::fs::read(other.join("f")).unwrap(), b"the only copy");
    assert!(!dir.join("f").exists());
}

/// The job's own output, whose number is missing when it is looked at again:
/// no number does not make it another file.
#[test]
fn an_output_without_a_number_is_still_the_jobs_own() {
    let world = World::new();
    let sources = [
        world.root.join("a/README.md"),
        world.root.join("b/readme.md"),
    ];
    write_file(&sources[0], b"one");
    write_file(&sources[1], b"two");
    let to = world.root.join(NOCASE);
    std::fs::create_dir(&to).unwrap();
    let fs = Arc::new(FoldCaseFs {
        number_apart: true,
        no_number: Some("/README.md"),
        no_exchange: true,
        ..FoldCaseFs::default()
    });
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let sources = sources.map(|s| vp(&s));
    let cancel = CancelToken::new();
    let plan = block_on(plan_move(&*fs, &sources, &vp(&to), options, &cancel)).unwrap();
    let job = crate::harness::run_job(fs, &world.state, 1, JobKind::Move, plan, 1);
    assert_eq!(job.errors.len() + job.skipped.len(), 1, "{job:?}");
    assert_eq!(std::fs::read(real(&sources[1])).unwrap(), b"two");
    assert_eq!(std::fs::read(to.join("readme.md")).unwrap(), b"one");
}

/// A driver that numbers all files alike: two files are not one, nor is the
/// user told to delete either.
#[test]
fn files_with_one_number_are_overwritten_all_the_same() {
    use duet_ops::{Plan, PlanOptions, Step};

    for saved_after in [false, true] {
        let world = World::new();
        let dir = world.root.join(NOCASE);
        let (from, to) = (dir.join("a.txt"), dir.join("b.txt"));
        write_file(&from, b"new");
        write_file(&to, b"old");
        let step = Step::Rename {
            source: vp(&from),
            dest: vp(&to),
            conflict: Some(ConflictPolicy::Overwrite),
            depends_on: None,
        };
        let plan = Plan::new(vec![step], PlanOptions::default());
        let fs = Arc::new(FoldCaseFs {
            one_number: true,
            saved_after,
            ..FoldCaseFs::default()
        });
        let job = crate::harness::run_job(fs, &world.state, 1, JobKind::Move, plan, 1);
        assert!(job.errors.is_empty(), "{job:?}");
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        let left = std::fs::read(&from).ok();
        assert_eq!(left, saved_after.then(|| b"sss".to_vec()));
        // It looks as if nothing had happened, but not certainly so.
        assert_eq!(job.skipped.len(), usize::from(saved_after));
        let advice = |s: &duet_ops::SkipEntry| s.reason.contains("delete one of the two");
        assert!(!job.skipped.iter().any(advice), "{job:?}");
    }
}

/// Killed with another program's save set aside, and the drive has another
/// device number when the job is discarded or resumed. Where the folders can
/// be known again by their time of birth, nothing changes; where not, the
/// discard goes through all the same, and names the save, or its folder if
/// that is refused as not being the one it was. The save stays.
#[test]
fn a_discard_on_a_drive_with_other_numbers_names_the_file_or_its_folder() {
    use duet_ops::{AnchorRole, JobRoot, Plan, PlanOptions, RecoveryReport, ResumeError, Step};

    for folder in ["src", "src/below"] {
        let world = World::new();
        let folder = world.root.join(folder);
        let (source, dest) = (folder.join("a"), world.root.join("dst/a"));
        let aside = folder.join(".duet-partial-1f-a.renamed");
        write_file(&dest, b"moved");
        write_file(&aside, b"saved");
        let step = Step::Rename {
            source: vp(&source),
            dest: vp(&dest),
            conflict: None,
            depends_on: None,
        };
        let mut plan = Plan::new(vec![step], PlanOptions::default());
        plan.roots = [
            ("src", AnchorRole::Source),
            ("dst", AnchorRole::Destination),
        ]
        .map(|(name, role)| JobRoot {
            path: vp(&world.root.join(name)),
            identity: None,
            born: None,
            mount: None,
            role,
        })
        .to_vec();
        block_on(plan.record_root_identities(&LocalFs));
        let births_known = plan.roots.iter().all(|root| root.born.is_some());
        for root in &mut plan.roots {
            root.identity = root.identity.map(|(dev, ino)| (dev + 1, ino));
        }
        let known_again = RecoveryReport {
            job_id: duet_ops::JobId(1),
            kind: JobKind::Move,
            plan,
            incomplete_steps: vec![0],
            orphaned_partials: Vec::new(),
            withdrawn: Vec::new(),
            unsuccessful_steps: Vec::new(),
            not_started_steps: Vec::new(),
            last_outcome: None,
        };
        let mut unknown = known_again.clone();
        for root in &mut unknown.plan.roots {
            root.born = None;
        }
        let discarded = |report| {
            let found = block_on(duet_ops::discard_orphaned_partials(
                &LocalFs,
                report,
                crate::harness::no_journals(),
            ))
            .unwrap();
            (found.left, found.unseen)
        };
        let the_file = (vec![vp(&aside)], vec![]);
        if births_known {
            assert_eq!(discarded(&known_again), the_file);
        }
        let expected = if folder.ends_with("below") {
            (vec![], vec![vp(&folder)])
        } else {
            the_file
        };
        assert_eq!(discarded(&unknown), expected);
        let resumed = block_on(duet_ops::prepare_resume(
            &LocalFs,
            &unknown,
            crate::harness::no_journals(),
        ));
        let away = matches!(resumed, Err(ResumeError::Away { .. }));
        assert!(away, "{resumed:?}");
        assert_eq!(std::fs::read(&aside).unwrap(), b"saved");
    }
}

/// A scratch file that cannot be removed does not hide a save set aside
/// beside it; a folder that cannot be listed stops the resume and is named.
#[test]
fn a_save_set_aside_is_found_beside_a_scratch_file_that_stays() {
    use duet_ops::{Plan, PlanOptions, RecoveryReport, ResumeError, Step};

    let world = World::new();
    let folder = world.root.join("src");
    // (A folder in its place: `remove` of a file fails for anybody, root
    // too, and the name comes first or last as the filesystem likes.)
    let scratch = folder.join(".duet-partial-1f-duet-link-numbers");
    std::fs::create_dir_all(scratch.join("x")).unwrap();
    let aside = folder.join(".duet-partial-1f-a.renamed");
    write_file(&aside, b"saved");
    write_file(&world.root.join("dst/a"), b"moved");
    let step = Step::Rename {
        source: vp(&folder.join("a")),
        dest: vp(&world.root.join("dst/a")),
        conflict: None,
        depends_on: None,
    };
    let report = RecoveryReport {
        job_id: duet_ops::JobId(1),
        kind: JobKind::Move,
        plan: Plan::new(vec![step], PlanOptions::default()),
        incomplete_steps: vec![0],
        orphaned_partials: Vec::new(),
        withdrawn: Vec::new(),
        unsuccessful_steps: Vec::new(),
        not_started_steps: Vec::new(),
        last_outcome: None,
    };
    let found = block_on(duet_ops::discard_orphaned_partials(
        &LocalFs,
        &report,
        crate::harness::no_journals(),
    ))
    .unwrap();
    assert_eq!((found.left, found.unseen), (vec![vp(&aside)], vec![]));

    // A file where the folder was cannot be listed.
    std::fs::remove_dir_all(&folder).unwrap();
    write_file(&folder, b"");
    let resumed = block_on(duet_ops::prepare_resume(
        &LocalFs,
        &report,
        crate::harness::no_journals(),
    ));
    let Err(ResumeError::Unseen { folder: named, .. }) = resumed else {
        panic!("{resumed:?}");
    };
    assert_eq!(named, vp(&folder));
}
