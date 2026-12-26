// SPDX-License-Identifier: MIT
//! Times one job that copies everything out of an archive (T-6.1.10), planned
//! and run as the queue does it:
//!
//! ```text
//! cargo run --release -p duet-archive --example extract_bench -- <archive> <scheme> <empty folder> [none|batched|per_file]
//! ```
//!
//! `COPY_BENCH_STATE_DIR` is where the job's journal goes, as for `duet-ops`'
//! `copy_bench` (which has the copies from disk to disk). Results are recorded
//! in `docs/perf-baseline.md`.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use duet_archive::{ArchiveLimits, register_builtin};
use duet_ops::{
    CancelToken, ExecutionControl, JobId, JobKind, Journal, PlanOptions, execute, plan_copy,
};
use duet_types::{MountId, Scheme, UnixPathBuf, VPath};
use duet_vfs::mount::{MountLease, MountOptions};
use duet_vfs::{FileSystem, ListOpts, LocalFs, MountTable, MountTableConfig, Vfs};
use futures_util::StreamExt;

fn local(p: &Path) -> VPath {
    let p = p.canonicalize().expect("it exists");
    VPath::local(UnixPathBuf::new(p.to_str().expect("utf-8")).expect("absolute"))
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, archive, scheme, dest, how @ ..] = &args[..] else {
        eprintln!("usage: extract_bench <archive> <scheme> <empty folder> [durability]");
        std::process::exit(2);
    };
    let state = std::env::var_os("COPY_BENCH_STATE_DIR")
        .map_or_else(std::env::temp_dir, Into::into)
        .join(format!("duet-extract-bench-{}", std::process::id()));
    std::fs::create_dir_all(&state).expect("state dir");
    let table = MountTable::new(MountTableConfig::default());
    let disk = Arc::new(LocalFs);
    table.register_root(MountId::local(), disk);
    register_builtin(&table, ArchiveLimits::DEFAULT).expect("the formats");
    let mount = MountId::Nested {
        scheme: Scheme::new(scheme).expect("a scheme"),
        parent: Arc::new(local(Path::new(archive))),
    };
    let root = VPath::new(mount, UnixPathBuf::root());

    let vfs = Vfs::new(table);
    let options = MountOptions::default();
    let pinned = vfs.pin([root.mount()], "bench", options).await;
    let pinned = pinned.expect("the archive");
    let mut sources = Vec::new();
    let mut chunks = pinned.read_dir(&root, ListOpts::default());
    while let Some(chunk) = chunks.next().await {
        for entry in chunk.expect("the list") {
            sources.push(root.join(&entry.name).expect("a name"));
        }
    }
    drop(chunks);

    let began = Instant::now();
    let (dest, cancel) = (local(Path::new(dest)), CancelToken::new());
    let options = PlanOptions {
        durability: how
            .first()
            .map(|how| how.parse().expect("none, batched or per_file"))
            .unwrap_or_default(),
        ..PlanOptions::default()
    };
    let plan = plan_copy(&pinned, &sources, &dest, options, &cancel);
    let plan = plan.await.expect("the plan");
    let plan = plan.with_containers(pinned.pins().iter().filter_map(MountLease::container));
    let planned = began.elapsed();
    let (events, _told) = tokio::sync::mpsc::unbounded_channel();
    let began = Instant::now();
    let report = execute(
        Arc::new(pinned),
        JobId(1),
        JobKind::Copy,
        plan,
        Journal::create(JobId(1), &state).expect("the journal"),
        4,
        events,
        ExecutionControl::new(),
        None,
    )
    .await;
    println!(
        "{scheme}: {:.3}s (plan {:.3}s), files={}, errors={}",
        began.elapsed().as_secs_f64(),
        planned.as_secs_f64(),
        report.files_completed,
        report.errors.len()
    );
    let _ = std::fs::remove_dir_all(&state);
}
