// SPDX-License-Identifier: MIT
//! Files another program changes while a job runs, between the look the plan
//! was made from and the removal of the source.
//!
//! A move to another drive removes every source at its end, hours after the
//! first copy if it is a big one, and makes hard links from one copy. The
//! oracle is the same everywhere: whatever content there ever was is still
//! somewhere, and a name that was left behind is in the report.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use duet_ops::{
    AnchorRole, CancelToken, Durability, JobKind, JobReport, Plan, PlanOptions, Step, plan_copy,
    plan_from_report, plan_move,
};
use duet_types::{Caps, ErrorKind, MetaPatch, Metadata, Result as VfsResult, VPath, VfsError};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, EntryIdentity, FileSystem,
    ListOpts, LocalFs, Mode, RemoveKind, RenameFlags, SyncFsOutcome, VolumeStats, WriteOpts,
    WriterHold, Writers,
};
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::harness::{
    Backend, ChildSpec, JOB, RESUME_JOB, World, block_on, crash_at, run_job, set_mtime, vp,
    write_file,
};

/// What a drive's inode numbers are good for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Numbers {
    Kept,
    /// Another at every look (FAT, once the file was out of the cache).
    Changing,
    /// One for all files (some FUSE drivers).
    One,
    None,
}

type Action = Box<dyn FnOnce() + Send>;

/// `LocalFs` where another program acts at a chosen moment.
pub struct MeanwhileFs {
    numbers: Numbers,
    /// It keeps no times.
    timeless: bool,
    /// It keeps no times of birth.
    pub no_births: bool,
    /// Its numbers and change times are only made up while a file is in the cache.
    pub lent: bool,
    /// It cannot tell whether a file is open for writing.
    no_holds: bool,
    looks: AtomicU64,
    /// `(moment, what then happens)`, one after the other: `read <name>` (its content was
    /// copied), `made <name>` (the copy, link or symlink has its name),
    /// `hash <name>` (it was opened to be compared), `held <name>` (writers
    /// are held off, or were asked for), each just after; `removing <name>`
    /// and `flush <name>` just before. `listed <folder>`: some of its names
    /// were read.
    meanwhile: Mutex<VecDeque<(String, Action)>>,
    /// Every moment, in order: which copy of a batch comes first is not
    /// fixed.
    moments: Arc<Mutex<Vec<String>>>,
    /// Sources that cannot be removed.
    stuck: Mutex<Vec<&'static str>>,
    held: Arc<Held>,
}

/// The files on which writers are held off just now, and what the job read or
/// flushed meanwhile, which it must not: other programs wait.
#[derive(Default)]
struct Held {
    now: Mutex<Vec<VPath>>,
    meanwhile: Mutex<Vec<String>>,
}

struct Hold {
    inner: Box<dyn WriterHold>,
    path: VPath,
    held: Arc<Held>,
}

impl WriterHold for Hold {
    fn entry(&self) -> EntryIdentity {
        self.inner.entry()
    }
    fn is_undisturbed(&self) -> bool {
        self.inner.is_undisturbed()
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut now = self.held.now.lock().unwrap();
        let at = now.iter().position(|p| *p == self.path).unwrap();
        now.remove(at);
    }
}

impl MeanwhileFs {
    pub fn new(numbers: Numbers) -> MeanwhileFs {
        MeanwhileFs {
            numbers,
            timeless: false,
            no_births: false,
            lent: false,
            no_holds: false,
            looks: AtomicU64::new(1 << 40),
            meanwhile: Mutex::default(),
            moments: Arc::default(),
            stuck: Mutex::new(Vec::new()),
            held: Arc::default(),
        }
    }

    /// After what was asked for before.
    pub fn then(self, moment: &str, action: impl FnOnce() + Send + 'static) -> MeanwhileFs {
        let next = (moment.to_string(), Box::new(action) as Action);
        self.meanwhile.lock().unwrap().push_back(next);
        self
    }

    fn reached(&self, what: &str, p: &VPath) {
        let moment = format!("{what} {}", p.inner().file_name().unwrap_or_default());
        self.moments.lock().unwrap().push(moment.clone());
        let mut meanwhile = self.meanwhile.lock().unwrap();
        let next = meanwhile.pop_front_if(|(at, _)| *at == moment);
        drop(meanwhile);
        if let Some((_, action)) = next {
            // (It may block.)
            tokio::task::block_in_place(action);
        }
    }

    /// Something slow, for which nobody may be held off.
    fn slow(&self, what: &str, p: &VPath) {
        let now = self.held.now.lock().unwrap();
        if !now.is_empty() {
            let mut meanwhile = self.held.meanwhile.lock().unwrap();
            meanwhile.push(format!("{what} {p} while {now:?} is held"));
        }
    }

    fn renumber(&self, meta: &mut Metadata) {
        if self.timeless {
            (meta.modified, meta.changed) = (None, None);
        }
        if self.no_births {
            meta.created = None;
        }
        if self.lent {
            let look = self.looks.fetch_add(1, Ordering::SeqCst) as i64;
            meta.changed = Some(duet_types::Timestamp {
                secs: look,
                nanos: 0,
            });
        }
        match self.numbers {
            Numbers::Kept => {}
            _ if meta.is_dir() => {}
            Numbers::Changing => meta.ino = Some(self.looks.fetch_add(1, Ordering::SeqCst)),
            Numbers::One => meta.ino = Some(7),
            Numbers::None => meta.ino = None,
        }
    }
}

#[async_trait]
impl FileSystem for MeanwhileFs {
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
        let dir = p.clone();
        Box::pin(LocalFs.read_dir(p, opts).map(move |chunk| {
            // (Only where a test waits for it.)
            let next = |(at, _): &(String, Action)| at.starts_with("listed ");
            let is_next = self.meanwhile.lock().unwrap().front().is_some_and(next);
            if is_next {
                self.reached("listed", &dir);
            }
            chunk.map(|mut entries| {
                for entry in &mut entries {
                    self.renumber(&mut entry.metadata);
                }
                entries
            })
        }))
    }
    async fn stat(&self, p: &VPath, follow: bool) -> VfsResult<Metadata> {
        let mut meta = LocalFs.stat(p, follow).await?;
        self.renumber(&mut meta);
        Ok(meta)
    }
    async fn numbers_are_lent(&self, _: &VPath) -> bool {
        self.lent
    }
    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        self.numbers == Numbers::Kept && LocalFs.exchange_replace_supported(p).await
    }
    async fn volume_stats(&self, p: &VPath) -> VfsResult<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> VfsResult<Box<dyn AsyncReadSeek>> {
        self.slow("read", p);
        let opened = LocalFs.open_read(p).await;
        self.reached("hash", p);
        opened
    }
    async fn hold_off_writers(&self, p: &VPath) -> VfsResult<Writers> {
        let found = match self.no_holds {
            true => Ok(Writers::Unsupported),
            false => LocalFs.hold_off_writers(p).await,
        };
        let found = found.map(|writers| match writers {
            Writers::HeldOff(inner) => {
                self.held.now.lock().unwrap().push(p.clone());
                let (path, held) = (p.clone(), Arc::clone(&self.held));
                Writers::HeldOff(Box::new(Hold { inner, path, held }))
            }
            other => other,
        });
        self.reached("held", p);
        found
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> VfsResult<Box<dyn AsyncWriteCommit>> {
        LocalFs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> VfsResult<()> {
        LocalFs.create_dir(p, mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> VfsResult<()> {
        let name = p.inner().file_name().unwrap_or_default();
        if kind == RemoveKind::File && self.stuck.lock().unwrap().contains(&name) {
            let e = VfsError::new(ErrorKind::Permission, "injected").with_path(p.clone());
            return Err(Box::new(e));
        }
        self.reached("removing", p);
        LocalFs.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> VfsResult<()> {
        LocalFs.rename(from, to, flags).await?;
        self.reached("made", to);
        Ok(())
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> VfsResult<()> {
        LocalFs.link(source, dest).await?;
        self.reached("made", dest);
        Ok(())
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> VfsResult<()> {
        LocalFs.symlink(target, link_path).await?;
        self.reached("made", link_path);
        Ok(())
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
        let outcome = LocalFs.server_side_copy(from, to, on_progress).await;
        self.reached("read", from);
        outcome
    }
    async fn sync(&self, p: &VPath) -> VfsResult<()> {
        self.slow("flush", p);
        self.reached("flush", p);
        LocalFs.sync(p).await
    }
    async fn sync_fs(&self, p: &VPath) -> VfsResult<SyncFsOutcome> {
        self.slow("flush the drive of", p);
        LocalFs.sync_fs(p).await
    }
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        LocalFs.journal_is_certain(p).await
    }
}

/// How another program changes a file. The new content is as long as the
/// old one, and none of the files was written to in this century's twenties.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Change {
    /// Written beside it and renamed over it, as editors save.
    Saved,
    /// Through the name itself: a hard link shows it as well.
    InPlace,
    /// The name is a hard link to another file (`zz`) now.
    LinkedElsewhere,
}

const ALL: [Change; 3] = [Change::Saved, Change::InPlace, Change::LinkedElsewhere];
const NEW: &[u8] = b"new save";
const OLD: &[u8] = b"original";

fn change(at: &Path, how: Change) {
    match how {
        Change::Saved => {
            let beside = at.with_extension("saving");
            write_file(&beside, NEW);
            std::fs::rename(&beside, at).unwrap();
        }
        Change::InPlace => std::fs::write(at, NEW).unwrap(),
        Change::LinkedElsewhere => {
            let other = at.with_file_name("zz");
            write_file(&other, NEW);
            std::fs::remove_file(at).unwrap();
            std::fs::hard_link(&other, at).unwrap();
        }
    }
}

struct Move {
    world: World,
    sources: Vec<PathBuf>,
}

impl Move {
    /// `links` are names of one file, `src/<name>`, in the order in which
    /// the job meets them; the first is copied. `single` is a file of its
    /// own.
    fn of(links: &[&str], single: Option<&str>) -> Move {
        let world = World::with_second_device();
        let at = |name: &str| world.root.join("src").join(name);
        write_file(&at(links[0]), OLD);
        set_mtime(&at(links[0]), 1_000_000_000);
        for link in &links[1..] {
            std::fs::hard_link(at(links[0]), at(link)).unwrap();
        }
        if let Some(single) = single {
            write_file(&at(single), OLD);
            set_mtime(&at(single), 1_000_000_000);
        }
        let sources = links.iter().copied().chain(single).map(at).collect();
        Move { world, sources }
    }

    fn from(&self, name: &str) -> PathBuf {
        self.world.root.join("src").join(name)
    }

    fn to(&self, name: &str) -> PathBuf {
        self.world.far().join(name)
    }

    fn plan(&self, fs: &dyn FileSystem, verify: bool) -> Plan {
        let sources: Vec<VPath> = self.sources.iter().map(|p| vp(p)).collect();
        let options = PlanOptions {
            verify,
            ..PlanOptions::default()
        };
        let cancel = CancelToken::new();
        let to = vp(self.world.far());
        block_on(plan_move(fs, &sources, &to, options, &cancel)).expect("plan")
    }

    fn run(&self, fs: MeanwhileFs, plan: Plan) -> JobReport {
        let held = Arc::clone(&fs.held);
        let report = run_job(Arc::new(fs), &self.world.state, JOB, JobKind::Move, plan, 1);
        let slow = held.meanwhile.lock().unwrap();
        assert!(slow.is_empty(), "{slow:?}");
        report
    }

    /// Everything under `src` and at the destination, but `zz`.
    fn contents(&self) -> Vec<Vec<u8>> {
        let folders = [self.world.root.join("src"), self.world.far().to_path_buf()];
        folders
            .iter()
            .filter_map(|dir| std::fs::read_dir(dir).ok())
            .flatten()
            .map(|entry| entry.unwrap().path())
            .filter(|path| !path.ends_with("zz"))
            .filter_map(|path| std::fs::read(path).ok())
            .collect()
    }

    /// `name` was left where it is, as it is now, and the report says so;
    /// everything else was moved without a word.
    #[track_caller]
    fn assert_only_left(&self, report: &JobReport, name: Option<&str>, context: &str) {
        let told = report.skipped.len() + report.errors.len();
        assert_eq!(told, usize::from(name.is_some()), "{context}: {report:?}");
        for source in &self.sources {
            let file = source.file_name().unwrap().to_str().unwrap();
            let left = name == Some(file);
            assert_eq!(source.exists(), left, "{context}: {file}, {report:?}");
            if !left {
                assert!(self.to(file).exists(), "{context}: {file}, {report:?}");
            }
        }
    }
}

impl Move {
    /// The comparison (a re-run's, or a second resume's) or the removal said
    /// why.
    #[track_caller]
    fn assert_only_left_after(&self, report: &JobReport, name: &str, context: bool) {
        for source in &self.sources {
            assert_eq!(source.exists(), source.ends_with(name), "{report:?}");
        }
        let told = report.errors.iter().map(|e| &e.message);
        let told: Vec<_> = told
            .chain(report.skipped.iter().map(|s| &s.reason))
            .collect();
        assert!(!told.is_empty(), "{context}: {report:?}");
        for message in told {
            assert!(message.contains("open for writing"), "{context}: {message}");
        }
    }
}

/// Both contents are still somewhere.
#[track_caller]
fn nothing_lost(moved: &Move, context: &str) {
    let contents = moved.contents();
    for content in [OLD, NEW] {
        let text = String::from_utf8_lossy(content);
        let there = contents.iter().any(|c| c == content);
        assert!(there, "{context}: {text:?} is lost");
    }
}

/// While writers are held off, other programs wait: the copy is on disk
/// before that, also one that had to be compared again right before the
/// removal, which is flushed again because it can be another file by then
/// ([`Move::run`] looks for anything slow in between).
#[test]
fn what_was_compared_is_flushed_before_writers_are_held_off() {
    for compared in [false, true] {
        let moved = Move::of(&["a", "b"], Some("single"));
        std::os::unix::fs::symlink("text", moved.from("link")).unwrap();
        std::fs::create_dir(moved.from("empty")).unwrap();
        let mut sources = moved.sources.clone();
        sources.extend([moved.from("link"), moved.from("empty")]);
        let moved = Move { sources, ..moved };
        let plan = moved.plan(&LocalFs, false);
        let (from, to) = (moved.from("single"), moved.to("single"));
        moved.sources.iter().for_each(|at| old_enough(at));
        let mut fs = MeanwhileFs::new(Numbers::Kept);
        if compared {
            // (Long after the copy was flushed.)
            fs = fs.then("made link", move || {
                // The same content, by another program.
                set_mtime(&from, 1_100_000_000);
                let beside = to.with_extension("saving");
                write_file(&beside, OLD);
                std::fs::rename(&beside, &to).unwrap();
            });
        }
        let moments = Arc::clone(&fs.moments);
        let report = moved.run(fs, plan);
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");
        assert!(!moved.from("single").exists());
        let moments = moments.lock().unwrap();
        let last = |what: &str| moments.iter().rposition(|m| m == what);
        assert_eq!(last("hash single").is_some(), compared, "{moments:?}");
        let held = last("held single").unwrap();
        assert!(last("flush single") < Some(held), "{moments:?}");
        assert!(last("hash single") < last("flush single") || !compared);
        assert_eq!(moments[held + 1], "removing single", "{moments:?}");
    }
}

/// The same for a removal of a re-run, which compares with a copy that an
/// earlier job made.
#[test]
fn a_rerun_flushes_the_copy_it_compared_with() {
    let moved = Move::of(&["a"], Some("single"));
    let fs = MeanwhileFs::new(Numbers::Kept);
    fs.stuck.lock().unwrap().push("single");
    let plan = moved.plan(&LocalFs, false);
    let report = moved.run(fs, plan.clone());
    let again = plan_from_report(&plan, &report);
    old_enough(&moved.from("single"));
    let fs = MeanwhileFs::new(Numbers::Kept);
    let moments = Arc::clone(&fs.moments);
    let report = moved.run(fs, again);
    moved.assert_only_left(&report, None, "a re-run");
    let moments = moments.lock().unwrap();
    let last = |what: &str| moments.iter().rposition(|m| m == what);
    assert!(last("hash single").is_some(), "{moments:?}");
    assert!(last("hash single") < last("flush single"), "{moments:?}");
    assert!(last("flush single") < last("held single"), "{moments:?}");
}

/// A symlink pointed elsewhere while its copy is being flushed, which is long
/// after it was made: the last look at a source comes after the flush.
#[test]
fn a_symlink_changed_while_its_copy_is_flushed_stays() {
    let world = World::with_second_device();
    let source = world.root.join("link");
    std::os::unix::fs::symlink("old", &source).unwrap();
    let far = world.far().to_path_buf();
    let options = PlanOptions::default();
    let cancel = CancelToken::new();
    let plan = block_on(plan_move(
        &LocalFs,
        &[vp(&source)],
        &vp(&far),
        options,
        &cancel,
    ));
    let moment = format!("flush {}", far.file_name().unwrap().to_str().unwrap());
    let at = source.clone();
    let fs = MeanwhileFs::new(Numbers::Kept).then(&moment, move || {
        std::fs::remove_file(&at).unwrap();
        std::os::unix::fs::symlink("new", &at).unwrap();
    });
    let report = run_job(
        Arc::new(fs),
        &world.state,
        JOB,
        JobKind::Move,
        plan.unwrap(),
        1,
    );
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    assert_eq!(std::fs::read_link(&source).unwrap(), Path::new("new"));
    assert_eq!(
        std::fs::read_link(far.join("link")).unwrap(),
        Path::new("old")
    );
}

/// A file copied where a link was planned is flushed before it gets its name,
/// also in a plain copy, whose other files are flushed together.
#[test]
fn a_copy_made_instead_of_a_link_is_flushed_like_any_other() {
    let world = World::new();
    let (a, b) = (world.root.join("src/a"), world.root.join("src/b"));
    write_file(&a, OLD);
    std::fs::hard_link(&a, &b).unwrap();
    let sources = [vp(&a), vp(&b)];
    let to = world.root.join("dst");
    std::fs::create_dir(&to).unwrap();
    let options = PlanOptions::default();
    let plan = block_on(plan_copy(
        &LocalFs,
        &sources,
        &vp(&to),
        options,
        &CancelToken::new(),
    ));
    change(&b, Change::Saved);
    let fs = MeanwhileFs::new(Numbers::Kept);
    let moments = Arc::clone(&fs.moments);
    let report = run_job(
        Arc::new(fs),
        &world.state,
        JOB,
        JobKind::Copy,
        plan.unwrap(),
        1,
    );
    assert!(
        report.errors.is_empty() && report.skipped.is_empty(),
        "{report:?}"
    );
    assert_eq!(std::fs::read(to.join("b")).unwrap(), NEW);
    let moments = moments.lock().unwrap();
    let flushed = moments
        .iter()
        .position(|m| m.starts_with("flush .duet-partial-") && m.ends_with("-b"));
    let named = moments.iter().position(|m| m == "made b");
    assert!(flushed.is_some() && flushed < named, "{moments:?}");
}

/// `a` and `b` are one file when the move is planned, and one of the names
/// gets another content before the job starts.
#[test]
fn a_hard_link_replaced_before_the_move_starts_loses_no_content() {
    for verify in [false, true] {
        for numbers in [Numbers::Kept, Numbers::Changing, Numbers::One] {
            for replaced in ["a", "b"] {
                for how in [Change::Saved, Change::LinkedElsewhere] {
                    let context = format!("{replaced} {how:?}, {numbers:?}, verify {verify}");
                    let moved = Move::of(&["a", "b"], None);
                    let plan = moved.plan(&LocalFs, verify);
                    change(&moved.from(replaced), how);
                    let report = moved.run(MeanwhileFs::new(numbers), plan);
                    // `a` is copied as it is then, and `b`, which is not that
                    // file, as well.
                    moved.assert_only_left(&report, None, &context);
                    for name in ["a", "b"] {
                        let content = if name == replaced { NEW } else { OLD };
                        let at = moved.to(name);
                        assert_eq!(std::fs::read(&at).unwrap(), content, "{context}: {name}");
                    }
                }
                // Through either name it is one file still.
                let moved = Move::of(&["a", "b"], None);
                let plan = moved.plan(&LocalFs, verify);
                change(&moved.from(replaced), Change::InPlace);
                let report = moved.run(MeanwhileFs::new(numbers), plan);
                moved.assert_only_left(&report, None, "in place");
                assert_eq!(std::fs::read(moved.to("b")).unwrap(), NEW);
            }
        }
    }
}

/// Size and time as before, as after `cp -p` over a file: the number tells.
#[test]
fn a_source_replaced_by_one_of_equal_size_and_time_stays() {
    let moved = Move::of(&["a"], None);
    let plan = moved.plan(&LocalFs, false);
    let at = moved.from("a");
    let fs = MeanwhileFs::new(Numbers::Kept).then("made a", move || {
        change(&at, Change::Saved);
        set_mtime(&at, 1_000_000_000);
    });
    let report = moved.run(fs, plan);
    moved.assert_only_left(&report, Some("a"), "same size and time");
    nothing_lost(&moved, "same size and time");
}

/// The hard links of a drive that gives all files one number look like links
/// to one file, also where they are not, and size and time can be equal.
#[test]
fn different_files_with_one_number_are_copied_each() {
    use std::os::unix::fs::MetadataExt as _;
    for kind in [JobKind::Move, JobKind::Copy] {
        for changed in [None, Some("a2"), Some("b2")] {
            let context = format!("{kind:?}, {changed:?}");
            let mut moved = Move::of(&["a", "a2"], Some("b"));
            std::fs::write(moved.from("b"), b"another!").unwrap();
            set_mtime(&moved.from("b"), 1_000_000_000);
            std::fs::hard_link(moved.from("b"), moved.from("b2")).unwrap();
            moved.sources.push(moved.from("b2"));
            let fs = MeanwhileFs::new(Numbers::One);
            let plan = if kind == JobKind::Move {
                moved.plan(&fs, false)
            } else {
                let sources: Vec<VPath> = moved.sources.iter().map(|p| vp(p)).collect();
                let options = PlanOptions::default();
                let to = vp(moved.world.far());
                block_on(plan_copy(&fs, &sources, &to, options, &CancelToken::new())).unwrap()
            };
            let links = plan.totals.hardlinks_preserved;
            assert_eq!(links, 3, "{context}: the trap");
            if let Some(name) = changed {
                change(&moved.from(name), Change::Saved);
            }
            let state = &moved.world.state;
            let report = run_job(Arc::new(fs), state, JOB, kind, plan, 1);
            let told = report.skipped.len() + report.errors.len();
            assert_eq!(told, 0, "{context}: {report:?}");
            for name in ["a", "a2", "b", "b2"] {
                let expected = match name {
                    _ if changed == Some(name) => NEW,
                    "a" | "a2" => OLD,
                    _ => b"another!",
                };
                let at = moved.to(name);
                assert_eq!(std::fs::read(&at).unwrap(), expected, "{context}: {name}");
                assert_eq!(moved.from(name).exists(), kind == JobKind::Copy, "{name}");
            }
            // What is one file still arrives as one.
            let ino = |name: &str| std::fs::metadata(moved.to(name)).unwrap().ino();
            assert_eq!(ino("a") == ino("a2"), changed != Some("a2"), "{context}");
        }
    }
}

/// A copy has no name on another file's content either, and what is copied
/// in place of a link comes with its time and mode.
#[test]
fn a_copy_gives_no_name_to_another_files_content() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    for durability in [Durability::Batched, Durability::PerFile, Durability::None] {
        for replaced in ["a", "b"] {
            let moved = Move::of(&["a", "b", "c"], None);
            let sources: Vec<VPath> = moved.sources.iter().map(|p| vp(p)).collect();
            let options = PlanOptions {
                durability,
                ..PlanOptions::default()
            };
            let to = vp(moved.world.far());
            let cancel = CancelToken::new();
            let plan = block_on(plan_copy(&LocalFs, &sources, &to, options, &cancel)).unwrap();
            change(&moved.from(replaced), Change::Saved);
            set_mtime(&moved.from(replaced), 1_200_000_000);
            let mode = std::fs::Permissions::from_mode(0o640);
            std::fs::set_permissions(moved.from(replaced), mode).unwrap();
            let fs = Arc::new(MeanwhileFs::new(Numbers::Kept));
            let report = run_job(fs, &moved.world.state, JOB, JobKind::Copy, plan, 1);
            let context = format!("{replaced}, {durability:?}: {report:?}");
            assert!(
                report.errors.is_empty() && report.skipped.is_empty(),
                "{context}"
            );
            for name in ["a", "b", "c"] {
                let read = |at: PathBuf| std::fs::read(at).unwrap();
                assert_eq!(
                    read(moved.to(name)),
                    read(moved.from(name)),
                    "{name} {context}"
                );
            }
            if replaced == "b" {
                let meta = std::fs::metadata(moved.to("b")).unwrap();
                assert_eq!((meta.mtime(), meta.mode() & 0o777), (1_200_000_000, 0o640));
            }
        }
    }
}

/// The same while the job runs: after the content was read, after the copy
/// has its name, after the link has.
#[test]
fn a_source_changed_after_its_copy_stays() {
    for numbers in [
        Numbers::Kept,
        Numbers::Changing,
        Numbers::One,
        Numbers::None,
    ] {
        for name in ["a", "b", "single"] {
            for moment in ["read a", "made a", "read single", "made single", "made b"] {
                for how in ALL {
                    let context = format!("{name} {how:?} at {moment:?}, {numbers:?}");
                    let moved = Move::of(&["a", "b"], Some("single"));
                    let plan = moved.plan(&LocalFs, false);
                    let at = moved.from(name);
                    let fs = MeanwhileFs::new(numbers).then(moment, move || change(&at, how));
                    let moments = Arc::clone(&fs.moments);
                    let report = moved.run(fs, plan);
                    nothing_lost(&moved, &context);
                    let told = report.skipped.len() + report.errors.len();
                    let left = moved.sources.iter().filter(|s| s.exists()).count();
                    assert_eq!(told, left, "{context}: {report:?}");
                    // Whether the job had carried it over by then.
                    let moments = moments.lock().unwrap();
                    let position = |m: &str| moments.iter().position(|at| at == m).unwrap();
                    let by_then = |m: &str| position(m) <= position(moment);
                    let carried_over = match name {
                        "b" => by_then("made b") || how == Change::InPlace && by_then("read a"),
                        _ => by_then(&format!("read {name}")),
                    };
                    if carried_over {
                        assert!(told > 0, "{context}: {report:?}");
                    } else {
                        assert_eq!(told, 0, "{context}: {report:?}");
                    }
                    let folder = |left: bool| {
                        if left {
                            moved.from(name)
                        } else {
                            moved.to(name)
                        }
                    };
                    let now = std::fs::read(folder(moved.from(name).exists())).unwrap();
                    assert_eq!(now, NEW, "{context}: {report:?}");
                    // What was moved is under its own name.
                    for source in moved.sources.iter().filter(|s| !s.exists()) {
                        let file = source.file_name().unwrap().to_str().unwrap();
                        assert!(moved.to(file).exists(), "{context}: {file}");
                    }
                }
            }
        }
    }
}

/// Nothing is said about files that only look different: another time, or
/// other inode numbers at every look.
#[test]
fn a_source_with_the_same_content_is_moved_without_a_word() {
    for numbers in [
        Numbers::Kept,
        Numbers::Changing,
        Numbers::One,
        Numbers::None,
    ] {
        for touched in [None, Some("a"), Some("b"), Some("single")] {
            for moment in ["read a", "made a", "made b"] {
                let moved = Move::of(&["a", "b"], Some("single"));
                let plan = moved.plan(&LocalFs, false);
                let mut fs = MeanwhileFs::new(numbers);
                if let Some(name) = touched {
                    let at = moved.from(name);
                    fs = fs.then(moment, move || set_mtime(&at, 1_100_000_000));
                }
                let report = moved.run(fs, plan);
                let context = format!("{touched:?} at {moment}, {numbers:?}");
                moved.assert_only_left(&report, None, &context);
            }
        }
    }
}

#[test]
fn of_many_links_only_the_replaced_one_is_copied() {
    use std::os::unix::fs::MetadataExt as _;
    let names: Vec<String> = (0..60).map(|i| format!("link{i:02}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let moved = Move::of(&names, None);
    let plan = moved.plan(&LocalFs, false);
    let at = moved.from("link42");
    let fs = MeanwhileFs::new(Numbers::Kept);
    let fs = fs.then("made link00", move || change(&at, Change::Saved));
    let report = moved.run(fs, plan);
    nothing_lost(&moved, "many");
    moved.assert_only_left(&report, None, "many");
    assert_eq!(std::fs::read(moved.to("link42")).unwrap(), NEW);
    let links = std::fs::metadata(moved.to("link00")).unwrap().nlink();
    assert_eq!(links, 59);
}

/// A symlink pointed elsewhere, or saved over with a file, once it was made
/// anew at the destination.
#[test]
fn a_symlink_changed_after_it_was_moved_stays() {
    for file in [None, Some(false), Some(true)] {
        let mut moved = Move::of(&["a"], None);
        let link = moved.from("link");
        std::os::unix::fs::symlink("target", &link).unwrap();
        moved.sources.push(link.clone());
        let plan = moved.plan(&LocalFs, false);
        let mut fs = MeanwhileFs::new(Numbers::Kept);
        if let Some(file) = file {
            fs = fs.then("made link", move || {
                std::fs::remove_file(&link).unwrap();
                if file {
                    write_file(&link, NEW);
                } else {
                    std::os::unix::fs::symlink("elsewhere", &link).unwrap();
                }
            });
        }
        let report = moved.run(fs, plan);
        let left = file.map(|_| "link");
        let told = report.skipped.len() + report.errors.len();
        assert_eq!(told, left.iter().count(), "{file:?}: {report:?}");
        let there = moved.from("link").symlink_metadata().is_ok();
        assert_eq!(there, file.is_some(), "{file:?}: {report:?}");
    }
}

/// "Re-run failed", where only the removals had failed: the copies were made
/// by a job that is over, and there was all the time to change the sources.
#[test]
fn a_rerun_removes_only_what_is_still_what_was_copied() {
    for verify in [false, true] {
        for changed in [None, Some("a"), Some("b"), Some("single"), Some("link")] {
            let context = format!("{changed:?}, verify {verify}");
            let mut moved = Move::of(&["a", "b"], Some("single"));
            let link = moved.from("link");
            std::os::unix::fs::symlink("target", &link).unwrap();
            moved.sources.push(link);
            let plan = moved.plan(&LocalFs, verify);
            let fs = MeanwhileFs::new(Numbers::Kept);
            *fs.stuck.lock().unwrap() = vec!["a", "b", "single", "link"];
            let report = moved.run(fs, plan.clone());
            assert_eq!(report.errors.len(), 4, "{context}: {report:?}");
            if let Some(name) = changed {
                change(&moved.from(name), Change::Saved);
            }
            let plan = plan_from_report(&plan, &report);
            let fs = Arc::new(MeanwhileFs::new(Numbers::Kept));
            let report = run_job(fs, &moved.world.state, RESUME_JOB, JobKind::Move, plan, 1);
            if changed.is_some() {
                nothing_lost(&moved, &context);
            }
            // The comparison; the removal waited for it.
            assert_eq!(report.errors.len(), changed.iter().count(), "{context}");
            for error in &report.errors {
                assert!(error.message.contains("Move it again"), "{error:?}");
            }
            for name in ["a", "b", "single", "link"] {
                let there = moved.from(name).symlink_metadata().is_ok();
                assert_eq!(
                    there,
                    changed == Some(name),
                    "{context}: {name}, {report:?}"
                );
            }
        }
    }
}

/// Saved while it is compared with its copy, which takes minutes for a big
/// file: what was compared is not what would be removed.
#[test]
fn a_source_saved_while_it_is_compared_stays() {
    for rerun in [false, true] {
        for name in ["a", "b", "single"] {
            // (What is saved can be older, as after `cp -p`.)
            let context = format!("{name}, re-run {rerun}");
            let moved = Move::of(&["a", "b"], Some("single"));
            let mut plan = moved.plan(&LocalFs, false);
            let (at, touched) = (moved.from(name), moved.from(name));
            let fs = MeanwhileFs::new(Numbers::Kept);
            let hashed = format!("hash {name}");
            let save = move || {
                change(&at, Change::Saved);
                set_mtime(&at, 1_200_000_000);
            };
            let fs = if rerun {
                *fs.stuck.lock().unwrap() = vec!["a", "b", "single"];
                let report = moved.run(fs, plan.clone());
                plan = plan_from_report(&plan, &report);
                MeanwhileFs::new(Numbers::Changing).then(&hashed, save)
            } else {
                // Touched, so that it is compared, and then saved.
                let made = if name == "b" { "made b" } else { "made single" };
                fs.then(made, move || set_mtime(&touched, 1_100_000_000))
                    .then(&hashed, save)
            };
            let report = run_job(
                Arc::new(fs),
                &moved.world.state,
                RESUME_JOB,
                JobKind::Move,
                plan,
                1,
            );
            nothing_lost(&moved, &context);
            // (`a` and `b` are touched as one.)
            assert!(moved.from(name).exists(), "{context}: {report:?}");
            assert_eq!(report.skipped.len(), 1, "{context}: {report:?}");
        }
    }
}

/// The same while a resume is prepared, which compares what is still to be
/// removed as well.
#[test]
fn a_source_saved_while_a_resume_compares_it_stays() {
    let moved = Move::of(&["a"], Some("single"));
    let plan = moved.plan(&LocalFs, false);
    let is_removal = |step: &Step| matches!(step, Step::Remove { .. });
    let removal = plan.steps.iter().position(is_removal).unwrap();
    let spec = ChildSpec {
        kind: JobKind::Move,
        plan,
        backend: Backend::Local,
        concurrency: 1,
        job_id: JOB,
        state_dir: moved.world.state.clone(),
        linger: false,
    };
    crash_at(
        &moved.world,
        &spec,
        &format!("step.before_effect@{removal}"),
    );
    // (A copy made just now would be read again anyway.)
    set_mtime(&moved.to("single"), 1_100_000_000);
    let report = moved.world.scan(JOB).unwrap();
    let at = moved.from("single");
    let fs = MeanwhileFs::new(Numbers::Changing).then("hash single", move || {
        change(&at, Change::Saved);
        set_mtime(&at, 1_200_000_000);
    });
    let resume = block_on(duet_ops::prepare_resume(
        &fs,
        &report,
        crate::harness::no_journals(),
    ))
    .unwrap();
    assert!(fs.meanwhile.lock().unwrap().is_empty());
    let state = &moved.world.state;
    let report = run_job(
        Arc::new(fs),
        state,
        RESUME_JOB,
        JobKind::Move,
        resume.plan,
        1,
    );
    nothing_lost(&moved, "while a resume compared");
    assert!(moved.from("single").exists(), "{report:?}");
    assert!(!moved.from("a").exists(), "{report:?}");
}

/// A journal of an older version: a removal that does not say what it relies
/// on.
#[test]
fn a_move_removes_nothing_whose_copy_it_does_not_know() {
    let moved = Move::of(&["a"], None);
    let step = Step::Remove {
        target: vp(&moved.from("a")),
        mode: duet_ops::RemoveMode::File,
        depends_on: None,
    };
    let plan = Plan::new(vec![step], PlanOptions::default());
    let report = moved.run(MeanwhileFs::new(Numbers::Kept), plan);
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    assert!(moved.from("a").exists());
}

/// A save that leaves size and time as they were: on a drive that counts in
/// steps of 2 s if it comes right after the last one, elsewhere if the time
/// is put back, which the change time shows.
#[test]
fn a_save_with_the_old_size_and_time_is_noticed() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    for numbers in [Numbers::Changing, Numbers::One, Numbers::Kept] {
        for how in [Change::Saved, Change::InPlace] {
            let moved = Move::of(&["a"], None);
            let time = if numbers == Numbers::Kept {
                1_000_000_000
            } else {
                now()
            };
            set_mtime(&moved.from("a"), time);
            if numbers == Numbers::Kept {
                old_enough(&moved.from("a"));
            }
            let plan = moved.plan(&LocalFs, false);
            let at = moved.from("a");
            let fs = MeanwhileFs::new(numbers).then("made a", move || {
                change(&at, how);
                set_mtime(&at, time);
            });
            let report = moved.run(fs, plan);
            let context = format!("{numbers:?} {how:?}");
            nothing_lost(&moved, &context);
            moved.assert_only_left(&report, Some("a"), &context);
        }
    }
}

/// Until a file was last changed long enough ago for its times to tell (50 ms
/// on this machine's filesystems).
fn old_enough(at: &Path) {
    use std::os::unix::fs::MetadataExt as _;
    use std::time::{Duration, SystemTime};
    let meta = std::fs::symlink_metadata(at).unwrap();
    let changed = Duration::new(meta.ctime() as u64, meta.ctime_nsec() as u32);
    let then = SystemTime::UNIX_EPOCH + changed + Duration::from_millis(60);
    while SystemTime::now() < then {
        std::thread::yield_now();
    }
}

/// Files nobody touched are not read again, although each link the job
/// removes changes the others' change time.
#[test]
fn what_nobody_touched_is_not_read_again() {
    for numbers in [Numbers::Kept, Numbers::Changing] {
        let names: Vec<String> = (0..20).map(|i| format!("link{i:02}")).collect();
        let names: Vec<&str> = match numbers {
            Numbers::Kept => names.iter().map(String::as_str).collect(),
            // (There each link is compared before it is made.)
            _ => vec!["a"],
        };
        let moved = Move::of(&names, Some("single"));
        old_enough(&moved.from("single"));
        let plan = moved.plan(&LocalFs, false);
        let fs = MeanwhileFs::new(numbers);
        let moments = Arc::clone(&fs.moments);
        let report = moved.run(fs, plan);
        moved.assert_only_left(&report, None, "untouched");
        let moments = moments.lock().unwrap();
        let read = moments.iter().filter(|m| m.starts_with("hash")).count();
        assert_eq!(read, 0, "{numbers:?}: {moments:?}");
    }
}

/// The same in a re-run, where each is compared once: that a link of it was
/// removed is no change, whichever comes first.
#[test]
fn a_rerun_reads_every_hard_link_once() {
    let names = ["a", "b", "c"];
    let moved = Move::of(&names, None);
    let plan = moved.plan(&LocalFs, false);
    let fs = MeanwhileFs::new(Numbers::Kept);
    *fs.stuck.lock().unwrap() = names.to_vec();
    let report = moved.run(fs, plan.clone());
    let plan = plan_from_report(&plan, &report);
    old_enough(&moved.from("a"));
    let fs = MeanwhileFs::new(Numbers::Kept);
    let moments = Arc::clone(&fs.moments);
    let state = &moved.world.state;
    let report = run_job(Arc::new(fs), state, RESUME_JOB, JobKind::Move, plan, 1);
    moved.assert_only_left(&report, None, "re-run");
    let moments = moments.lock().unwrap();
    for name in names {
        // The source and its copy.
        let hash = format!("hash {name}");
        let read = moments.iter().filter(|m| **m == hash).count();
        assert_eq!(read, 2, "{name}: {moments:?}");
    }
}

/// Where files have no times, a comparison has to do, and does.
#[test]
fn a_move_from_a_drive_without_times_finishes() {
    for numbers in [Numbers::Kept, Numbers::Changing, Numbers::None] {
        for changed in [None, Some("a"), Some("b"), Some("single")] {
            let context = format!("{changed:?}, {numbers:?}");
            let moved = Move::of(&["a", "b"], Some("single"));
            let plan = moved.plan(&LocalFs, false);
            let mut fs = MeanwhileFs::new(numbers);
            fs.timeless = true;
            if let Some(name) = changed {
                let at = moved.from(name);
                let last = if name == "single" { name } else { "b" };
                fs = fs.then(&format!("made {last}"), move || change(&at, Change::Saved));
            }
            let report = moved.run(fs, plan);
            moved.assert_only_left(&report, changed, &context);
            if changed.is_some() {
                nothing_lost(&moved, &context);
            }
        }
    }
}

/// The copy was replaced by a symlink to the source, which is as long as the
/// source's path: read through it, the two are equal. (`LocalFs` does not read
/// through it in a job; another filesystem may.)
#[test]
fn a_rerun_takes_no_symlink_to_the_source_for_its_copy() {
    let moved = Move::of(&["a"], None);
    let source = moved.from("a");
    let content = vec![b'x'; source.to_str().unwrap().len()];
    write_file(&source, &content);
    let plan = moved.plan(&LocalFs, false);
    let fs = MeanwhileFs::new(Numbers::Kept);
    *fs.stuck.lock().unwrap() = vec!["a"];
    let report = moved.run(fs, plan.clone());
    assert_eq!(report.errors.len(), 1, "{report:?}");
    std::fs::remove_file(moved.to("a")).unwrap();
    std::os::unix::fs::symlink(&source, moved.to("a")).unwrap();
    let plan = plan_from_report(&plan, &report);
    let fs = Arc::new(MeanwhileFs::new(Numbers::Kept));
    let report = run_job(fs, &moved.world.state, RESUME_JOB, JobKind::Move, plan, 1);
    assert_eq!(std::fs::read(&source).unwrap(), content, "{report:?}");
    assert_eq!(report.errors.len(), 1, "{report:?}");
}

/// A symlink pointed at a name of the same length, or replaced by a file as
/// long as its text, before "Re-run failed".
#[test]
fn a_rerun_compares_symlinks_by_their_text() {
    for file in [false, true] {
        let mut moved = Move::of(&["a"], None);
        let link = moved.from("link");
        std::os::unix::fs::symlink("release-1", &link).unwrap();
        moved.sources.push(link.clone());
        let plan = moved.plan(&LocalFs, false);
        let fs = MeanwhileFs::new(Numbers::Kept);
        *fs.stuck.lock().unwrap() = vec!["link"];
        let report = moved.run(fs, plan.clone());
        std::fs::remove_file(&link).unwrap();
        if file {
            write_file(&link, b"9 letters");
        } else {
            std::os::unix::fs::symlink("release-2", &link).unwrap();
        }
        let plan = plan_from_report(&plan, &report);
        let fs = Arc::new(LocalFs);
        let report = run_job(fs, &moved.world.state, RESUME_JOB, JobKind::Move, plan, 1);
        assert_eq!(report.errors.len(), 1, "file {file}: {report:?}");
        assert!(link.symlink_metadata().is_ok(), "file {file}: {report:?}");
    }
}

/// Killed and resumed three times, and in one of the gaps a file is saved:
/// before a resume is decided, or after, before its job runs.
#[test]
fn a_save_between_any_two_resumes_is_never_lost() {
    const KILLS: usize = 3;
    for name in ["a", "b", "single"] {
        for gap in 0..2 * KILLS {
            let context = format!("{name} in gap {gap}");
            let moved = Move::of(&["a", "b"], Some("single"));
            let mut plan = moved.plan(&LocalFs, false);
            for kill in 0..KILLS {
                // Before the first removal that is still wanted.
                let removal = plan.steps.iter().position(|step| {
                    matches!(step, Step::Remove { target, .. } if *target != vp(&moved.from(name)))
                });
                let spec = ChildSpec {
                    kind: JobKind::Move,
                    plan,
                    backend: Backend::Local,
                    concurrency: 1,
                    job_id: JOB + kill as u64,
                    state_dir: moved.world.state.clone(),
                    linger: false,
                };
                let at = format!("step.before_effect@{}", removal.unwrap());
                crash_at(&moved.world, &spec, &at);
                if gap == 2 * kill {
                    change(&moved.from(name), Change::Saved);
                }
                let report = moved.world.scan(JOB + kill as u64).unwrap();
                let resume = block_on(duet_ops::prepare_resume(
                    &LocalFs,
                    &report,
                    crate::harness::no_journals(),
                ))
                .unwrap();
                if gap == 2 * kill + 1 {
                    change(&moved.from(name), Change::Saved);
                }
                plan = resume.plan;
            }
            let state = &moved.world.state;
            let report = run_job(Arc::new(LocalFs), state, 90, JobKind::Move, plan, 1);
            nothing_lost(&moved, &context);
            for source in &moved.sources {
                let kept = source.ends_with(name);
                assert_eq!(source.exists(), kept, "{context}: {report:?}");
            }
        }
    }
}

/// A resumed delete is no move, whose sources have copies to be compared with: it
/// leaves what is left, whether that has changed since or not.
#[test]
fn a_resumed_delete_deletes_nothing_whether_it_changed_or_not() {
    use duet_ops::RemoveMode;
    let moved = Move::of(&["a"], Some("single"));
    let remove = |name: &str| Step::Remove {
        target: vp(&moved.from(name)),
        mode: RemoveMode::File,
        depends_on: None,
    };
    let steps = vec![remove("a"), remove("single")];
    let kind = JobKind::Delete { permanent: true };
    let spec = ChildSpec {
        kind,
        plan: Plan::new(steps, PlanOptions::default()),
        backend: Backend::Local,
        concurrency: 1,
        job_id: JOB,
        state_dir: moved.world.state.clone(),
        linger: false,
    };
    crash_at(&moved.world, &spec, "step.before_effect@1");
    let report = moved.world.scan(JOB).unwrap();
    let resume = block_on(duet_ops::prepare_resume(
        &LocalFs,
        &report,
        crate::harness::no_journals(),
    ))
    .unwrap();
    let (gone, left) = match moved.from("a").exists() {
        true => ("single", "a"),
        false => ("a", "single"),
    };
    change(&moved.from(left), Change::Saved);
    let state = &moved.world.state;
    let report = run_job(Arc::new(LocalFs), state, RESUME_JOB, kind, resume.plan, 1);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    assert!(moved.from(left).exists() && !moved.from(gone).exists());
}

/// Killed at every point of a link that has become a copy.
#[test]
fn a_kill_while_a_link_is_being_copied_loses_nothing() {
    let points = [
        "step.before_effect",
        "copy.mid_write",
        "copy.before_publish",
        "step.after_effect",
    ];
    for point in points {
        for overwrite in [false, true] {
            let context = format!("{point}, overwrite {overwrite}");
            let moved = Move::of(&["a", "b"], None);
            let mut plan = moved.plan(&LocalFs, false);
            if overwrite {
                plan.options.default_conflict = duet_ops::ConflictPolicy::Overwrite;
            }
            // (Long enough to be written in parts.)
            let saved = vec![b'n'; 3 << 20];
            std::fs::remove_file(moved.from("b")).unwrap();
            write_file(&moved.from("b"), &saved);
            let is_link = |step: &Step| matches!(step, Step::Link { .. });
            let link = plan.steps.iter().position(is_link).unwrap();
            let spec = ChildSpec {
                kind: JobKind::Move,
                plan,
                backend: Backend::Buffered,
                concurrency: 1,
                job_id: JOB,
                state_dir: moved.world.state.clone(),
                linger: false,
            };
            crash_at(&moved.world, &spec, &format!("{point}@{link}"));
            assert!(moved.from("b").exists(), "{context}");
            let report = moved.world.scan(JOB).unwrap();
            let resumed = crate::harness::resume(&moved.world, Backend::Local, &report);
            let contents = moved.contents();
            for content in [OLD, &saved[..]] {
                assert!(contents.iter().any(|c| c == content), "{context}");
            }
            let left = std::fs::read_dir(moved.world.far()).unwrap();
            let partials = left.filter(|e| crate::model::is_partial(&e.as_ref().unwrap().path()));
            assert_eq!(partials.count(), 0, "{context}");
            // What stayed is in the report.
            let report = resumed.report.unwrap();
            let told = report.skipped.len() + report.errors.len();
            if moved.from("b").exists() {
                assert!(told > 0, "{context}: {report:?}");
            } else {
                assert_eq!(std::fs::read(moved.to("b")).unwrap(), saved, "{context}");
            }
        }
    }
}

/// The bytes of a link that has become a copy are in no total, but it is
/// shown as the current file, and how far it is.
#[test]
fn a_link_that_is_copied_does_not_count_more_than_everything() {
    use duet_ops::{ExecutionControl, JobEvent, JobId, Journal};
    let moved = Move::of(&["a", "b"], None);
    let plan = moved.plan(&LocalFs, false);
    let totals = plan.totals;
    write_file(&moved.from("b.new"), &vec![b'n'; 5 << 20]);
    std::fs::rename(moved.from("b.new"), moved.from("b")).unwrap();
    let journal = Journal::open(JobId(JOB), &moved.world.state).unwrap();
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let control = ExecutionControl::new();
    let samples = Arc::new(Mutex::new(Vec::new()));
    let taken = Arc::clone(&samples);
    // With all of `b` written, until the progress was told twice more.
    let fs = MeanwhileFs::new(Numbers::Kept).then("read b", move || {
        while seen.try_recv().is_ok() {}
        while taken.lock().unwrap().len() < 2 {
            if let Some(JobEvent::Progress { snapshot, .. }) = seen.blocking_recv() {
                taken.lock().unwrap().push(snapshot);
            }
        }
    });
    let job = duet_ops::execute(
        Arc::new(fs),
        JobId(JOB),
        JobKind::Move,
        plan,
        journal,
        1,
        events,
        control,
        None,
    );
    block_on(async { tokio::spawn(job).await.unwrap() });
    assert!(!moved.from("b").exists());
    let samples = samples.lock().unwrap();
    assert_eq!(samples.len(), 2);
    for sample in samples.iter() {
        assert_eq!(sample.bytes_done, totals.bytes, "{sample:?}");
        assert_eq!(sample.files_in_flight, 1, "{sample:?}");
        assert_eq!(sample.current_file_bytes_total, 5 << 20, "{sample:?}");
        assert_eq!(sample.current_file_bytes_done, 5 << 20, "{sample:?}");
    }
}

/// Killed between the copy and the link, and a name changed before the
/// resume, after it was decided what to resume, or not at all.
#[test]
fn a_move_killed_before_its_link_and_resumed_loses_no_content() {
    for changed in [None, Some("a"), Some("b")] {
        for decided in [false, true] {
            let context = format!("{changed:?}, decided {decided}");
            let moved = Move::of(&["a", "b"], None);
            let plan = moved.plan(&LocalFs, false);
            let is_link = |step: &Step| matches!(step, Step::Link { .. });
            let link = plan.steps.iter().position(is_link).unwrap();
            let spec = ChildSpec {
                kind: JobKind::Move,
                plan,
                backend: Backend::Local,
                concurrency: 1,
                job_id: JOB,
                state_dir: moved.world.state.clone(),
                linger: false,
            };
            crash_at(&moved.world, &spec, &format!("step.before_effect@{link}"));
            let save = || {
                if let Some(name) = changed {
                    change(&moved.from(name), Change::Saved);
                }
            };
            if !decided {
                save();
            }
            let report = moved.world.scan(JOB).unwrap();
            let resume = block_on(duet_ops::prepare_resume(
                &LocalFs,
                &report,
                crate::harness::no_journals(),
            ))
            .unwrap();
            if decided {
                save();
            }
            let fs = Arc::new(MeanwhileFs::new(Numbers::Kept));
            let state = &moved.world.state;
            let plan = resume.plan;
            let report = run_job(fs, state, RESUME_JOB, JobKind::Move, plan.clone(), 1);
            if changed.is_some() {
                nothing_lost(&moved, &context);
            }
            let told = report.errors.len() + report.skipped.len();
            match (changed, decided) {
                (None, _) => moved.assert_only_left(&report, None, &context),
                // The resume saw it: no link to what was copied from the name.
                (Some(_), false) => assert!(told > 0, "{context}: {report:?}"),
                // The comparison failed, and the removal waited for it.
                (Some("a"), true) => {
                    assert_eq!(report.errors.len(), 1, "{context}: {report:?}");
                    assert!(moved.from("a").exists() && !moved.from("b").exists());
                }
                (Some(_), true) => assert!(!moved.from("a").exists(), "{context}: {report:?}"),
            }
            // Nor does "Re-run failed" remove what the resume left.
            let left: Vec<_> = moved.sources.iter().map(|s| s.exists()).collect();
            let again = plan_from_report(&plan, &report);
            let fs = Arc::new(MeanwhileFs::new(Numbers::Kept));
            let report = run_job(fs, state, RESUME_JOB + 1, JobKind::Move, again, 1);
            if changed.is_some() {
                nothing_lost(&moved, &context);
            }
            let still: Vec<_> = moved.sources.iter().map(|s| s.exists()).collect();
            assert_eq!(still, left, "{context}: {report:?}");
        }
    }
}

/// How a program has a file open, without changing it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Use {
    Read,
    /// As a library or a running program is.
    MapToRead,
    Write,
    /// Mapped to be written to, and closed.
    MapToWrite,
}

struct InUse {
    _file: Option<std::fs::File>,
    map: Option<*mut libc::c_void>,
}

// SAFETY: the mapping belongs to the process, not to a thread.
unsafe impl Send for InUse {}

impl InUse {
    fn new(at: &Path, how: Use) -> InUse {
        use std::os::fd::AsRawFd as _;
        let write = matches!(how, Use::Write | Use::MapToWrite);
        let file = std::fs::File::options().read(true).write(write).open(at);
        let file = file.unwrap();
        let (prot, flags) = match how {
            Use::Read | Use::Write => {
                return InUse {
                    _file: Some(file),
                    map: None,
                };
            }
            Use::MapToRead => (libc::PROT_READ | libc::PROT_EXEC, libc::MAP_PRIVATE),
            Use::MapToWrite => (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED),
        };
        // SAFETY: a new mapping, wherever the kernel likes.
        let map = unsafe { libc::mmap(std::ptr::null_mut(), 8, prot, flags, file.as_raw_fd(), 0) };
        assert_ne!(map, libc::MAP_FAILED, "{}", std::io::Error::last_os_error());
        InUse {
            _file: None,
            map: Some(map),
        }
    }

    fn write(&self, content: &[u8; 8]) {
        let map = self.map.unwrap().cast::<[u8; 8]>();
        // SAFETY: the 8 bytes mapped above, for writing in `MapToWrite` only.
        unsafe { map.write_volatile(*content) };
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        if let Some(map) = self.map {
            // SAFETY: made in `new`, and used through `self` only.
            unsafe { libc::munmap(map, 8) };
        }
    }
}

fn new_content() -> &'static [u8; 8] {
    NEW.try_into().unwrap()
}

/// A program that has a source open for writing will write to it, and nothing
/// shows that yet. One that only reads is no reason to leave it.
#[test]
fn a_source_open_for_writing_stays_and_one_that_is_read_does_not() {
    for how in [Use::Read, Use::MapToRead, Use::Write, Use::MapToWrite] {
        for verify in [false, true] {
            for moment in ["before", "read single", "made single"] {
                let context = format!("{how:?} {moment}, verify {verify}");
                let moved = Move::of(&["a", "b"], Some("single"));
                let plan = moved.plan(&LocalFs, verify);
                let at = moved.from("single");
                old_enough(&at);
                let in_use = Arc::new(Mutex::new(None));
                let mut fs = MeanwhileFs::new(Numbers::Kept);
                if moment == "before" {
                    *in_use.lock().unwrap() = Some(InUse::new(&at, how));
                } else {
                    let in_use = Arc::clone(&in_use);
                    fs = fs.then(moment, move || {
                        *in_use.lock().unwrap() = Some(InUse::new(&at, how));
                    });
                }
                let moments = Arc::clone(&fs.moments);
                let report = moved.run(fs, plan);
                assert!(in_use.lock().unwrap().is_some(), "{context}");
                let writes = matches!(how, Use::Write | Use::MapToWrite);
                moved.assert_only_left(&report, writes.then_some("single"), &context);
                if writes {
                    let reason = &report.skipped[0].reason;
                    assert!(reason.contains("open for writing"), "{context}: {reason}");
                }
                // Neither is a reason to read it again.
                let moments = moments.lock().unwrap();
                let read = moments.iter().any(|m| m == "hash single");
                assert_eq!(read, verify, "{context}: {moments:?}");
            }
        }
    }
}

/// A write lease (Samba takes them) says that its holder can have changes yet
/// to be written.
#[test]
fn a_source_with_a_write_lease_on_it_stays() {
    use std::os::fd::AsRawFd as _;
    const F_SETSIG: libc::c_int = 10;
    let moved = Move::of(&["a", "b"], Some("single"));
    let plan = moved.plan(&LocalFs, false);
    let at = moved.from("single");
    old_enough(&at);
    let holder = Arc::new(Mutex::new(None));
    let told = Arc::clone(&holder);
    let fs = MeanwhileFs::new(Numbers::Kept).then("made single", move || {
        let options = std::fs::File::options().read(true).write(true).clone();
        let file = options.open(&at).unwrap();
        // SAFETY: an open descriptor and arguments that are numbers. (SIGURG:
        // the default ends the process when the lease is asked back.)
        let leased = unsafe {
            libc::fcntl(file.as_raw_fd(), F_SETSIG, libc::SIGURG) == 0
                && libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_WRLCK) == 0
        };
        *told.lock().unwrap() = Some((file, leased));
    });
    let report = moved.run(fs, plan);
    let (_file, leased) = holder.lock().unwrap().take().unwrap();
    if !leased {
        eprintln!("no leases here: not tested");
        return;
    }
    moved.assert_only_left(&report, Some("single"), "write lease");
    let reason = &report.skipped[0].reason;
    assert!(reason.contains("open for writing"), "{reason}");
}

/// Mapped and written to before the copy, written to again after it, which
/// gives the file no new time, and gone before the removal.
#[test]
fn a_write_through_an_older_mapping_is_not_lost() {
    for name in ["a", "b", "single"] {
        let moved = Move::of(&["a", "b"], Some("single"));
        let plan = moved.plan(&LocalFs, false);
        let at = moved.from(name);
        let in_use = InUse::new(&at, Use::MapToWrite);
        in_use.write(OLD.try_into().unwrap());
        set_mtime(&at, 1_000_000_000);
        old_enough(&at);
        let times = |at: &Path| {
            let meta = std::fs::metadata(at).unwrap();
            (meta.modified().unwrap(), meta.len())
        };
        let before = times(&at);
        let read = if name == "single" {
            "read single"
        } else {
            "read a"
        };
        let fs = MeanwhileFs::new(Numbers::Kept).then(read, move || {
            in_use.write(new_content());
            drop(in_use);
            assert_eq!(times(&at), before, "the trap");
        });
        let report = moved.run(fs, plan);
        nothing_lost_of(&moved, name, &report);
    }
}

/// The new content of `name` is under one of its two names, and if it was
/// left the report says so.
#[track_caller]
fn nothing_lost_of(moved: &Move, name: &str, report: &JobReport) {
    let left = moved.from(name).exists();
    let at = if left {
        moved.from(name)
    } else {
        moved.to(name)
    };
    assert_eq!(std::fs::read(at).unwrap(), NEW, "{name}: {report:?}");
    let told = report.skipped.len() + report.errors.len();
    assert!(told > 0 || !left, "{name}: {report:?}");
}

/// A program opens the source for writing between the last look and the
/// removal: it waits for a moment, gets the file, and the file stays.
#[test]
fn a_program_that_opens_the_source_before_its_removal_keeps_it() {
    for name in ["single", "b"] {
        let moved = Move::of(&["a", "b"], Some("single"));
        let plan = moved.plan(&LocalFs, false);
        for file in ["a", "single"] {
            old_enough(&moved.from(file));
        }
        let at = moved.from(name);
        let (writer, written) = std::sync::mpsc::channel();
        let held = format!("held {name}");
        // (First before it was copied; `b` is linked and not read.)
        let fs = MeanwhileFs::new(Numbers::Kept);
        let made = format!("made {name}");
        let fs = fs.then(&made, || {}).then(&held, move || {
            use std::io::Write as _;
            use std::os::unix::fs::MetadataExt as _;
            let ino = std::fs::metadata(&at).unwrap().ino();
            let program = std::thread::spawn(move || {
                let mut file = std::fs::File::options().write(true).open(&at).unwrap();
                file.write_all(NEW).unwrap();
            });
            // Until the kernel has it waiting, or lets it through where there
            // are no leases.
            let waits = |line: &str| {
                line.contains("LEASE") && line.contains("BREAKING") && {
                    line.contains(&format!(":{ino} "))
                }
            };
            while !program.is_finished()
                && !std::fs::read_to_string("/proc/locks")
                    .unwrap()
                    .lines()
                    .any(waits)
            {
                std::thread::yield_now();
            }
            writer.send(program).unwrap();
        });
        let report = moved.run(fs, plan);
        written.recv().unwrap().join().unwrap();
        assert!(moved.from(name).exists(), "{name}: {report:?}");
        nothing_lost_of(&moved, name, &report);
    }
}

/// Up to the removal itself nobody gets the source to write to it.
#[test]
fn writers_are_held_off_until_the_source_is_gone() {
    use std::os::unix::fs::OpenOptionsExt as _;
    let moved = Move::of(&["a"], Some("single"));
    let plan = moved.plan(&LocalFs, false);
    let at = moved.from("single");
    let answer = Arc::new(Mutex::new(None));
    let told = Arc::clone(&answer);
    let fs = MeanwhileFs::new(Numbers::Kept).then("removing single", move || {
        let mut options = std::fs::File::options();
        let opened = options.write(true).custom_flags(libc::O_NONBLOCK).open(&at);
        *told.lock().unwrap() = Some(opened.map(drop).map_err(|e| e.raw_os_error()));
    });
    let report = moved.run(fs, plan);
    moved.assert_only_left(&report, None, "held off");
    let answer = answer.lock().unwrap().take();
    assert_eq!(answer, Some(Err(Some(libc::EAGAIN))));
}

/// A file is open under each of its names.
#[test]
fn an_open_hard_link_keeps_all_names() {
    let moved = Move::of(&["a", "b"], Some("single"));
    let plan = moved.plan(&LocalFs, false);
    let in_use = InUse::new(&moved.from("b"), Use::Write);
    let report = moved.run(MeanwhileFs::new(Numbers::Kept), plan);
    drop(in_use);
    assert_eq!(report.skipped.len(), 2, "{report:?}");
    assert!(moved.from("a").exists() && moved.from("b").exists());
    assert!(!moved.from("single").exists());
}

/// "Re-run failed" and a resume leave it as well, and take it once it is
/// closed.
#[test]
fn a_rerun_and_a_resume_leave_an_open_source_until_it_is_closed() {
    for resumed in [false, true] {
        let moved = Move::of(&["a"], Some("single"));
        let plan = moved.plan(&LocalFs, false);
        let state = &moved.world.state;
        let mut plan = if resumed {
            let is_removal = |step: &Step| matches!(step, Step::Remove { .. });
            let removal = plan.steps.iter().position(is_removal).unwrap();
            let spec = ChildSpec {
                kind: JobKind::Move,
                plan,
                backend: Backend::Local,
                concurrency: 1,
                job_id: JOB,
                state_dir: state.clone(),
                linger: false,
            };
            let at = format!("step.before_effect@{removal}");
            crash_at(&moved.world, &spec, &at);
            let report = moved.world.scan(JOB).unwrap();
            block_on(duet_ops::prepare_resume(
                &LocalFs,
                &report,
                crate::harness::no_journals(),
            ))
            .unwrap()
            .plan
        } else {
            let fs = MeanwhileFs::new(Numbers::Kept);
            *fs.stuck.lock().unwrap() = vec!["a", "single"];
            let report = moved.run(fs, plan.clone());
            plan_from_report(&plan, &report)
        };
        let in_use = InUse::new(&moved.from("single"), Use::MapToWrite);
        let run = |plan: Plan, job| {
            let fs = Arc::new(MeanwhileFs::new(Numbers::Kept));
            run_job(fs, state, job, JobKind::Move, plan, 1)
        };
        let report = run(plan.clone(), RESUME_JOB);
        moved.assert_only_left_after(&report, "single", resumed);
        plan = plan_from_report(&plan, &report);
        drop(in_use);
        let report = run(plan, RESUME_JOB + 1);
        assert!(!moved.from("single").exists(), "{resumed}: {report:?}");
        assert!(report.errors.is_empty() && report.skipped.is_empty());
    }
}

/// A filesystem that cannot tell is asked once, not for every file, and
/// everything is moved as if there were no such question. A copy never asks.
#[test]
fn only_a_move_asks_and_only_where_it_is_answered() {
    let names: Vec<String> = (0..20).map(|i| format!("link{i:02}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let moved = Move::of(&names, Some("single"));
    let mut fs = MeanwhileFs::new(Numbers::Kept);
    fs.no_holds = true;
    let moments = Arc::clone(&fs.moments);
    let plan = moved.plan(&LocalFs, false);
    let report = moved.run(fs, plan);
    moved.assert_only_left(&report, None, "cannot tell");
    let asked = |moments: &Mutex<Vec<String>>| {
        let moments = moments.lock().unwrap();
        moments.iter().filter(|m| m.starts_with("held")).count()
    };
    assert_eq!(asked(&moments), 1);

    let copied = Move::of(&["a", "b"], None);
    let sources: Vec<VPath> = copied.sources.iter().map(|p| vp(p)).collect();
    let to = vp(copied.world.far());
    let options = PlanOptions::default();
    let cancel = CancelToken::new();
    let plan = block_on(plan_copy(&LocalFs, &sources, &to, options, &cancel)).unwrap();
    let fs = MeanwhileFs::new(Numbers::Kept);
    let moments = Arc::clone(&fs.moments);
    let state = &copied.world.state;
    run_job(Arc::new(fs), state, JOB, JobKind::Copy, plan, 1);
    assert_eq!(asked(&moments), 0);
}

/// The drive is pulled out right after the folder of a rename cut short was
/// listed: what was set aside there is not taken for gone. A discard names the
/// folder, and a resume keeps the job.
#[test]
fn a_file_set_aside_on_a_drive_that_goes_after_the_listing_is_not_forgotten() {
    use duet_ops::{JobRoot, RecoveryReport, ResumeError};
    let world = World::new();
    let (src, away) = (world.root.join("src"), world.root.join("away"));
    let aside = ".duet-partial-1f-a.renamed";
    write_file(&src.join(aside), b"saved");
    write_file(&world.root.join("dst/a"), b"moved");
    let step = Step::Rename {
        source: vp(&src.join("a")),
        dest: vp(&world.root.join("dst/a")),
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
    let report = RecoveryReport {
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
    let pulled = || {
        let (src, away) = (src.clone(), away.clone());
        MeanwhileFs::new(Numbers::Kept)
            .then("listed src", move || std::fs::rename(src, away).unwrap())
    };
    let no_journals = crate::harness::no_journals();
    let found = block_on(duet_ops::discard_orphaned_partials(
        &pulled(),
        &report,
        no_journals,
    ));
    let found = found.unwrap();
    assert_eq!((found.left, found.unseen), (vec![], vec![vp(&src)]));

    std::fs::rename(&away, &src).unwrap();
    let resumed = block_on(duet_ops::prepare_resume(&pulled(), &report, no_journals));
    assert!(
        matches!(&resumed, Err(ResumeError::Unseen { folder, .. }) if *folder == vp(&src)),
        "{resumed:?}"
    );
    assert_eq!(std::fs::read(away.join(aside)).unwrap(), b"saved");
}
