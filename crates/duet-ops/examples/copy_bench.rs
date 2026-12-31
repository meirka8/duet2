// SPDX-License-Identifier: MIT
//! Headless measurement harness for two acceptance criteria that had never
//! been recorded (review 2026-09-04, §1.3):
//!
//! - **T-5.1.4**: the copy strategy ladder (FICLONE → `copy_file_range` →
//!   buffered) must reach ≥ 95% of `cp` for a large file. `copy` runs one
//!   real job through the real planner and executor against a real
//!   `LocalFs`, exactly as the queue does, and prints wall time and
//!   throughput; the `cp` side is timed from the shell alongside it.
//! - **G3 audit item 7** (batched durability): `copy --durability <mode>`
//!   runs the same job under `none`, `batched` or `per_file`, and
//!   `--no-syncfs` takes the backend's whole-filesystem flush away so a
//!   batched window falls back to parallel per-file `fsync` -- the two
//!   ways of making a window durable, compared in the same window.
//! - **T-5.1.2**: journal write overhead ≤ 3% of copy time. `journal`
//!   appends N `Intent`/`Completion` pairs (each `append` fsyncs, as in
//!   production) and prints the per-record cost, which divided by the
//!   per-file copy time of any real corpus gives the overhead.
//!
//! Usage:
//!   cargo run -p duet-ops --release --example copy_bench -- copy <src-file-or-dir> <dest-dir> [--verify] [--durability none|batched|per_file] [--no-syncfs] [--concurrency N]
//!     (COPY_BENCH_STATE_DIR=<dir> puts the job's journal where production would, e.g. under $HOME;
//!      COPY_BENCH_OVERWRITE=1 copies with "overwrite all", for a copy over an existing tree;
//!      COPY_BENCH_UNGUARDED=1 runs without the symlink-swap guard, for its cost)
//!     (`move` instead of `copy` moves: the source, on another filesystem, is gone afterwards)
//!   cargo run -p duet-ops --release --example copy_bench -- journal <state-dir> <records>
//!
//! Results are recorded in `docs/perf-baseline.md`.

use std::path::Path;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use async_trait::async_trait;
use duet_ops::{
    CancelToken, Durability, ExecutionControl, JobEvent, JobId, JobKind, Journal, JournalRecord,
    Plan, PlanOptions, Step, StepOutcome, execute, plan_copy, plan_move,
};
use duet_types::{Caps, MetaPatch, Metadata, Result, Timestamp, UnixPathBuf, VPath};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    LocalFs, Mode, RemoveKind, RenameFlags, SyncFsOutcome, VolumeStats, WriteOpts,
};
use futures_util::stream::BoxStream;

fn vpath(p: &Path) -> VPath {
    VPath::local(UnixPathBuf::new(p.to_str().expect("utf-8 path")).expect("valid unix path"))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some(operation @ ("copy" | "move")) if args.len() >= 4 => {
            let flag_value = |name: &str| {
                args.iter()
                    .position(|a| a == name)
                    .and_then(|i| args.get(i + 1))
                    .cloned()
            };
            let settings = CopySettings {
                moves: operation == "move",
                verify: args.iter().any(|a| a == "--verify"),
                durability: flag_value("--durability")
                    .map(|v| v.parse().expect("--durability none|batched|per_file"))
                    .unwrap_or_default(),
                no_syncfs: args.iter().any(|a| a == "--no-syncfs"),
                concurrency: flag_value("--concurrency")
                    .map(|v| v.parse().expect("--concurrency N"))
                    .unwrap_or(4),
            };
            copy(Path::new(&args[2]), Path::new(&args[3]), settings);
        }
        Some("journal") if args.len() == 4 => {
            let n: u32 = args[3].parse().expect("record count");
            journal(Path::new(&args[2]), n);
        }
        _ => {
            eprintln!(
                "usage:\n  copy_bench copy|move <src-file> <dest-dir> [--verify] [--durability none|batched|per_file] [--no-syncfs] [--concurrency N]\n  copy_bench journal <state-dir> <records>"
            );
            std::process::exit(2);
        }
    }
}

struct CopySettings {
    moves: bool,
    verify: bool,
    durability: Durability,
    no_syncfs: bool,
    concurrency: usize,
}

fn copy(src: &Path, dest_dir: &Path, settings: CopySettings) {
    let CopySettings {
        moves,
        verify,
        durability,
        no_syncfs,
        concurrency,
    } = settings;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async move {
        let fs: Arc<dyn FileSystem> = if no_syncfs {
            Arc::new(NoSyncFs)
        } else {
            Arc::new(LocalFs)
        };
        let size = tree_bytes(src);
        // Where the job's crash-safety journal lives matters as much as
        // where the files go: production uses `$XDG_STATE_HOME/duet`
        // (typically the home filesystem), and every journal record is
        // fsync'd there. `COPY_BENCH_STATE_DIR` puts the journal where a
        // real install would; the default (`$TMPDIR`, usually tmpfs)
        // measures the copy path with the journal's fsyncs made free.
        let state_root = std::env::var_os("COPY_BENCH_STATE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let state_dir = state_root.join(format!("duet-copy-bench-{}", std::process::id()));
        std::fs::create_dir_all(&state_dir).expect("state dir");

        let plan_start = Instant::now();
        #[allow(clippy::needless_update)]
        let options = PlanOptions {
                verify,
                durability,
                // `COPY_BENCH_OVERWRITE=1`: copy over an existing tree with
                // "overwrite all" (every file then takes the replace path).
                default_conflict: if std::env::var_os("COPY_BENCH_OVERWRITE").is_some() {
                    duet_ops::ConflictPolicy::Overwrite
                } else {
                    PlanOptions::default().default_conflict
                },
                // Kept although every field is listed today, so that a new
                // field does not break this harness.
                ..PlanOptions::default()
            };
        let (sources, dest, cancel) = ([vpath(src)], vpath(dest_dir), CancelToken::new());
        let plan = if moves {
            plan_move(fs.as_ref(), &sources, &dest, options, &cancel).await
        } else {
            plan_copy(fs.as_ref(), &sources, &dest, options, &cancel).await
        }
        .expect("the plan");
        // `COPY_BENCH_UNGUARDED=1`: run without the symlink-swap guard (no
        // roots: every path by its full path, as before the guard), for the
        // guard's cost. `--no-syncfs` runs unguarded either way (`NoSyncFs`
        // has no confined view).
        let mut plan = plan;
        if std::env::var_os("COPY_BENCH_UNGUARDED").is_some() {
            plan.roots.clear();
        }
        let plan_elapsed = plan_start.elapsed();

        let journal = Journal::open(JobId(1), &state_dir).expect("journal");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<JobEvent>();
        let drain = tokio::spawn(async move {
            let mut samples = 0u32;
            while let Some(event) = rx.recv().await {
                if matches!(event, JobEvent::Progress { .. }) {
                    samples += 1;
                }
                if matches!(event, JobEvent::Finished { .. }) {
                    break;
                }
            }
            samples
        });

        let start = Instant::now();
        let report = execute(
            fs,
            JobId(1),
            if moves { JobKind::Move } else { JobKind::Copy },
            plan,
            journal,
            concurrency,
            tx,
            ExecutionControl::new(),
            None,
        )
        .await;
        let elapsed = start.elapsed();
        let samples = drain.await.unwrap_or(0);

        let secs = elapsed.as_secs_f64();
        println!(
            "copy_bench {}: {} bytes in {:.3}s = {:.1} MB/s (plan {:.1}ms, {} progress samples, verify={}, durability={}{}, concurrency={}, files={}, errors={}, skipped={})",
            if moves { "move" } else { "copy" },
            size,
            secs,
            size as f64 / secs / 1e6,
            plan_elapsed.as_secs_f64() * 1e3,
            samples,
            verify,
            durability.as_setting(),
            if no_syncfs { " (no syncfs)" } else { "" },
            concurrency,
            report.files_completed,
            report.errors.len(),
            report.skipped.len()
        );
        for e in &report.errors {
            println!("  error: {} {:?}", e.message, e.path);
        }
        if let Ok(journal_text) = std::fs::read_to_string(state_dir.join("jobs").join("1.journal")) {
            println!(
                "  journal: {} records, {} bytes",
                journal_text.lines().count(),
                journal_text.len()
            );
        }
        let _ = std::fs::remove_dir_all(&state_dir);
    });
}

fn journal(state_dir: &Path, n: u32) {
    std::fs::create_dir_all(state_dir).expect("state dir");
    let mut journal = Journal::open(JobId(7), state_dir).expect("journal");
    let dest = vpath(Path::new(
        "/tmp/duet-copy-bench/some/reasonably/long/destination/path/file.bin",
    ));
    journal
        .append(&JournalRecord::JobStarted {
            job_id: JobId(7),
            started_at: Timestamp::from(SystemTime::now()),
            plan: Plan::new(Vec::new(), PlanOptions::default()),
            kind: JobKind::Copy,
        })
        .expect("append");
    let start = Instant::now();
    for i in 0..n {
        journal
            .append(&JournalRecord::Intent {
                step_index: i,
                step: Step::CreateDir {
                    dest: dest.clone(),
                    mode: None,
                },
                partial_name: Some(format!(".duet-partial-{i:016x}-file.bin")),
            })
            .expect("append intent");
        journal
            .append(&JournalRecord::Completion {
                step_index: i,
                not_tried: false,
                outcome: StepOutcome::Succeeded,
                made: None,
            })
            .expect("append completion");
    }
    let elapsed = start.elapsed();
    let records = u64::from(n) * 2;
    println!(
        "copy_bench journal: {} records (each fsync'd) in {:.3}s = {:.1} µs/record, {:.1} µs per Intent+Completion pair",
        records,
        elapsed.as_secs_f64(),
        elapsed.as_secs_f64() * 1e6 / records as f64,
        elapsed.as_secs_f64() * 1e6 / f64::from(n)
    );
}

/// Total size of the regular files under `path` (or of `path` itself).
fn tree_bytes(path: &Path) -> u64 {
    let meta = std::fs::symlink_metadata(path).expect("stat src");
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path)
        .expect("read src dir")
        .map(|entry| tree_bytes(&entry.expect("dir entry").path()))
        .sum()
}

/// `LocalFs` without a whole-filesystem flush: a batched window then
/// makes each file and each directory entry durable with its own `fsync`,
/// up to 64 at a time -- the alternative to `syncfs` being measured.
struct NoSyncFs;

#[async_trait]
impl FileSystem for NoSyncFs {
    fn scheme(&self) -> &'static str {
        LocalFs.scheme()
    }
    fn caps(&self) -> Caps {
        LocalFs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        LocalFs.read_dir(p, opts)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        LocalFs.stat(p, follow).await
    }
    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        LocalFs.open_read(p).await
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        LocalFs.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
        LocalFs.create_dir(p, mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
        LocalFs.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
        LocalFs.rename(from, to, flags).await
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
        LocalFs.link(source, dest).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
        LocalFs.symlink(target, link_path).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        LocalFs.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        LocalFs.watch(p)
    }
    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        LocalFs.server_side_copy(from, to, on_progress).await
    }
    async fn sync(&self, p: &VPath) -> Result<()> {
        LocalFs.sync(p).await
    }
    async fn sync_fs(&self, _p: &VPath) -> Result<SyncFsOutcome> {
        Ok(SyncFsOutcome::Unsupported)
    }
    async fn entry_is_only_a_name(&self, dir: &VPath) -> bool {
        LocalFs.entry_is_only_a_name(dir).await
    }
    // Forwarded, or every device-guard probe would pay a full `stat`.
    async fn device_of(&self, p: &VPath) -> Result<duet_vfs::DeviceIdentity> {
        LocalFs.device_of(p).await
    }
    async fn entry_identity(&self, p: &VPath) -> Result<duet_vfs::EntryIdentity> {
        LocalFs.entry_identity(p).await
    }
    async fn numbers_are_lent(&self, p: &VPath) -> bool {
        LocalFs.numbers_are_lent(p).await
    }
    async fn is_in_memory(&self, p: &VPath) -> bool {
        LocalFs.is_in_memory(p).await
    }
    async fn file_identity(&self, p: &VPath) -> Result<Option<duet_vfs::FileIdentity>> {
        LocalFs.file_identity(p).await
    }
    async fn exchange_replace_supported(&self, p: &VPath) -> bool {
        LocalFs.exchange_replace_supported(p).await
    }
    async fn journal_is_certain(&self, p: &VPath) -> bool {
        LocalFs.journal_is_certain(p).await
    }
}
