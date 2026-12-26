# Performance baselines and the CI regression gate (T-3.3.4 / T-3.3.5)

## What's here

- `benches/` — a standalone `duet-bench` crate (criterion harness) with:
  - `src/corpus.rs` — a deterministic, seeded synthetic-directory-tree generator (10/1k/100k/1M entry scales; unicode names, sparse files, hardlink farms, broken symlinks, deep nesting). Same seed always produces byte-identical corpus structure.
  - `benches/entry_store.rs` — in-memory benchmarks of `duet-index::EntryStore` (population, name lookup) across all four scales.
  - `benches/local_listing.rs` — on-disk directory listing benchmarks. Currently measures `std::fs::read_dir` as a reference floor; **swap in `duet_vfs::LocalFs::read_dir` once a caller here is set up to drive its async trait** (see that file's doc comment — `LocalFs` itself landed in T-3.1.x, this bench just hasn't been updated to use it yet). 1M-scale listing is gated behind `DUET_BENCH_1M=1` (real disk I/O, slow) and not run in CI.
  - `src/bin/bench_gate.rs` — T-3.3.5's regression gate. Compares the benchmark run that was just performed against a named baseline by reading criterion's own `estimates.json` files directly (not criterion's built-in `--baseline` diff feature — see below for why), and exits non-zero if any benchmark's mean regressed more than a threshold (default 10%).
- `benches/baselines/main/` — the **committed** baseline: just the small `estimates.json` file per benchmark (not criterion's much larger raw `sample.json`/plot data), copied out of `target/criterion/*/main/` after a `--save-baseline main` run. This is what CI restores before running benchmarks, so a regression introduced in the very commit being tested is actually caught — a baseline regenerated fresh every CI run could never do that.

## Recording or updating the baseline

When a deliberate, accepted performance change lands (a real optimization, or an accepted regression with a documented reason), regenerate the committed baseline:

```sh
cargo bench -p duet-bench --bench entry_store --bench local_listing -- --save-baseline main
rm -rf benches/baselines/main
mkdir -p benches/baselines/main
( cd target/criterion && find . -path '*/main/estimates.json' -exec bash -c \
    'mkdir -p "../../benches/baselines/main/$(dirname "$1")" && cp "$1" "../../benches/baselines/main/$1"' _ {} \; )
git add benches/baselines/main
```

## Running the gate locally

```sh
# Restore the committed baseline into criterion's expected location:
mkdir -p target/criterion && cp -r benches/baselines/main/* target/criterion/
# Run the benchmarks (writes fresh results to target/criterion/*/new/):
cargo bench -p duet-bench --bench entry_store --bench local_listing
# Check for regressions:
cargo run -p duet-bench --bin bench_gate --release -- --baseline main --threshold 10
```

## Why `bench_gate` doesn't use `cargo bench -- --baseline main`

Criterion's own `--baseline <name>` flag prints a nice inline "Performance has improved/regressed" summary, but it reads *both* `estimates.json` and the much larger `sample.json` (raw per-iteration timings) from the baseline directory. Committing `sample.json` for every benchmark would bloat the repo for no real benefit — `bench_gate` only needs the summary statistics (`estimates.json`'s `mean.point_estimate`), which it reads directly and compares itself. So CI runs a plain `cargo bench` (which always writes fresh results to `new/` regardless of any `--baseline` flag) and lets `bench_gate` do the actual comparison.

## Verified: the gate actually catches a regression

As part of landing T-3.3.5, a deliberate ~20-45% regression (an unnecessary 64-byte heap allocation added to `EntryStore::push`'s hot path) was introduced, benchmarked, and confirmed to make `bench_gate` exit non-zero and correctly name the four regressed benchmarks (`entry_store_population/{10,1k,100k,1M}`, +13.7% to +47.2%) — then reverted. This was a real, executed test, not just a design description.

## Measured 2026-09-06: the acceptance criteria that had never been recorded

`documentation/review-2026-09-04.md` §1.3 listed five performance ACs the
WBS had marked done without a number. This section records them. Harness:
`crates/duet-ops/examples/copy_bench.rs` (a real job through the real
planner and executor against a real `LocalFs`, exactly as the queue runs
it) plus `cp` timed from the shell alongside it. Machine: 24 cores, 62 GiB
RAM; `/tmp` tmpfs; `/home` btrfs on NVMe under LUKS; `storage_2` ext4 on
a rotational SATA disk (ST4000DM004). Release builds; each number is the
better of two runs unless stated.

### T-5.1.4 — copy ladder vs `cp` (4 GiB single file): **met**

| Filesystem | `cp` | duet | duet / `cp` | Notes |
|---|---|---|---|---|
| tmpfs | 2.00 s | 2.03 s (2.1 GB/s) | 99% | `copy_file_range` path; memcpy-bound on both sides |
| btrfs (NVMe, LUKS) | `--reflink=never` 5.4 s + 15–19 s writeback; `--reflink=always` 6 ms | **4 ms** | n/a (reflink) | FICLONE taken automatically; `filefrag -v` shows duet's copy sharing the source's physical extent (`59258024..`), identical to `cp --reflink=always`; content verified with `cmp` |
| ext4 (rotational HDD) | 31 s / 60 s (`cp && sync`, two runs) | 27 s / 38 s (114–158 MB/s) | ≈ parity | both bound by the disk's writeback; run-to-run variance on this disk is ±50%, so treat as "no measurable difference" |

Also observed: duet's copy of the 4 GiB file on the HDD left only 1.75 GiB of the *source* in page cache afterwards (against 4 GiB for `cp`), consistent with the ladder's `fadvise` hints doing their job; a second run was fully cached. Not measured rigorously (no `vmtouch` on this machine; `fincore` used).

### T-5.1.2 — journal write overhead ≤ 3% of copy time: **met for large files, badly missed for small ones**

Per-record cost of `Journal::append` (each call fsyncs, as in production; `copy_bench journal`):

| Journal location | µs per record | per Intent+Completion pair |
|---|---|---|
| tmpfs | 1.3 | 2.6 |
| btrfs (NVMe, LUKS) — where `~/.local/state/duet` lives on this machine | 1 513 | 3 025 |
| ext4 (rotational HDD) | 106 568 | 213 136 |

For a 4 GiB file (two records, ~3 ms on btrfs against a 2–30 s copy) the overhead is < 0.2%: met. For many small files it is the whole cost. A corpus of 10 000 × 4 KiB files, journal placed where production places it (`COPY_BENCH_STATE_DIR=$HOME/...`):

| Destination | `cp -r` (+ `sync`) | duet, journal on tmpfs | duet, journal on `$HOME` (production) |
|---|---|---|---|
| tmpfs | 0.14 s (+0.00) | 0.70 s | **178 s** |
| btrfs (NVMe) | 0.45 s (+0.17) | 1.37 s | **211 s** |

The job writes **40 006 journal records for 10 000 files** (four per file: intent and completion for the copy step and again for the deferred `SetMeta` step; 11 MB of JSON), and every record is written and fsync'd on its own by one serial journal thread whose reply the executor awaits before the next side effect. On the home filesystem that is ~4.5 ms per record, so the executor is capped at roughly 55 files/s regardless of what the copy itself costs; on a rotational home disk it would be ~2 files/s (extrapolated, not run). Even with the fsyncs made free (journal on tmpfs), the per-file pipeline is 3–5× `cp -r` (~70 µs/file of channel round-trips, temp-file + rename, and `SetMeta`).

This was the most important performance finding to date and was not a tuning problem: fsync-per-record was the design.

**Fixed the same day** (`docs/crash-safety.md`, "Batching"): the journal thread group-commits (one `write` + one `fsync` per batch), redo-safe steps (`CreateDir`, `CopyFile`, `Reflink`, `SetMeta`, `Verify`) have their intents journaled 64 at a time ahead of execution and their completions queued without waiting, and everything else keeps the strict protocol. Same corpus, same machine, same 40 006 records:

| Destination | `cp -r` (+ `sync`) | duet, journal on tmpfs | duet, journal on `$HOME` (production) |
|---|---|---|---|
| tmpfs | 0.14 s (+0.05) | 0.30 s (was 0.70) | **0.82–0.93 s (was 178 s)** |
| btrfs (NVMe) | 0.42 s (+0.08) | 0.91–1.12 s (was 1.37) | **1.56–2.43 s (was 211 s)** |

That is a 100–200× improvement where it mattered, and it puts the whole per-file pipeline at 3–6× `cp -r` with the journal fully durable, against `cp -r`'s no-durability-at-all. The large-file path is unchanged (4 GiB on tmpfs: 1.75 s, `cp` 1.90 s; six journal records). Remaining per-file cost is now the temp-file + rename write path and the four records per file; folding `SetMeta` into its copy step's records would halve the latter and is the next step if small-file throughput is ever the bottleneck again.

### T-5.1.1 — planning 100k files ≤ 2 s: **met**

`plans_100k_files_within_two_seconds_with_accurate_totals` (release, tmpfs corpus): the whole test, corpus creation included, completes in **1.44 s**, so the planning walk it asserts on is comfortably under the 2 s budget. In a debug build the same test is a known contention flake (it is isolated in `.config/nextest.toml` for that reason), which is a property of debug-build speed under a full-parallel test run, not of the planner.

### Sorting (T-3.2.2, FR-NAV-06), 2026-12-17: **400 ms budget missed for 1M names on the realistic corpus**

`benches/benches/sort.rs` (criterion, added for G3 audit item 5) times one `DirectoryModel::set_sort_options` -- collation-key generation on the Rayon pool, the comparison sort with its name tie-break, and the filtered order -- over the seeded `corpus::plan` listings (unicode words, hex names, hardlink groups, directories), starting each iteration from a different sort. Release build, 24 cores, load average 12 to 17 from other work. Baseline committed under `benches/baselines/main/sort_*`; CI does not run this bench yet (its workflow lists `entry_store` and `local_listing` only).

| Case | 100k | 1M |
|---|---|---|
| name, natural (default) | 36.6 ms | 620–760 ms |
| name, plain digits | 35.1 ms | 620 ms |
| name, uppercase first | 36.9 ms | 617 ms |
| size, descending | 24.1 ms | 362 ms |

- **Name sort of 1M entries takes 0.6–0.75 s, over T-3.2.2's 400 ms.** The unit test `one_million_entry_sort_completes_within_budget` (59–69 ms here) passes because its names are ASCII `file_0000000.txt` pushed already in order; the corpus names are longer, partly non-ASCII and shuffled, and collation-key generation dominates. The collator configuration is main's (tertiary strength, root locale), so this is not new with FR-NAV-06; it was not measured on a realistic corpus before. T-3.2.2's AC needs re-measuring on this bench before it is called met.
- **The name tie-break FR-NAV-06 added** (entries equal on the column are ordered by raw name bytes, so the order never depends on the listing order) cost the size sort most: 1.06 s with a plain arena lookup per tie, 160 ms with no tie-break, 362 ms with the first 8 name bytes carried inline in the size/date/kind key (what shipped). Name-sort ties are rare, so name sorts are unaffected.
- **All of it runs on the UI thread.** A header click, a sort key (Ctrl+F3..F7) or a settings change re-sorts synchronously in `FileTableDelegate::apply_sort`, so a 1M-entry directory freezes the window for roughly the time above; 100k entries take under ~40 ms (about five frames at 120 Hz). Moving the re-sort to the core runtime, as the listing already is, is the fix; not done here. A settings change re-sorts only the visible tab of each panel, hidden tabs when shown.
- `sort::tests::one_million_entry_sort_completes_within_budget`, before and after the change: 65–80 ms on `main`, 59–69 ms on the branch (several earlier runs read 210–330 ms during a load spike and are discarded).

### T-4.2.1 / NFR-05 — 1M-row table at 120 Hz, zero allocations per frame: **allocations not met; 120 Hz not measurable headlessly**

`cargo run -p duet-ui --release --example bench_file_table` opens a real GPUI window and samples frame times from the compositor's frame callbacks. Run from a headless shell the window receives no frames and the benchmark parks forever (18 minutes at 2% CPU in `epoll_wait` on 2026-09-06); it needs to be run from a desktop session with the window visible, which the author must do. What it printed before parking: 1 000 000 synthetic rows generated, pushed into `EntryStore` and sorted in **754 ms**, ~**66 MB** (NFR-06's ≤ 120 MB for 1M entries holds for the model); GPUI framework baseline RSS 248 MB before any data.

**Measured 2026-12-25,** before and after rows cut their names themselves (`duet_widgets::cut`), on Xvfb with software rendering, where the window does get frames. The benchmark now reports the CPU time of the UI thread, which leaves out the drawing; `DUET_BENCH_LONG_NAMES=1` makes every name wider than its column, `DUET_BENCH_WIDTH` sets the window's width. 420 px a frame, so about 13 new rows each time; two runs each, alternating, gpui without `test-support`, on a busy 24-thread machine (compare the columns, not other days):

| Names, window | CPU per draw, before | after | Allocations per draw, before | after |
| --- | --- | --- | --- | --- |
| short, 1000 px | 4.76–4.88 ms | 4.86–4.95 ms | 7 261 | 7 661 |
| long, 1000 px | 11.5–11.7 ms | 5.7–5.8 ms | 14 895 | 8 763 |
| long, 480 px | 10.8–11.0 ms | 5.6 ms | 14 895 | 8 763 |

So the "zero allocations per frame" of the AC is not met, and was not before. Where the allocations are made was not measured; gpui builds the elements of all visible rows anew for every draw.

### T-5.2.2 — progress redraw ≤ 0.5 ms/frame: **not measured**

No harness exists for it; it needs the same visible-window setup as the row benchmark. Left open.

Partial figure, 2026-12-17 (`feature/G3-current-file-progress`): the per-row text work of a live job row (`progress_line` plus the new `current_file_line` and the bar fractions), timed in a throwaway release-build loop of 200 000 rows, costs **1.0 µs per row**, about 0.2% of the budget per live job. GPUI layout and paint of the row (three lines of text, two 6 px framed bars) are not in that figure and remain unmeasured. Measured before the review revision, which added a second `String` per row (name and figures are separate elements) and the name's sanitising and elision: still a few hundred characters of work per row. The same revision made `QueueManager::snapshot` share each job's plan (`Job::plan` is an `Arc`) instead of copying every step on every render.

## Measured 2026-12-17: batched durability (G3 audit item 7)

A plain copy is now made durable before it is reported done (`PlanOptions::durability`, default `Batched`; `docs/crash-safety.md`, "Power loss"). Harness: `copy_bench copy <src> <dest> --durability none|batched|per_file [--no-syncfs] [--concurrency N]`, release build, journal under `$HOME` as in production (`COPY_BENCH_STATE_DIR`), source on tmpfs. `--no-syncfs` takes `LocalFs`'s whole-filesystem flush away, so every window uses the window-scoped flush (writeback started, `fdatasync` per file, one `fsync` per distinct directory). "+ one `syncfs`" is a `sync -f` on the destination right after the unsynced copy. Same machine as above, measured after the review fixes (per-file check after `syncfs`, budgeted `syncfs`, busy-disk skip), at load average 2-17; modes interleaved run by run.

**10 000 files of 4 KiB (seconds, median [range]):**

| Destination | `none` | + one `syncfs` | target (x 1.2) | `batched` | `--no-syncfs` |
|---|---|---|---|---|---|
| btrfs on NVMe (LUKS), concurrency 4, 5 runs | 5.4 [4.6-7.1] | 0.06-0.53 | 6.6 | **5.2 [4.8-6.6]** | 6.0 [5.0-8.5] |
| ext4 on a rotating disk, concurrency 1, 5 runs | 6.4 [5.9-6.9] | 1.4-2.0 | 9.7 | **8.2 [7.2-10.0]** | 40.4 [40.1-43.7] |

- **Target met on both**, the rotating disk only after the window limits were raised from the planned 256 files / 100 ms to 4096 files / 400 ms (with the planned limits: 8.8-10.8 s, over the target), and the per-file checks run 64 at a time (with 16: 9.3-10.8 s). On NVMe neither change was measurable (12 earlier runs across the limit variants: `batched` 5.6 median against `none` 4.9).
- **`syncfs` wins**: by about 15% on NVMe, 5x on the rotating disk, where the window-scoped flush pays a disk cache flush and a journal commit per file. One `fsync` per file inline (`per_file`, what a cross-device move does) took 1164 s for the same corpus on the same disk in the G3 report.
- Before group commit the windows were cut at 256 requests (content and entries alike): 80 flushes for the job on NVMe and 8.4-10.7 s.

**A busy disk: 3 GB of another program's unflushed data on the destination filesystem** (`dd` from `/dev/urandom` without `sync`, rewritten before each run; seconds):

| Destination | one `sync -f` alone | `none` | `batched` | `--no-syncfs` |
|---|---|---|---|---|
| btrfs on NVMe | 16.8 | 15.8 | 25.1 | 25.9 |
| ext4, rotating disk | 25.9 | 5.6 | 11.9 | 16.2 |

`batched` saw more unflushed data than max(8 x its window, 256 MiB) and skipped `syncfs`, flushing only its own files; a single `syncfs` would have cost 17-26 s for that window alone, every window. Before the review fixes the same situation, on a disk other build jobs kept 5-7.5 GB dirty, held a 100-file copy in its first `syncfs` for 43 minutes. A `syncfs` that is started and overruns its budget (max(2 s, the window's bytes at 50 MB/s)) is now left running and the window falls back the same way. This mitigates a busy disk; it does not bound the wait -- on `ext4` the fallback's `fdatasync`s still wait for journal commits that carry other programs' data, which is why `batched` is slower than `none` in the table above.

**Minimum kernel.** `LocalFs` uses `syncfs` only on Linux 5.8 or newer, where `syncfs` reports a writeback error; on older kernels, and on filesystems other than ext2/3/4, btrfs, XFS, F2FS and tmpfs, it answers "unsupported" for that filesystem and its windows use the window-scoped flush.

## Measured 2026-12-23: the device guard (drive-menu safety audit)

A copy or move probes the folders it works in before its steps act (`crates/duet-ops/src/anchor.rs`): about two `Now` probes per small file (each one `FileSystem::device_of`, one bare `statx` on `LocalFs`). The guard was switched off by a throwaway environment check for the "without" runs. Harness `copy_bench copy`, release build, 10 000 files of 4 KiB from `tmpfs`, concurrency 4, modes interleaved run by run (seconds):

| Destination | durability | without the guard | with it |
|---|---|---|---|
| `tmpfs` (worst case: nothing else costs anything) | `none` | 0.356-0.369 | 0.378-0.416 |
| btrfs on NVMe (LUKS), `/home` | `batched` | 1.81-2.56 | 1.73-1.91 |

About 3 us per file on `tmpfs`; below the noise on a real disk. The first version probed with a full `stat` (`statx` plus extended attributes, ACL and SELinux label) and doubled the `tmpfs` time; a probe that waits on the network (NFS, a FUSE remote) costs a round trip per `Now` check, which a backend can avoid by overriding `device_of`.

## Measured 2026-12-24: "a job never overwrites its own output" (same-name fix)

The fix records every entry a job creates, so that a conflict with one is never resolved by replacing it. Its code review measured the first version on 10 000 × 4 KiB files on tmpfs (`copy_bench copy`), against `origin/main`: batched +23%, none +43%, per_file +52%, concurrency 8 +83%. Two causes: a full `FileSystem::stat` per published file (on `LocalFs`: `statx` plus the xattr/ACL/SELinux reads, two `lgetxattr` per file), and a single per-job lock held across each rename and that `stat`, which serialised every publish of the job.

What changed: the identity comes from the new `FileSystem::entry_identity` (one bare `statx` with `AT_SYMLINK_NOFOLLOW`, inode only), and there is no lock -- a rename's inode is the source's, known before the call, so it is recorded *before* the rename (and taken back if the rename fails); `mkdir`/`symlink` are barrier steps and need none.

Same corpus, same machine, `origin/main` (3eb188b) and this tree built in release side by side, runs interleaved, median of 6 (concurrency 8) or 10 (concurrency 1) runs, wall time of the whole job:

| durability | concurrency | `origin/main` | this tree | change |
|---|---|---|---|---|
| none | 1 | 1.030 s | 1.004 s | −2.5% (noise) |
| none | 8 | 0.315 s | 0.310 s | −1.4% (noise) |
| batched | 1 | 1.013 s | 1.027 s | +1.4% (noise) |
| batched | 8 | 0.645 s | 0.627 s | −2.6% (noise) |
| per_file | 1 | 1.157 s | 1.147 s | −0.8% (noise) |
| per_file | 8 | 0.309 s | 0.318 s | +2.9% |

No measurable regression: the concurrency-1 runs spread by ±15% between identical runs on this machine, the concurrency-8 ones by ±5%. The remaining cost is one bare `statx` per published file. A re-run's first conflict also identifies every entry the earlier run wrote (one bare `statx` each, once per run); `data_safety::same_name::a_rerun_into_a_folder_full_of_the_users_files_is_not_quadratic` bounds a 2 000-conflict re-run over 2 000 claimed files (1.4 s, with the copy itself).

### Overwrite-all over an existing tree (same-name fix, fourth round -- superseded below)

The replace path -- every file of a copy onto an existing tree under "overwrite all" -- takes a turn so that two names a filesystem folds into one entry never both replace a file that was there. A single per-job turn serialised those copies; the code review measured 10 000 × 4 KiB onto tmpfs over an existing tree at concurrency 8: none +64%, per_file +71%, batched +23%. The turn is now keyed by the destination folder's identity and the name's digits and punctuation (`executor::replace_turn`), which every folding of one name shares.

`copy_bench copy` with `COPY_BENCH_OVERWRITE=1` (destination populated by a first copy), concurrency 8, tmpfs, median of 6 interleaved runs; `main` is `origin/main` 865a5c0, "per job" is 7138abb, "per folder + name" is this tree:

| durability | overwrite all | `main` | per job | per folder + name |
|---|---|---|---|---|
| none | yes | 0.356 s | 0.522 s (+47%) | 0.374 s (+5%) |
| batched | yes | 0.652 s | 0.790 s (+21%) | 0.675 s (+3%) |
| per_file | yes | 0.359 s | 0.599 s (+67%) | 0.374 s (+4%) |
| none | no (empty destination) | 0.304 s | 0.306 s | 0.317 s (+4%) |
| batched | no | 0.605 s | 0.630 s | 0.631 s (+4%) |
| per_file | no | 0.308 s | 0.312 s | 0.319 s (+4%) |

Within the ±5% this machine spreads by between identical runs. The corpus's names differ in digits (`f00001` …); a folder of names that differ only in letters (`notes.txt`, `todo.txt`) shares turns and replaces those files one at a time.

### Overwrite-all over an existing tree (same-name fix, fifth round): the price of a folder-wide turn

The fourth round's name skeleton (digits and punctuation) was unsound: vfat and exFAT drop trailing dots (`notes.` is `notes`) and NFD maps U+037E to `;`, so twins got two turns and the safety audit lost files in 82-174 rounds of 200. Which names a filesystem folds together cannot be listed (vfat 8.3 aliases), so the turn is now keyed by the destination folder's identity alone: every overwriting publish into one folder waits for the previous one.

Same harness (`COPY_BENCH_OVERWRITE=1`, destination populated by a first copy), 10 000 × 4 KiB, tmpfs, concurrency 8, median of 5 interleaved runs; `main` is `origin/main` 865a5c0. "one folder": all files in one folder; "100 folders": 100 × 100.

| layout | durability | overwrite all | `main` | this tree |
|---|---|---|---|---|
| one folder | none | yes | 0.376 s | 0.537 s (+43%) |
| one folder | batched | yes | 0.701 s | 0.822 s (+17%) |
| one folder | per_file | yes | 0.390 s | 0.590 s (+51%) |
| one folder | none | no (empty destination) | 0.308 s | 0.309 s (+0%) |
| one folder | batched | no | 0.627 s | 0.645 s (+3%) |
| one folder | per_file | no | 0.311 s | 0.328 s (+5%) |
| 100 folders | none | yes | 0.367 s | 0.538 s (+47%) |
| 100 folders | batched | yes | 0.597 s | 0.790 s (+32%) |
| 100 folders | per_file | yes | 0.370 s | 0.607 s (+64%) |
| 100 folders | none | no | 0.317 s | 0.320 s (+1%) |
| 100 folders | batched | no | 0.588 s | 0.591 s (+1%) |
| 100 folders | per_file | no | 0.314 s | 0.327 s (+4%) |

Copies onto an empty destination are unaffected. Overwrite-all re-copies pay about +20-60%. Spreading the files over 100 folders does not help in this harness: the plan copies one folder's files before the next one's, so the eight copies in flight are almost always in one folder. A real-disk row was not measured (the disk was busy with other builds); there the replace calls are a smaller share of each file's cost. The follow-up that would restore parallel overwrites without the risk is `RENAME_EXCHANGE` (swap the copy in, check what came out, swap back if it is the job's own), with a fallback for backends that lack it (`known_issues.md`).

### Overwrite-all over an existing tree (replace by `RENAME_EXCHANGE`)

On a filesystem that keeps inode numbers and swaps entries atomically (`FileSystem::exchange_replace_supported`: ext4, btrfs, xfs, f2fs, tmpfs) the replace turn is the replaced entry's own, not its folder's, and a copy is swapped in with `RENAME_EXCHANGE`, what came out checked and removed (`executor::replace_turn`, `executor::exchange_in`). A conflict that would be answered "overwrite" without asking anyone also goes straight to the replace path instead of failing a no-replace rename first. vfat, exFAT and the rest keep the folder turn and the fifth round's numbers above.

`copy_bench copy` over a destination populated by a first copy (`COPY_BENCH_OVERWRITE=1`), 10 000 × 4 KiB in one folder, tmpfs (`/dev/shm`, journal there too), concurrency 8, median of 6 interleaved runs, release builds side by side: "before #118" is 865a5c0 with this harness's `COPY_BENCH_OVERWRITE` ported into its `copy_bench` (without it that tree skips every file), "folder turn" is `origin/main` a0edf09, "this tree" is the branch's final commit. Load average 4-7 during the run.

| durability | overwrite all | before #118 | folder turn | this tree | vs before #118 | vs folder turn |
|---|---|---|---|---|---|---|
| none | yes | 0.370 s | 0.538 s | 0.323 s | −13% | −40% |
| batched | yes | 0.580 s | 0.750 s | 0.561 s | −3% | −25% |
| per_file | yes | 0.374 s | 0.601 s | 0.327 s | −13% | −46% |
| none | no (empty destination) | 0.318 s | 0.321 s | 0.318 s | +0% | −1% |
| batched | no | 0.638 s | 0.620 s | 0.629 s | −1% | +2% |
| per_file | no | 0.321 s | 0.323 s | 0.314 s | −2% | −3% |

An earlier run of the same harness under heavy load (load average 26-82) gave the same picture: −15% / −3% / −15% against before #118 and −40% / −27% / −43% against the folder turn.

After merging `main` with the symlink swap guard (#120, babcb1b), which adds a few system calls to every call: the same harness against that `main`, median of 6 interleaved runs, load average 14-19:

| durability | overwrite all | `main` babcb1b (folder turn) | this tree | change |
|---|---|---|---|---|
| none | yes | 1.042 s | 0.580 s | −44% |
| batched | yes | 1.348 s | 0.948 s | −30% |
| per_file | yes | 1.082 s | 0.609 s | −44% |
| none | no | 0.547 s | 0.526 s | −4% |
| batched | no | 0.823 s | 0.812 s | −1% |
| per_file | no | 0.578 s | 0.555 s | −4% |

The guard's extra calls inside each replace made the folder turn's cost larger; overwrites in parallel recover it.

Overwrites are back in parallel and faster than before #118 -- one call fewer under the directory's lock per file (the no-replace rename that used to fail first). Copies onto an empty destination are unchanged. With exchange alone (the failed no-replace rename still first), a first measurement in the same session gave +15-30% against before #118 and −24-42% against the folder turn.

## Measured 2026-12-24: the symlink swap guard (`FileSystem::confined`)

Every guarded call opens its root by path, checks the root's recorded
identity (`fstat`) and opens the folder below it with `openat2` before it
acts: about three system calls more per call than by full path, a handful
of calls per copied file. Measured with `copy_bench` (release), 20,000
files of 64 bytes in 100 folders, source, destination and journal on
tmpfs (the worst case: no disk time to hide the cost), concurrency 4,
`COPY_BENCH_UNGUARDED=1` for the unguarded runs:

| Durability | Guarded | Unguarded | Cost per file |
|---|---|---|---|
| `none` (3 runs each) | 1.09–1.12 s | 0.75–0.84 s | ~15 µs |
| `batched`, the default (2 runs each) | 1.32–1.33 s | 1.01–1.02 s | ~15 µs |

On a disk the flushes of the batched window and the journal dominate a
small-file copy, so the guard's share is smaller than on tmpfs; it was not
measured there (the workstation's disk was shared with other loads). Most
of the cost is reopening the root by its full path on every call; keeping
each root open for the job would remove it, but a paused job would then
hold its drive busy, against the device guard's design (`duet_ops`'s
`anchor` module). Large files are unaffected (a few calls per file).

## Measured 2026-12-24: plain copies to a memory stick, really done

`copy_bench` (release), `batched`, concurrency 4, in a virtual machine
(Linux 6.18, 4 CPUs) onto a 2 GiB disk limited to 150 writes and 20 MB a
second, a model of a USB stick and not a measurement of one. 1,000 files
of 10 kB in 10 folders, and one file of 300 MB. After each run the disk
was cut off at once and looked at again. "Before" is #127.

| | Before | Files damaged | After | Files damaged |
|---|---|---|---|---|
| FAT32, 1,000 small (5 and 8 runs) | 12.8-13.3 s | 1000 | 11.6-12.4 s | 0 |
| FAT32, one large (2, 3) | 15.6 s | 1 | 15.3-15.5 s | 0 |
| exFAT, 1,000 small (5 each) | 13.7-13.8 s | 0 | 11.7-12.1 s, once 19.7 s | 0 |
| exFAT, one large (1, 2) | 15.2 s | 0 | 15.1-15.2 s | 0 |
| ext4, 1,000 small (4) | 0.73-0.89 s | 0 | 0.76-0.92 s | 0 |

The confirmation costs nothing measurable because the window now makes FAT
and exFAT durable with one `syncfs` instead of a flush per file. One exFAT
run took 19.7 s: most likely its `syncfs` overran the 2 s budget and the window
flushed its files one by one beside it. A longer budget (30 s) did not
help on FAT32 (13.2-14.0 s). For comparison, `per_file` on FAT32: 34-35 s; and a
window that cannot use `syncfs` at all: 16.6 s.

That last figure is what a stick costs whose `syncfs` overruns its budget
every time: slower than before (12.8-13.3 s), not faster. There the window
flushes file by file, and each file twice: its content under the partial
name, and, because FAT keeps the size and first block with the name, again
under the final one. Before, the second flush was missing, and with it
every one of the 1,000 files after the disk was cut off. It is kept: the
cost is that of the guarantee, and only `syncfs` has it for less.

## Measured 2026-12-25: moving and resuming empty folders

`copy_bench move` (release) of a folder with 1,000 empty ones from a tmpfs
to btrfs on an NVMe drive in use, journal on the tmpfs, three runs each,
taking turns; and `prepare_resume` of a job with 2,000 finished folders.

| | One flush for each | One for all |
|---|---|---|
| move, 1,000 folders | 13.5-19.8 s | 0.40-1.08 s |
| resume, 2,000 folders | 25.6 s (review) | 0.18-0.58 s |

With the journal on the same btrfs both take about 40 s: each removal's
intent and completion are an `fsync` of their own, as they were before.

## Measured 2026-12-24: a move of many small folders to another drive

`copy_bench move` (release), concurrency 4: 200 files of 10 kB, each in a
folder of its own, onto a freshly made filesystem in a virtual machine
(Linux 6.18, 4 CPUs) on a 2 GiB disk limited to 150 writes and 20 MB a
second; source and journal on another, unlimited one. Three runs each. A
model of a slow disk: no seek times, so not a measurement of a hard disk.

| | Before (8acc2ea) | After | Flushes before | after |
|---|---|---|---|---|
| ext4 | 7.6-7.7 s | 4.7-4.9 s | 894-924 | 474-514 |
| FAT32 | 12.7-12.9 s | 11.1-11.9 s | 1002 | 804 |

"After" flushes the folder that holds the 200 new folders once instead of
once per folder, and lets files that go to different folders wait for
their own only. It includes everything the safety audit added: the
destination folder's own name, the read-back on ext4 (one 4 KiB read per
file) and, for empty folders, the folder itself.

## Measured 2026-12-25: replacing files on a memory stick, eight at a time

A plain copy (`batched`) that replaces files on FAT or exFAT flushes the names
of those in groups of eight, so that a failed flush costs eight older files at
most and not thousands (`docs/crash-safety.md`, defect 80). New files are not
affected. Test build, virtual machine (Linux 6.18, 4 CPUs), in seconds, one run
for each of one and four copies at once (the range; with 10 ms four runs, "one by
one" excepted), on a machine in use.

| 1,000 files of 10 kB | FAT32, before | groups | one by one | exFAT, before | groups | one by one |
|---|---|---|---|---|---|---|
| no delay | 2.7-3.1 | 2.8-4.1 | 4.0-4.7 | 1.2-1.5 | 1.5-1.9 | 1.8-2.4 |
| 3 ms for each write | 2.7-3.3 | 4.4 | 20-21 | 1.5-1.6 | 2.7-3.0 | 19-20 |
| 10 ms for each write | 3.0-4.1 | 7.0-9.1 | 53 | 1.8-2.3 | 4.6-6.5 | 51-52 |
| 150 writes, 20 MB a second | 7.8 | 27-28 | - | 8.4-8.6 | 17-18 | - |

20 files of 10 MB: at most 0.3 s more with one copy at once (0.7-0.8 s without
groups), and with four no difference beyond the noise, but for one run in four of
FAT32 with 10 ms (3.9 s; the others 1.5-2.4 s, without groups 1.3-2.0 s).

The delay is `dm-delay`'s. It holds up each write, but any number of them at the
same time, and it limits no throughput: it shows what waiting for one flush after
another costs, and flatters whatever writes much at once. The last row limits the
disk under the image instead, and counts what the ext4 the image is on writes for
each flush too, which a stick would not have. Neither is a stick. "One by one" was
measured in another round, and is why there are groups.

2026-12-26, since one window at a time flushes such a drive (defect 81), both ways
in turn in the same virtual machine, two rounds each for one and four copies at
once: no difference beyond the noise.

| 1,000 files of 10 kB | FAT32, before | after | exFAT, before | after |
|---|---|---|---|---|
| no delay | 2.4-3.6 | 2.5-4.8 | 1.6-1.8 | 1.4-1.7 |
| 3 ms for each write | 4.0-4.6 | 4.0-4.7 | 2.7-3.1 | 2.6-3.1 |
| 10 ms for each write | 6.4-7.9 | 6.8-7.8 | 4.7-6.6 | 4.9-5.9 |

Not measured: NTFS, and two jobs that write to one such drive at once.

## Measured 2026-12-26: the flush at the end of a job, on drives without a journal

A job writes such a drive out before it counts as done (`docs/crash-safety.md`,
"Drives that were cut off"). Median of 7 copies in a virtual machine (Linux 6.18),
without and with that flush, in ms. "Slow" is `dm-delay` with 20 ms for each write.

| | 1 file, no delay | 1 file, slow | 20 files, slow |
|---|---|---|---|
| ext4 (nothing new runs there) | 8.1, 6.9 | 261, 264 | 297, 317 |
| ext2 | 8.2, 8.8 | 94, 138 | 130, 161 |
| FAT32 | 6.4, 16.7 | 115, 158 | 122, 190 |
| exFAT | 7.7, 8.2 | 130, 165 | 132, 188 |
| ntfs3 | 7.0, 8.6 | 330, 383 | 365, 440 |

So 30 to 75 ms for a job on the slow drive, and more if other programs have written
to it. The differences of ext4 are noise.

**Not measured: moves of many small files.** Each file waits there for the flushes
beside its own (defect 81). A review put that at 20 to 40 % more time on drives
without a certain journal; there is no measurement of ours for it. To be measured on a
real stick, as `dm-delay` holds up any number of writes at the same time.

## Measured 2026-12-26: copying out of an archive, and what it costs local copies

T-6.1.10, step 4: files of one archive are read one at a time, and their copies are
flushed together (`Batched`) instead of each by itself. The machine was in use by
others (load 10-25), so both builds ran in turn.

**Local copies** go through the same lane without a turn. 10,000 files of 4 kB in 100
folders on tmpfs (`copy_bench copy`), median and fastest, in seconds: no difference
beyond the noise.

| | runs each | before | after |
|---|---|---|---|
| `none`, 4 at once | 9 | 0.80 (0.75) | 0.81 (0.76) |
| `batched`, 4 and 8 at once | 18 | 0.97 (0.90) | 0.98 (0.88) |

**Out of an archive** (`crates/duet-archive/examples/extract_bench.rs`, `batched`, 4 at
once), in seconds:

| | before | after | the same files, local |
|---|---|---|---|
| 1,000 files, `tar.gz`, hard disk (ext4, busy), two rounds | stopped at 300, twice | 50, 80 | 40, 87 |
| 10,000 files, `tar.gz`, tmpfs, median of 7 | 1.5 | 3.3 | 1.0 |
| 10,000 files, `zip`, tmpfs, median of 7 | 1.2 | 3.0 | 1.0 |

On tmpfs a flush costs nothing, and what is left is the price of the order: about
0.2 ms more for each file, most of it handing the turn from one task to the next (the
reading itself takes 0.05 ms). Letting several files in and only reading in turn gained
0.5 s of it at best, for a second kind of waiting, and was dropped. Without an order a
solid block would be unpacked again and again.

Not measured: an SSD, large members, and `7z` with this bench.
