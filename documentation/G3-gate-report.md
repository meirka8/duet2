# G3 Gate Report — Alpha (M2, end of Phase 5)

| Field | Value |
|---|---|
| Document ID | DUET-G3-001 |
| Gate | G3 (`design.md` approval gates table; `task.md` Phase 5 exit criteria) |
| Audited | `main` at `052a0dc` (PR #83 merged 2026-12-02) |
| Updated | 2026-12-17, against `main` at `c88342e` (PRs #85 and #86 merged); branch since merged with `main` at `630e556` (#87, #88: no engine change); see "Update, 17 December" |
| Covers | Phase 5 (T-5.1.1 … T-5.3.8), T-10.2.1 (brought forward), and the Phase 3/4 rows that trace to FR-NAV / FR-SEL P0 |
| Date | 2026-12-02 |
| Status | Not yet |

## Decision: **Not yet**

Gate G3's exit criteria (`task.md`, Phase 5): *"all FR-OPS P0 and FR-NAV/SEL P0 complete; the data-safety suite (T-10.2.1, brought forward and run continuously from T-5.1.2 onward) passes 100%; a full day of dogfooding as the author's only file manager produces no data loss and no crash."*

| Clause | Status |
|---|---|
| All FR-OPS P0 and FR-NAV/SEL P0 complete | **Not met.** Of the 20 P0 requirements, 4 are met, 8 are met with an exception, and 8 have at least one clause that is not implemented. As audited on 2 December the count was 4, 7 and 9; PR #85 has since closed FR-OPS-01's gap (copy and move left out every symlink and special file and reported success). One silent wrong result remains: a sparse file is filled in when it is copied within ext4 or tmpfs. See "Requirement audit". |
| The data-safety suite passes 100% | **Met, with one exception that is the owner's to decide.** On the current `main`, 104 of 104 tests pass in the ordinary run and 6 of 6 root-only tests pass in CI, with no retries (100 of 100 and 6 of 6 at the audit). The root-only tier failed once in between, on this PR's first run, because of a race in one test's own fixture; PR #86 fixed the test (see "Update, 17 December"). The ordinary run also failed once in CI, on this PR's second run, on a test added by #85 whose assertion depended on how two journal records happened to be batched; this PR fixes that test (same section, item 4). Neither failure was a violation of the invariant. The exception: a plain copy is not `fsync`'d, so FR-OPS-07's "never a silently truncated destination" holds under `SIGKILL` but not under power loss. The cost of closing it is measured below. |
| A full day of dogfooding produces no data loss and no crash | **Pending — owner.** Not started. Checklist below. |

What remains, and who owns it, is listed under "What remains before G3 can pass". Phase 6 has not been started; its entry criterion is "G3 passed".

## Update, 17 December

The audit below describes `main` as it was on 2 December. Four things have changed since, and the tables are marked where they are affected.

1. **FR-OPS-01's gap is closed** (PR #85, merged 2026-12-17). A copy or move now recreates each symlink with its own text and reports each fifo, socket or device node as a skip. Re-checked with the real engine on the merged code: a directory holding a relative link, a dangling link and a fifo came out with both links intact and `skipped=1`; a symlink selected on its own is copied as a link. What copy and move still do not carry over is recorded in `known_issues.md` ("FR-OPS-01: what a copy or move does not carry over, and says so"). FR-OPS-01 moves from "Not met" to "Met with exception".
2. **One root-only data-safety test failed on this PR's first CI run** (2 December, run 46937444239): `privileged::dm_error_device_disappearing_mid_move_loses_no_file`. This PR changed only documents and the lock file. PR #86 traced it to the test: it created the destination directory on the device and never synced it, so cutting the device could lose the directory before the job began. The test now syncs its fixture first and gained a case where the device is gone before the job starts. That diagnosis comes from the log and the code; the tier cannot be run on the developer machine. The tier has passed on `main` since (run 50031497429). The suite's rule is "no flaky annotations", and none was added: the race was removed.
3. **The suite grew** with #85: 104 tests in the ordinary run (was 100) over 57 rows of `docs/crash-safety.md` (was 54), and a check that starts from the tree, not from the plan (`model::check_carried_over`), so an entry the planner never planned is now caught.
4. **One ordinary data-safety test failed on this PR's second CI run** (17 December, run 50033115049): `sigkill_matrix::skip_sigkill_after_completion_record_resume_reports_the_entry_again`, a row #85 added. It had passed locally and on `main`. Reproduced on the developer machine: 77 failures in 960 runs with sixteen copies running at once, always the same assertion; 1 in 340 with the machine idle. The cause is in the test. Its job was a single `Skip`, whose `Completion` is not awaited, with `JobFinished` queued right behind it; the journal writer commits whatever is queued when it wakes, so the two records sometimes shared one `write`+`fsync`. Killed "after the `Completion` is durable", the job was then already finished, and the test asserted that it was interrupted. The engine did what `docs/crash-safety.md` says in both cases; nothing was lost or left half-done. This PR gives the row a fixture in which a step is still owed after the `Skip` (a `Symlink`, whose `Intent` is awaited), so `JobFinished` cannot be queued before the crash point fires: 0 failures in 2000 runs under the same load, and the whole ordinary tier then passed six times in a row with 32 test threads (104 of 104 each time). The other tests that assert "this job is interrupted" were read for the same assumption and do not make it: each dies at a record that is awaited, or before `JobFinished` is written, or at a record that is not awaited but is followed by a step whose `Intent` is (the failed-`Verify` row, which now says so in a comment). An independent review of the fix confirmed this site by site. Because the row no longer runs a job that is only a `Skip`, a unit test in `journal.rs` (`scan_offers_an_unfinished_job_whose_only_step_was_skipped`) now pins that case without a process to race: `Skipped` recorded, no `JobFinished`, the job is offered for recovery. `docs/crash-safety.md` explains the fixture under the `Skip` table. No retry and no "flaky" annotation was added.

Still open on the merged code, re-checked: the sparse-file gap (4 KiB allocated became 256 MiB), no out-of-space message or queue release in the UI, no select by mask. The decision stays **Not yet**.

## How this audit was done

Every FR-NAV, FR-SEL and FR-OPS requirement marked P0 in `design.md` §6 was broken into its clauses. For each clause the audit looked for the WBS rows that trace to it, the code that implements it, and a test that would fail if it broke. Three read-only passes over the code produced the first findings; each finding that changes a verdict was then re-checked directly, either by reading the cited code or, for the two silent-result gaps, by running the real planner and executor (`crates/duet-ops/examples/copy_bench.rs`) against real files. Every test named below was confirmed to exist in the file it is attributed to.

A clause counts as **Met** only if it is implemented and a test covers it. **Met with exception** means it works but is untested, or works with a recorded limitation. **Not met** means at least one clause of the requirement is not implemented or does not work.

Where a requirement's text is ambiguous the reading is stated. FR-NAV-04 is marked "P0/P1"; `docs/acceptance-sketches.md` defines its P0 half as Full and Tree, and that is the half audited.

## Requirement audit

### Summary

| Requirement | Verdict | The gap, if any |
|---|---|---|
| FR-NAV-01 two panels, splitter | **Not met** | No stacked arrangement |
| FR-NAV-02 active and target panel | Met with exception | Cursor is drawn the same in both panels; no test |
| FR-NAV-03 tabs, locked tabs | Met with exception | "Locked with directory changes allowed" is a flag with no behaviour of its own |
| FR-NAV-04 view modes (Full, Tree) | Met with exception | Recorded deviations only |
| FR-NAV-06 sorting | **Not met** | Directories-first setting is never read; sorting is mouse-only |
| FR-NAV-07 quick search and filter | Met | |
| FR-NAV-08 history, hotlist | Met with exception | Back/forward has no test |
| FR-NAV-13 fuzzy quick search | Met with exception | Focus-loss exit unverified (recorded) |
| FR-SEL-01 cursor and selection | Met | |
| FR-SEL-02 Insert, Space | **Not met** | Space does not compute a directory's size |
| FR-SEL-03 mask selection | **Not met** | Select and unselect by mask, mask history and same-name are missing |
| FR-SEL-04 selection persistence | **Not met** | Selection is dropped on every reread; the restore setting is never read |
| FR-SEL-05 footer statistics | Met with exception | Footer text untested; two counting defects |
| FR-OPS-01 copy, move, delete, links | Met with exception (was **Not met**; closed by PR #85) | Special files are reported, not copied; the read-only delete prompt covers selected files only (was: no prompt; since closed for selected files) |
| FR-OPS-02 background queue | **Not met** | Reordering has no UI; an out-of-space pause shows no message and the queue is never released |
| FR-OPS-03 progress and ETA | Met (was **Not met**; closed on `feature/G3-current-file-progress`) | With several copies in flight the oldest-started is "current" and the others are counted |
| FR-OPS-04 conflict resolution | Met | |
| FR-OPS-05 metadata preservation | **Not met** | Sparse holes are lost on the `copy_file_range` path; ACL and SELinux have no test that can fail |
| FR-OPS-06 copy strategy | Met | |
| FR-OPS-07 crash safety | Met with exception | Plain copy and power loss (owner decision) |

Paths below are relative to `crates/`. `ws::` is a test in `duet-ui/src/workspace.rs`, `pn::` in `duet-ui/src/panel.rs`, `ft::` in `duet-ui/src/file_table.rs`.

### FR-NAV

| ID | WBS rows | Evidence | Verdict |
|---|---|---|---|
| FR-NAV-01 | T-4.1.4 | Two panels in one horizontal splitter (`duet-ui/src/workspace.rs`, `h_resizable("workspace-splitter")`); drag and Ctrl+Left/Right resize; ratio saved to `settings.toml` `panels.splitter_ratio` (`ws::splitter_ratio_round_trips_through_settings_toml_from_a_fresh_install`). **Stacked arrangement does not exist**: `panel.toggle_horizontal_split` is listed in `docs/commands.md` but nothing dispatches it. Drag and keyboard resize have no test. | **Not met** (stacked) |
| FR-NAV-02 | T-4.2.7 | The active panel is derived from focus and gets a header treatment. The cursor row uses `cursor_bg` in both panels regardless of focus (`file_table.rs`, the row and cell renderers), so "indicated by cursor rendering" does not hold. Tab switches panels. No test asserts any of it. | Met with exception |
| FR-NAV-03 | T-4.3.2 | Tabs: `pn::new_tab_duplicates_active_dir_and_becomes_active`. Locked: `pn::locked_tab_navigation_opens_a_new_unlocked_tab_instead`. Persistence: `duet-config` `session::round_trips_through_save_and_load`, restored in pieces. "Locked with directory changes allowed" sets a flag (`pn::toggle_lock_and_lock_dir_change_semantics`) but the tab then behaves as an unlocked tab; there is no base directory to return to, which is the TC behaviour the requirement names. No test restores 20 tabs through a restart (the T-4.3.2 AC). | Met with exception |
| FR-NAV-04 | T-4.2.5 | Full and Tree render and persist per tab (`ws::view_mode_keys_switch_render_inherit_and_persist`, `ws::tree_mode_reveals_the_directory_and_enter_navigates_back_to_the_list`). Recorded in `known_issues.md`: Tree has no selection or quick search; Thumbnails show type icons. | Met with exception |
| FR-NAV-06 | T-3.2.2, T-4.2.4 | Sort by any column, both directions, natural numeric order and ICU collation are in `duet-index/src/sort.rs` (`natural_numeric_orders_file2_before_file10`, `unicode_collation_corpus_orders_by_base_letter_not_code_point`, `dirs_first_holds_regardless_of_direction`). **"Directories-first policy configurable" does not hold**: `panels.sort_directories_first`, `natural_sort` and `case_sensitive_sort` are in the settings schema and are read nowhere; `DirectoryModel::set_dirs_first` has no caller. Sorting is reachable only by clicking a column header; no `sort.*` command is dispatched and no key is bound, so Brief and Thumbnails, which have no header, cannot be re-sorted. Collation uses the ICU root locale, not the user's. | **Not met** |
| FR-NAV-07 | T-3.2.3, T-4.3.3 | `pn::typing_in_jump_mode_moves_the_cursor_to_the_best_fuzzy_match`, `pn::ctrl_p_starts_filter_mode_and_narrows_the_listing`, `duet-index` `model::changing_sort_reapplies_the_active_filter`. | Met |
| FR-NAV-08 | T-4.3.1, T-4.3.5 | History per tab is implemented (Alt+Left/Right, `file_table.rs` `navigate_history_back`/`_forward`) and **has no test**. Hotlist: `ws::confirming_a_hotlist_entry_navigates_the_target_panel_and_closes`, `ws::hotlist_entries_persist_to_a_real_hotlist_toml_file`. | Met with exception |
| FR-NAV-13 | T-4.3.3 | `pn::escape_exits_the_quick_search_regime`, `pn::idle_timeout_exits_the_quick_search_regime`, `pn::arrow_key_exits_jump_mode_but_not_filter_mode`, `pn::mouse_click_exits_the_quick_search_regime`, `ft::quick_search_indicator_text_shows_jump_ordinal`. The focus-loss exit is wired but unverified (`known_issues.md`). The nearest-to-cursor tie-break and a non-contiguous subsequence match have no test. | Met with exception |

### FR-SEL

| ID | WBS rows | Evidence | Verdict |
|---|---|---|---|
| FR-SEL-01 | T-3.2.4, T-4.2.2 | Selection is a `RoaringBitmap` of entry ids, the cursor a separate id (`duet-index/src/model.rs`; `selection_keyed_by_entry_id_survives_reorder`). | Met |
| FR-SEL-02 | T-4.2.3, T-3.2.8 | Insert toggles and advances (`ws::copy_and_cut_paste_between_panels_through_the_clipboard` dispatches it twice and checks the cursor). Space toggles (`ft::toggle_cursor_selection_toggles_only_the_cursor_entry`). **Space does not compute the directory size**: the code says so (`file_table.rs`, the comment above `toggle_cursor_selection`: "deferred"). `duet-index`'s `DirSizeService` exists and is tested (`computes_total_size_of_a_small_tree`) but nothing in `duet-ui` calls it, and its cache is an in-memory map, not persisted as the T-3.2.8 row says. | **Not met** |
| FR-SEL-03 | T-4.2.3 | Invert, select all, deselect all and same-extension work (`ft::invert_selection_flips_every_visible_entry`, `ft::select_all_and_deselect_all`, `ft::select_same_extension_matches_only_the_cursor_entrys_extension`). **Select by mask, unselect by mask, mask history and select-same-name are not implemented**: `sel.by_mask` and `unsel.by_mask` exist only as catalogue ids; Num + and Num − are unbound; the comment above the selection actions in `file_table.rs` records the omission. T-4.2.3's AC is "every FR-SEL command is bound, works". The M1 exit demo ("select 100k files by mask") cannot be performed. | **Not met** |
| FR-SEL-04 | T-3.2.4 | Survives a sort change (`model::selecting_500k_then_resorting_preserves_the_exact_set_by_id`). **Does not survive a refresh**: the only refresh in the product is the reread after a job finishes (`FileTable::reread_current_dir`), which loads a fresh model and drops the selection. `selection.restore_selection_after_operation` is in the schema and read nowhere. Related: `duet-index`'s watcher (T-3.2.5) is not connected to the UI and `DirectoryModel::apply_diff` is `todo!()`, so a panel does not show external changes until Duet itself runs a job or the user navigates. | **Not met** |
| FR-SEL-05 | T-3.2.4, T-4.2.3 | Statistics are kept incrementally (`model::selection_stats_track_count_and_bytes_incrementally`); the footer text is built in `workspace.rs` `panel_footer_text` and has no test. By reading: "m files" counts directories too, and a selected directory adds its own inode size to x while y leaves directories out, so x can exceed y. | Met with exception |

### FR-OPS

| ID | WBS rows | Evidence | Verdict |
|---|---|---|---|
| FR-OPS-01 | T-5.1.1, T-5.1.5, T-5.1.8, T-5.2.1, T-5.2.6, T-5.2.7 | Each verb has an engine test and an end-to-end UI test: copy (`ws::f5_copy_end_to_end_copies_a_real_file_to_the_other_panels_directory`), move (`ws::f6_move_end_to_end_refreshes_both_panels_without_manual_renavigation`, `mover::cross_device_move_copies_then_removes_the_entire_source_tree`), rename, mkdir, trash, permanent delete, symlink, hardlink (`ws::confirming_…` for each). **As audited, copy and move left out symlinks, fifos, sockets and device nodes, and said nothing.** Measured with the real engine at `052a0dc`: copying a directory holding a symlink produces the directory without the link, `errors=0, skipped=0`; copying a symlink selected on its own copies nothing and reports success. The planner documented the cut (`duet-ops/src/planner.rs` module comment, and a test that asserted it) from before `Step::Symlink` existed. A same-device move of a directory is one rename and carries its links; a move of a symlink selected on its own does nothing; a cross-device move leaves the links behind in the source (by reading: the source directory's `EmptyDir` removal then fails and is reported). Also: T-5.1.8's AC "read-only files prompt" is not met; the failure goes to the error report (`deleter::a_permission_denied_removal_surfaces_as_a_real_failure`). **Since closed for selected files** (branch `feature/G3-delete-write-protected`): a permanent delete asks before removing a selected write-protected file, as `rm` does (`deleter::write_protected_targets_names_only_the_write_protected_files`, `permissions::a_skipped_write_protected_file_stays_intact_and_delete_all_removes_it`, `ws::a_write_protected_file_prompts_and_enter_skips_it`); files inside a selected directory are not asked about (`documentation/known_issues.md`). **Since closed by PR #85**: links are recreated and special files reported; the old planner test is gone. | Met with exception (was **Not met**) |
| FR-OPS-02 | T-5.1.3, T-5.1.13, T-5.2.2, T-5.1.10 | Queue (`queue::ten_queued_jobs_never_exceed_max_concurrency_and_all_complete`), pause and resume (`executor::pausing_mid_copy_stops_within_200ms`, `ws::operation_manager_end_to_end_pause_resume_via_keyboard`), cancel (`executor::cancelling_mid_job_stops_promptly_and_leaves_incomplete_steps_in_the_journal`). **Reordering**: the engine reorders a queued job and refuses a running one (`queue::reordering_a_running_job_is_refused_but_a_queued_job_reorders_freely`); nothing in `duet-ui` calls it. **Out of space**: the engine pauses every job (`queue::a_space_failure_pauses_every_other_active_job_until_resume_queue`), but the UI ignores `JobEvent::QueuePausedForSpace` and never calls `QueueManager::resume_queue`: the job shows "Paused" with no reason, and queued jobs do not start again in that session. "The UI never blocks" rests on the debug-build guard (`duet-vfs` `guard::flagged_thread_panics_in_debug_build`). | **Not met** |
| FR-OPS-03 | T-5.1.11, T-5.2.2 | Totals, throughput, ETA and files done/total (`executor::eta_accuracy_is_within_20_percent_after_ten_seconds`, `executor::eta_never_increases_for_more_than_one_consecutive_sample`, `operation_manager::progress_line_formats_a_live_sample`), sampled every 100 ms. **As audited, current-file progress was always 0** (`executor.rs`, disclosed in the module comment; the sampler wrote `current_file_bytes_done: 0`). **Since closed** (branch `feature/G3-current-file-progress`): each sample names the current file's step and its bytes done and total; with `concurrency > 1` the oldest-started copy in flight is current and `files_in_flight` counts the rest, and a batched copy waiting for its flush counts as `files_awaiting_sync`, not as current (`executor::current_file_progress_tracks_a_large_file`, `executor::the_oldest_active_copy_is_the_current_file`, `executor::the_current_file_does_not_flicker_under_concurrency`, `executor::current_file_snapshots_stay_consistent_across_pause_and_cancel`, `executor::copies_waiting_for_a_flush_are_syncing_not_current`). The operation manager draws a bar for the job and a line and bar for the current file, at a fixed row height (`operation_manager::current_file_line_names_the_file_and_its_progress`, `operation_manager::a_live_row_keeps_its_height_whatever_the_sample_says`); a BLAKE3 verify shows as "Verifying" (`executor::a_blake3_verify_reports_current_file_progress`). | Met (was **Not met**) |
| FR-OPS-04 | T-5.1.9, T-5.2.3 | All six policies FR-OPS-04 names, each with an engine test (`executor::conflict_policy_…`) and a dialog test; apply-to-all (`sticky_apply_to_all_never_leaks_between_two_separate_jobs`, a property test); side-by-side prompt with on-demand hashes (`hashing_each_side_shows_a_spinner_then_the_correct_blake3_digest`). | Met |
| FR-OPS-05 | T-3.1.5, T-5.1.6, T-5.1.7 | Mode, mtime, xattrs (`executor::copying_preserves_mode_beyond_the_writers_default`, `executor::copying_preserves_mtime_and_xattrs`); hardlink graph (`planner::plans_and_executes_an_rsnapshot_style_hardlinked_pair`, `mover::cross_device_move_preserves_a_hardlinked_pair_and_removes_both_sources`). **Sparse holes are lost on the `copy_file_range` path**, the one taken wherever reflink is unavailable. Measured with the real engine on ext4 and on tmpfs: a 256 MiB file with 8 KiB allocated came out with 256 MiB allocated (`cp` kept it at 8 KiB); content identical. Only the buffered fallback seeks over holes (`probe::sparse_buffered_copy_preserves_holes_and_content`). **ACL and SELinux**: the two tests (`meta::acl_xattr_round_trips_or_is_reported_unsupported`, `meta::selinux_xattr_round_trips_or_is_reported_unsupported`) pass on every branch, and the `getfacl`/`getfattr` corpus T-5.1.6's AC describes does not exist. Metadata that could not be applied is written to stderr, not to the job report. | **Not met** |
| FR-OPS-06 | T-3.1.7, T-5.1.4, T-5.1.5 | Same-filesystem move is one rename (`mover::same_device_directory_move_produces_a_single_rename_step_and_moves_everything`). Ladder: FICLONE, then `copy_file_range`, then buffered (`duet-vfs/src/local/probe.rs`; `probe::accelerated_copy_reports_incremental_progress_via_copy_file_range`, `fs::server_side_copy_on_tmpfs_copies_content`). Reflink is confirmed on this machine's btrfs with `filefrag` (`docs/perf-baseline.md`); its test (`probe::reflink_copy_shares_its_physical_extent_verified_by_filefrag`) returns early in CI, which has no btrfs. | Met |
| FR-OPS-07 | T-3.1.4, T-5.1.2, T-5.2.5, T-10.2.1 | Staging through `.duet-partial-*` (`rw::killed_write_leaves_original_intact_and_partial_marked`), journal (`journal::real_sigkill_produces_a_journal_scan_can_recover`), recovery dialog (`ws::resuming_a_crashed_create_dir_creates_it_and_resolves_the_original_journal`, `ws::discarding_a_crashed_copy_deletes_the_orphaned_partial_and_resolves_the_original_journal`), and the whole data-safety suite. Exception: next section. | Met with exception |

### The two open items named in the gate brief

**T-5.1.10 and EACCES elevation.** Elevation is not a G3 item. It is FR-OPS-13, which `design.md` §6.3 marks P1, and its task is T-9.1.13 (Phase 9, open). T-5.1.10's own AC does not mention it ("injected transient errors retry and succeed; ENOSPC pauses all jobs and surfaces one clear message"); only the row's title does. Today a permission failure is not retried and reaches the job report with a hint that elevation is not available yet (`executor::a_permission_failure_is_not_retried_and_hints_at_elevation`); `helpers/duet-privileged` is a skeleton. T-5.1.10 stays "partial" for a different reason, which is a G3 item: the second half of its AC, "surfaces one clear message", is not met in the UI (FR-OPS-02 above).

**T-5.3.1 and trash interop.** The row traces to FR-CFG-07, which is outside the three requirement families G3 names; the part G3 does name, FR-OPS-01's "delete to trash", is implemented and tested (`deleter::trash_mode_moves_a_file_into_home_trash_and_writes_a_matching_trashinfo`, `ws::confirming_a_trash_delete_moves_the_file_into_the_trash_directory`, and 52 tests of the freedesktop rules in `duet-platform/src/trash.rs`). The live check against other file managers is still not done. It needs a desktop session and writes to the real trash, so it was not run here; it is on the dogfooding checklist. Nautilus is installed on the development machine; Dolphin is not, so the Dolphin half needs a KDE machine or stays open.

## Data-safety clause

### What ran

| Tier | Tests | Result | Where |
|---|---|---|---|
| Ordinary run (`cargo nextest run -p duet-ops --test data_safety`) | 100 at the audit, 104 now | 100 passed on 2 December; 104 passed on 17 December on the merged branch (6 skipped each time: the root-only tier). In CI the same 104 ran inside `build + test`: green on `main`, and 103 of 104 on this PR's second run (50033115049), a timing-dependent test that this PR fixes | Developer machine; CI job `build + test` |
| Root-only (`--run-ignored ignored-only`, loop device and `dm-flakey`) | 6 | 6 passed on PR #83 (run 45058949636) and on `main` (runs 46928853809 and 50031497429); 5 passed and 1 failed on this PR's first run (46937444239), a test race fixed by PR #86 | CI job `data-safety (privileged -- loop device, dm-flakey)` |

The suite runs with `retries = 0` (`.config/nextest.toml`), so a pass is a pass on the first attempt. The root-only tier cannot run on the developer machine (no passwordless sudo); CI runs it on every PR.

### What it covers

From `docs/crash-safety.md` and the suite's modules:

- **`SIGKILL` at every row of the crash-safety table** (`sigkill_matrix.rs`, one test per row: 54 rows over ten `Step` kinds at the audit, 57 over eleven now). `checklist.rs` fails if a row has no test or a test no row.
- **`SIGKILL` at four boundaries of every step of real copy, move and delete plans**, and a second kill during recovery (`sigkill_sweep.rs`, 11 tests at the audit, 12 now).
- **An I/O error or a disconnect at every backend call** (`faults.rs`, 16 tests).
- **Real `EACCES`** (`permissions.rs`, 8), **real `ENOSPC`** on a size-limited tmpfs (`enospc.rs`, 5), **name conflicts on a cross-device move** (`conflicts.rs`, 3).
- **As root in CI** (`privileged.rs`, 6): `ENOSPC` on an ext4 loop device, a journal that cannot be written or fills up, device loss under `dm-error`, and power loss under `dm-flakey` during a cross-device move.

After every fault the suite checks `design.md` §14.4's sentence against an independent model of the plan, then recovers once by resume and once by discard and checks both outcomes. It found thirteen engine defects, three of them data loss; all are fixed and pinned (`docs/crash-safety.md`, "What the suite found").

### What it does not cover

1. **Power loss during a plain copy.** Not a gap in the suite but in the product, and the open decision below.
2. **A remote backend disconnecting mid-transfer.** The disconnect is injected at the VFS trait and by `dm` device loss; no remote backend exists until Phase 7.
3. **Scratch files whose own cleanup fails.** When a step fails for good and its `.duet-partial-*` file cannot be removed either, the file stays, marked, and no later recovery offers to discard it (`known_issues.md`).
4. **Three narrower recovery limits** (`known_issues.md`): a resumed symlink with a relative target is reported as a skip; one unreadable journal fails the whole startup scan; a crash in the microseconds between enqueueing a resumed job and closing the old journal lists both.
5. **The two silent-result gaps found by this audit** (symlinks left out, sparse files filled in). At the audit the suite's model was built from the plan alone, so it could not see what the planner never planned; PR #85 added a check that starts from the tree. It compares content, mode and times, not allocated blocks, so it still does not see a sparse file being filled in. Neither gap loses data: the source is intact in both.
6. **A job killed after its `JobFinished` record is durable but before its report was shown.** The journal then holds a finished job, and startup recovery offers only jobs with work or scratch files left (`RecoveryReport::needs_attention`). Entries the job skipped or failed on are in the journal but are not put in front of the user again. Found while diagnosing the failure in item 4 of "Update, 17 December"; no data is lost. No test covers it (`known_issues.md`).

### T-10.2.1's status

The row was "partial" for three reasons. Reason (1), that the root-only tier had not been shown to pass, is closed: 6 of 6 passed on PR #83 and on `main`, and the one failure since was a test race that PR #86 removed. The ordinary tier's one CI failure (17 December) was also a test's own timing assumption, removed in this PR. Reason (2), no remote backend to disconnect, belongs to Phase 7. Reason (3) is the decision below. The row stays "partial" until (3) is decided.

## The open decision: should a plain copy be `fsync`'d?

**Decided 2026-12-17: option (c), batched durability**, built on `feature/G3-batched-durability` (`PlanOptions::durability`, default `Batched`; `docs/crash-safety.md` "Power loss"; measurements in `docs/perf-baseline.md`). The analysis below is kept as it was written.

Today a plain copy is published by rename without an `fsync`. After a power cut a few seconds after a copy "completed", the destination can exist under its final name with less than its full content while the journal says the step succeeded. The source is untouched, so nothing is lost; it is what `cp` does. A cross-device move is different and already safe: every copy in a plan that removes sources is `fsync`'d before it is published.

The three options from `known_issues.md`: **(a)** accept `cp` semantics and reword FR-OPS-07 and `crash-safety.md` row 4 to say so; **(b)** `fsync` every copy; **(c)** batch: copy a window of files, sync once, then publish and journal the window.

### Measured cost

Harness: `crates/duet-ops/examples/copy_bench.rs`, a real job through the real planner and executor, release build, journal under `$HOME` where production puts it. The `fsync` variants are a local, uncommitted change to `executor.rs` that forces the existing durable-publish path on from an environment variable; "file" syncs each staged copy before the rename, "file + directory" also syncs the destination directory after it, which is what a cross-device move pays today and what option (b) means as written in `known_issues.md`. "Then one `syncfs`" is the time of a single `sync -f` on the destination after the unsynced copy finished: a lower bound for option (c), which would also have to restructure the batch loop.

Machine: 24 cores, 62 GiB RAM. Source on tmpfs unless stated, so reads cost nothing. Destinations: ext4 on a rotating SATA disk (97% full), and btrfs on NVMe under LUKS. Times are seconds, median with the range in brackets; three runs unless stated, variants interleaved.

**10 000 files of 4 KiB (40 MB)**

| Destination | `cp -r` | Duet today (a) | then one `syncfs` (bound for c) | `fsync` file | `fsync` file + directory (b) |
|---|---|---|---|---|---|
| ext4, rotating disk | 0.45 | 1.6 [1.5–1.6], 2 runs | +1.1 | **1164** (19 min 24 s), 1 run | not run |
| btrfs, NVMe | 0.56 | 3.4 [2.5–4.2], 6 runs | +0.1 | 27 [14–28] | **54** [53–56] |
| btrfs, NVMe, source on the same filesystem (reflink) | 0.34 | 3.2 [3.2–4.3] | +0.1 | 28 [27–29] | **53** [53–55] |

**1 000 files of 4 KiB, rotating disk** (the 10 000-file run with a directory sync would have taken about half an hour)

| Destination | `cp -r` | Duet today (a) | then one `syncfs` | `fsync` file | `fsync` file + directory (b) |
|---|---|---|---|---|---|
| ext4, rotating disk | 0.05 | 0.15 [0.14–0.16] | +0.7 | 52 [51–53] | **85** [78–90] |

**1 000 files of 1 MiB (1 GiB)**, two runs each

| Destination | `cp -r` | Duet today (a) | then one `syncfs` | `fsync` file | `fsync` file + directory (b) |
|---|---|---|---|---|---|
| ext4, rotating disk | 0.5 | 0.4 [0.3–0.5] | +15 | 39 [38–40] | **68** [68–68] |
| btrfs, NVMe | 1.1 | 1.3 [1.3–1.3] | +2.1 | 5.6 [5.5–5.6] | **9.3** [7.8–10.8] |

What the numbers say:

- **On a rotating disk an `fsync` per file costs 50 to 115 ms per file, whatever the file's size.** A 10 000-small-file copy goes from 1.6 seconds to over 19 minutes with the file sync alone, about 700 times slower. With the directory sync as well it was 1.6 times slower again at 1 000 files. The per-file cost roughly doubled between 1 000 and 10 000 files, so larger sets are worse than linear here.
- **On NVMe the same change costs about 2.5 ms per file for the file sync and 5 ms with the directory sync**: 10 000 small files go from about 3 seconds to 27 with the file sync and 54 with both, 8 and 16 times slower. Reflink does not help; the cost is the sync, not the data.
- **One sync for the whole set is nearly free for small files** (about a second on the rotating disk, a tenth on NVMe), because the filesystem writes everything in one pass. That is the room option (c) has: the same durability for roughly the unsynced time plus one sync. For 1 GiB of 1 MiB files on the rotating disk, the single sync is 15 s against 39 s and 68 s for the per-file variants; the data has to reach the disk either way.
- **Syncing the file but not the directory is a fourth option the numbers expose.** It halves the cost of (b) and already rules out a short file under its final name: after a power cut the file is either complete under its final name or still under its `.duet-partial-*` name. What it leaves open is a completed step whose file is not yet visible under its final name.
- Unrelated to the decision but visible in every row: with no sync at all, Duet's small-file path takes 3 to 9 times as long as `cp -r`, which is the NFR-07 gap `docs/perf-baseline.md` already records.

Limits of the measurement: one machine; two or three runs per cell and one for the 19-minute cell; the rotating disk is nearly full, which may inflate its figures; and the NVMe unsynced figure varied between 2.5 and 4.2 s across runs, so its ratios are approximate. The orders of magnitude are not in doubt.

The choice is the owner's. The measurement narrows it: (b) as written is not usable on a rotating disk, and costs an order of magnitude on NVMe; (a) costs nothing and needs FR-OPS-07 reworded; (c) is the only option that keeps the wording and the speed, at the price of restructuring the copy loop.

## Dogfooding clause: pending — owner

One full working day with Duet as the only file manager, on a build of the commit recorded below. The criterion is no data loss and no crash. Write down the commit, the date, the hours, and anything that went wrong, and append it to this report.

Exercise these on purpose. The first five are the operations whose defects PR #83 fixed:

1. **Cross-device move with a name conflict, answered Skip.** Move a folder from the home filesystem (btrfs) to `storage_2` (ext4) where one file of the same name already exists at the destination. Answer Skip. The skipped file must still be in the source, and the file that was already at the destination must keep its content, mode and modification time.
2. **Cross-device move with verification on, one file unreadable.** Include a file with `chmod 000` in the set. It must stay in the source and appear in the error report; every other file moves.
3. **Resume after a kill.** Start a cross-device copy of about 10 000 files, `kill -9` Duet within the first second, start it again and choose Resume. The destination must end up equal to the source (`diff -r`), with no `.duet-partial-*` file left and no error or skip in the report. Repeat with a kill near the end.
4. **Discard after a kill.** Same kill, choose Discard. No `.duet-partial-*` file may remain, and the source must be complete.
5. **The recovery dialog with more than one job, and a job that had already failed.** Kill Duet with two jobs running, one of which has already reported an error. Both must be offered at the next start, Inspect must show what is left, and the earlier error must not be lost.
6. **Trash interop (T-5.3.1).** Trash a file in the home directory and one on `storage_2` from Duet. Both must show in Nautilus's Trash with the right original path and restore from there to where they were. Then trash from Nautilus and restore from Duet's trash browser.
7. **Clipboard interop (T-5.3.3).** Copy and cut between Duet and Nautilus in both directions.
8. **The two UAT items `known_issues.md` asks for**: Alt+Tab away during a quick search and confirm the search has ended on return; back and forward history across three directories (it has no automated test).

Know these before starting, so they are not mistaken for new defects, and so nothing is lost to them:

- A fifo, socket or device node is not copied; the job ends "completed with skips" and lists it. (Symlinks are recreated since PR #85. On a build older than that, a copy leaves links out without saying so.)
- Copying a sparse file (a VM image) on ext4 fills it in, and can run the destination out of space.
- If a disk fills during a job, the job shows "Paused" without a reason and queued jobs wait until restart.
- There is no select-by-mask (Num +), and the selection is cleared when a job finishes.

A crash writes a file to `$XDG_STATE_HOME/duet/crashes` (normally `~/.local/state/duet/crashes`); an empty directory at the end of the day is the evidence for "no crash".

## What remains before G3 can pass

| # | Item | Owner |
|---|---|---|
| 1 | ~~Copy and move must not drop symlinks and special files silently (FR-OPS-01).~~ **Done**, PR #85, merged 2026-12-17, with data-safety cases. | — |
| 2 | **Preserve holes on the `copy_file_range` path** (FR-OPS-05), and give ACL and SELinux preservation a test that can fail. | Implementation |
| 3 | **Show the out-of-space pause and let the user lift it** (FR-OPS-02, T-5.1.10's AC). | Implementation |
| 4 | **Selection**: select and unselect by mask with history (FR-SEL-03), Space computes directory size (FR-SEL-02), selection kept across a reread and `restore_selection_after_operation` honoured (FR-SEL-04). | Implementation |
| 5 | ~~**Sorting**: read `sort_directories_first` (and the two settings beside it), and give sorting a keyboard path (FR-NAV-06).~~ **Done**, branch `feature/G3-sorting` (2026-12-17): the settings are read off the UI thread and followed on hot reload; Ctrl+F3..F7 per the CSV (`uncertain`, not hand-verified on TC 11), repeat reverses; palette commands. Remaining gaps in `known_issues.md`. | — |
| 6 | **Smaller P0 clauses**: stacked panel arrangement (FR-NAV-01); ~~current-file progress (FR-OPS-03)~~ (built, `feature/G3-current-file-progress`); queue reordering in the operation manager (FR-OPS-02); select all with same name (FR-SEL-03). Each is either built or moved out of P0 by amending `design.md` §6. That choice changes the requirements baseline, so it is the owner's. | Owner decides; then implementation |
| 7 | **The `fsync` decision** for plain copies (option a, b or c above), then T-10.2.1 can be marked done or reworded. | Owner |
| 8 | **The dogfooding day**, after items 2 to 5, so the day tests the build that will pass the gate. | Owner |
| 9 | **Trash and clipboard interop**, live (items 6 and 7 of the checklist). | Owner |

Not blocking G3, recorded so they are not lost: the "met with exception" rows above (cursor rendering in the inactive panel, the lock-with-directory-changes semantics, the footer's counting, tests for history and for the splitter); live directory watching is built in `duet-index` and not connected to the UI, which the M1 exit demo assumed (*connected 2026-12-18*, branch `feature/G3-live-refresh`: the visible tab of each panel follows outside changes, `panels.auto_refresh`; T-3.2.5 in `task.md`); T-5.1.8's "read-only files prompt" (since closed for selected files; files inside a selected directory are still not asked about); the F5 dialog's default conflict policy may never apply because a live resolver is always consulted first (seen by reading, not confirmed by a test); and Duet's small-file copy path is 3 to 6 times slower than `cp -r` before any `fsync` is added (NFR-07 asks for at least 80% of `cp -a`).

## Status cells corrected in `task.md`

| Row | Was | Now |
|---|---|---|
| T-10.2.1 | partial, three reasons | partial, two reasons: (1) closed, root-only tier passed in CI; measured `fsync` cost referenced |
| T-4.2.3 | done | partial: select and unselect by mask, mask history, same-name, and Space's directory size are missing |
| T-5.1.10 | partial (elevation stubbed) | partial: the out-of-space message is missing in the UI; elevation is FR-OPS-13 (P1), T-9.1.13 |
| T-3.2.5, T-3.2.8 | done | done, with a note: the service is not used by the UI (and the size cache is not persisted) |
| T-4.1.4, T-4.2.4, T-4.2.7, T-4.3.2 | done | done, with the deviation found here |
| T-5.1.4, T-5.1.8, T-5.1.11, T-5.2.2 | done | done, with the deviation found here |
| T-5.1.1 | done | (note dropped on merging `main`: PR #85 fixed the gap and rewrote the cell) |

The user-visible ones are also in `documentation/known_issues.md` under "G3 audit".

## State of CI and the local gate

Local gate on this branch after merging `main` at `630e556` and fixing the test (17 December), all green: `cargo build`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo fmt --all --check`; `cargo nextest run --workspace` (1196 passed, 10 skipped: the 1195 of `main` plus one unit test added here; 1171 and 10 on 2 December); `scripts/check-gpui-isolation.sh`; `scripts/check-gpui-component-facade.sh`; `cargo deny check`; `cargo test --workspace --doc`. No smoke run of the binary: this branch changes documents, one test fixture and the lock file, nothing the binary runs.

CI history that matters for the gate:

- PR #83's run was green on all eight checks.
- This PR's first run (2 December) failed one check, the root-only data-safety test described under "Update, 17 December". PR #86 fixed it.
- This PR's second run (17 December, run 50033115049) passed seven checks, the root-only tier among them, and failed `build + test` on the one timing-dependent test described in item 4 of the same section. The fix is in this PR.
- `cargo-deny` has failed on `main` twice for reasons outside the repository: on 2 December because `pin-project-lite` 0.2.17 was yanked (fixed on `main` by #85 and #86), and on 17 December because three advisories were published against `serde_json` 1.0.151 (RUSTSEC-2026-0649, -0650, -0659) and `serde` 1.0.229 was yanked. PR #88 moved `main` to `serde_json` 1.0.157 and `serde` 1.0.230 the same day; this branch had made the identical lock-file change, so the two agree. `main` has been green on all eight checks since (runs 50041574039 and 50044415838).
