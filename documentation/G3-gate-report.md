# G3 Gate Report — Alpha (M2, end of Phase 5)

| Field | Value |
|---|---|
| Document ID | DUET-G3-001 |
| Gate | G3 (`design.md` approval gates table; `task.md` Phase 5 exit criteria) |
| Audited | `main` at `052a0dc` (PR #83 merged 2026-12-02) |
| Updated | 2026-12-17, against `main` at `c88342e` (PRs #85 and #86 merged); branch since merged with `main` at `630e556` (#87, #88: no engine change); see "Update, 17 December" |
| Updated | 2026-12-18, against `main` at `7169cf9` (PRs #89 to #99 merged), then merged with `main` at `5f062ac` (PR #100, live refresh) and `c3f78d7` (PR #101, locked tabs); see "Update, 18 December" |
| Covers | Phase 5 (T-5.1.1 … T-5.3.8), T-10.2.1 (brought forward), and the Phase 3/4 rows that trace to FR-NAV / FR-SEL P0 |
| Date | 2026-12-02 |
| Status | **Passed** — owner, 2026-12-23 |

## Decision: **Passed** (owner, 2026-12-23)

After the UAT rounds of 18–22 December and the fixes they produced (PRs #102–#109), the owner wrote on 2026-12-23: "fix the GNOME title bar too, other than that everything works great, copying looks fine", and asked to continue with the roadmap. Phase 6 starts from here. The GNOME title-bar item is addressed in the PR that records this; the owner's check on GNOME is pending. Record fields the owner did not report are left blank. Decisions D1–D11 were not individually confirmed; none was reversed.

### As audited before UAT

Gate G3's exit criteria (`task.md`, Phase 5): *"all FR-OPS P0 and FR-NAV/SEL P0 complete; the data-safety suite (T-10.2.1, brought forward and run continuously from T-5.1.2 onward) passes 100%; a full day of dogfooding as the author's only file manager produces no data loss and no crash."*

| Clause | Status |
|---|---|
| All FR-OPS P0 and FR-NAV/SEL P0 complete | **Met.** Of the 20 P0 requirements, 12 are met and 8 are met with an exception; none is not met. The last missing clause, FR-NAV-03's "locked with directory changes allowed, matching TC semantics", was closed by PR #101 (merged 2026-12-18 as `c3f78d7`); the other 19 verdicts were taken on `main` at `7169cf9`, and PRs #100 and #101 change none of them. No silent wrong result remains: the sparse-file gap is closed (PR #89). Counts on 2 December: 4, 7, 9; on 17 December: 4, 8, 8; on `7169cf9`: 11, 8, 1. See "Requirement audit". |
| The data-safety suite passes 100% | **Met.** On `main` at `7169cf9` (run 50183874028): the ordinary tier, 115 tests covering among other things the 61 rows of `docs/crash-safety.md`, passes inside `build + test`; the root-only tier passes 10 of 10 in CI's `data-safety (privileged)` job, among them the three power-loss and writeback cases of batched durability (PR #94) and the bind-mount same-file case (PR #91). No retries. The `fsync` exception is closed by option (c), batched durability (PR #94). |
| A full day of dogfooding produces no data loss and no crash | **Pending — owner.** Not started. The "Owner UAT checklist" below is the day's script. |

What remains is owner work: the UAT day and confirming the decisions the main session took under delegation (listed below). Phase 6 has not been started; its entry criterion is "G3 passed". Its plan is in `documentation/phase-6-plan.md`.

## Update, 18 December

Between 17 and 18 December the remaining implementation items of "What remains before G3 can pass" were built, each on its own branch off `main`, reviewed (`rust-reviewer`, plus `safety-auditor` where files are written and `ux-reviewer` where something user-visible changed) and merged by the owner. Each clause below was re-checked against the code and tests on `main` at `7169cf9`, not only against the PR text.

| PR | Merged | Closes | Evidence on `main` |
|---|---|---|---|
| #89 | 2026-12-17 | Item 2: FR-OPS-05 sparse holes; ACL test that can fail; T-5.1.4, T-5.1.6 | The `copy_file_range` rung copies `SEEK_DATA`/`SEEK_HOLE` extents only (`probe::copy_file_range_rung_preserves_holes`, `sigkill_sweep::sparse_copy_keeps_holes`, which compares allocated blocks); `executor::copying_preserves_a_posix_acl` cannot skip in CI (`DUET_REQUIRE_XATTRS=1`); a read-only file with a `user.` xattr now copies (`executor::copying_a_read_only_file_keeps_its_xattrs`). SELinux remains unverified (no SELinux machine). |
| #90 | 2026-12-17 | Item 3: FR-OPS-02 out-of-space notice and queue release; item 6: queue reordering; T-5.1.10, T-5.2.2 | `ws::space_pause_shows_notice_and_resume_queue_restarts_queued_jobs` (notice names the full filesystem's mount point, Shift+R resumes); `ws::operation_manager_reorders_waiting_jobs_and_refuses_a_started_one` (Ctrl+Up/Down); `queue::move_queued_swaps_one_neighbour_across_mixed_priorities`. `QueueManager` starts jobs on its own runtime, so the UI thread does no journal I/O. |
| #91 | 2026-12-17 | "Not blocking" note: the F5/F6 conflict choice never applied; T-5.2.1, FR-OPS-04 | `ws::f5_with_overwrite_chosen_overwrites_without_a_prompt`, `ws::f5_with_ask_still_prompts`. Found in review and fixed: copying or moving an entry onto itself (same path, hard link, bind mount) is refused by `(dev, ino)` (`privileged::bind_mount_move_of_a_file_onto_itself_is_refused_and_loses_nothing`); before, F6 + Overwrite through a bind mount deleted the only copy. |
| #92 | 2026-12-17 | Item 4a: FR-SEL-03 select/unselect by mask, mask history, same name; FR-SEL-05 footer counts; T-4.2.3 | Select group / Unselect group dialog with history in `$XDG_STATE_HOME/duet/mask_history.toml`; keypad chords per the decisions below, tested with real keystrokes; matching runs on the core runtime (1M names: 26–75 ms). Footer "n of m files [and d of D directories] selected, x of y" (`ws::panel_footer_text_*`). |
| #93 | 2026-12-17 | T-5.1.8 "read-only files prompt" (selected files) | `permissions::a_skipped_write_protected_file_stays_intact_and_delete_all_removes_it`, UI tests for Enter/Alt+D/Esc. Files inside a selected directory are not asked about (`known_issues.md`). |
| #94 | 2026-12-17 | Item 7: the `fsync` decision, option (c); FR-OPS-07; T-10.2.1 | `durability.rs`; `CopyFile` rows 4a/4b/6a (table 61 rows); root-only `dm_flakey_power_loss_mid_plain_copy_never_leaves_a_short_file_under_its_final_name`, `loop_device_enospc_at_writeback_surfaces_at_the_window_flush_and_publishes_no_short_copy`, `dm_flakey_a_writeback_error_reported_to_another_flush_still_fails_the_copy`, all passing in CI on #94 (run 50128969594) and on `main`. 10 000 × 4 KiB: rotating ext4 6.4 s unsynced, 8.2 s batched; NVMe btrfs 5.4 s and 5.2 s (`docs/perf-baseline.md`). |
| #95 | 2026-12-17 | Item 6: FR-NAV-01 stacked arrangement; fold-ins FR-NAV-02 inactive cursor, FR-NAV-08 history test; T-4.1.4, T-4.2.7, T-4.3.1 | `ws::toggle_horizontal_split_stacks_the_panels_and_survives_a_restart`, `ws::keyboard_splitter_resize_works_side_by_side_and_stacked`, `ws::only_the_active_panel_fills_its_cursor`, `theme::inactive_cursor_frame_is_visible_in_both_built_in_themes`, `ws::history_back_forward_across_three_dirs`. Also restored TC's Ctrl+Left/Right transfer and fixed a pre-existing config loss (`duet_config::SettingsWriter` never rewrites a `settings.toml` it cannot parse). |
| #96 | 2026-12-17 | Item 5: FR-NAV-06 sort settings and keyboard sorting; T-4.2.4 | `pn::sort_settings_are_honoured_on_load_and_followed_when_they_change`, `pn::ctrl_f3_sorts_by_name_and_repeat_reverses`; ties break on the name, so order is deterministic. Measured gap: a 1M-entry name sort takes 0.62–0.76 s on the UI thread against T-3.2.2's 400 ms; T-3.2.2 is reopened as partial and the follow-up is in `documentation/backlog.md`. |
| #97 | 2026-12-17 | Item 4b: FR-SEL-02 Space computes a directory's size; FR-SEL-04 selection kept across a reread, `restore_selection_after_operation` honoured; T-3.2.4, T-3.2.8, T-4.2.3 | `ws::space_on_a_directory_shows_its_computed_size`, `ws::esc_cancels_a_directory_size_walk`, `ws::reread_keeps_surviving_selection`, `ws::post_job_reread_drops_the_selection_when_restore_is_off`. F2 and Ctrl+R reread (TC). The size cache is not persisted (T-3.2.8 deviation). |
| #98 | 2026-12-17 | Item 6: FR-OPS-03 current-file progress; T-5.1.11, T-5.2.2 | `executor::current_file_progress_tracks_a_large_file`, `executor::the_oldest_active_copy_is_the_current_file`, `operation_manager::current_file_line_names_the_file_and_its_progress`. |
| #99 | 2026-12-18 | Not a gate item: removes UI-thread config reads at startup (CLAUDE.md "the UI thread does no I/O") | `StartupConfig::load` reads every startup document once before the window opens; `duet_config::guard` panics in debug builds on config I/O from the UI thread, and every workspace test runs with it armed (`ws::startup_config_reaches_the_workspace_with_the_ui_thread_guard_armed`). What is left is in `known_issues.md`, "UI-thread I/O left after the startup-config change". |
| #100 | 2026-12-18 | "Not blocking" note: live directory watching not connected to the UI; T-3.2.5 to T-3.2.8 | The visible tab of each panel follows outside changes (`panels.auto_refresh`, default on), keeping selection, cursor and computed sizes; a deleted shown directory moves the panel up. Deviations in `known_issues.md`, "T-3.2.5: what live refresh does not do". FR-SEL-04 does not depend on it: its "refreshes" clause is met by the reread of #97. |
| #101 | 2026-12-18 | FR-NAV-03 "locked with directory changes allowed" (re-graded not met on `7169cf9`); T-4.3.2 | Three exclusive lock states (unlocked, `[L]`, `[L+]`); an `[L+]` tab navigates in place, keeps its locked directory and returns to it when left for another tab, on a click on its active header, on `Ctrl+\`, on `tab.goto_locked_dir` and after a restart (`pn::dir_change_locked_tab_navigates_in_place`, `pn::dir_change_locked_tab_returns_to_its_base_when_left`, `pn::dir_change_locked_tab_returns_on_click_command_and_root_key`, `pn::dir_change_locked_tab_restores_at_its_base`, `pn::a_vanished_locked_directory_moves_the_base_up`); the 20-tab AC by `pn::twenty_tabs_restore_through_a_snapshot`. The start-up rule was confirmed by the owner on 2026-12-18 and stays as is: an `[L+]` tab is saved at its locked directory, and if that directory is missing at start-up the tab is dropped from the session like any other tab (`resolve_panel_session`); a tab that is open when its locked directory vanishes walks up and takes the nearest listable folder as its new base. Differences from TC in `known_issues.md`. |

Net effect on the audit: FR-NAV-01, -02, -06, -08, FR-SEL-02 to -05 and FR-OPS-02, -03, -05 change verdict, and FR-NAV-03, re-graded not met on `7169cf9` without a code change, is closed by #101 (Summary below); the P0 count goes from 4 met, 8 with an exception and 8 not met (17 December) to 11, 8 and 1 on `7169cf9`, and to 12, 8 and 0 with #101; the data-safety clause loses its exception; the `fsync` decision is taken. CI on `main` at `7169cf9` (run 50183874028) is green on all eight checks: 1449 tests passed and 14 skipped in `build + test`, 10 of 10 in the root-only tier.

## Decisions taken under delegation

The owner delegated these decisions to the main session for the 17–18 December work. Each was taken so the work could proceed and is recorded here **for the owner to confirm at UAT**; any of them can be reversed with a small change.

| # | Decision | Where it is recorded | Owner to confirm |
|---|---|---|---|
| D1 | **`fsync` for plain copies: option (c), batched durability** (default `Batched`; cross-device moves stay `PerFile`; `operations.copy_durability` exists but the F5 dialog does not read it yet) | PR #94; "The open decision" below; `docs/crash-safety.md` "Power loss" | ☐ |
| D2 | **Build all four smaller P0 clauses rather than amend `design.md` §6**: stacked panels (#95), current-file progress (#98), queue reordering (#90), select same name (#92) | item 6 of "What remains" | ☐ |
| D3 | **TC 11 keypad parity**: Num + / Num − select / unselect group, Shift+Num + with directories, Alt+Num + / Alt+Num − same extension; top-row + / − open the dialog when no quick search runs. The Alt and Shift chords are from recollection, not checked against a running TC 11 | PR #92; design.md Appendix A.4, A.5 | ☐ |
| D4 | **Alt+Shift+Num + for "select all with same name"**, Duet's own key (TC 11 has none) | design.md Appendix A.4 | ☐ |
| D5 | **Ctrl+F3 to Ctrl+F7 sort keys kept** although stock KDE Plasma and Xfce take Ctrl+F3/F4 (and possibly all of Ctrl+F1–F12 on Xfce) for desktop switching; marked `uncertain` | PR #96; design.md Appendix A.3; `known_issues.md` "FR-NAV-06: what sorting does not do yet" | ☐ |
| D6 | **Ctrl+Left / Ctrl+Right restored to TC's transfer** (`cm_TransferLeft/Right`); splitter resize moved to Ctrl+Shift+Left/Right (Up/Down when stacked) | PR #95; design.md Appendix A.4, A.6.4 | ☐ |
| D7 | **F2 and Ctrl+R reread the panel** (TC parity) | PR #97; `docs/keymap-tc.csv` | ☐ |
| D8 | **Space does not move the cursor** (it toggles in place and, on a directory it selects, computes the size; Insert advances) | PR #97; T-4.2.3 | ☐ |
| D9 | **Phase 6: RAR is read through an external tool** (`7z`/`7zz`/`unrar`/`bsdtar`, sandboxed, optional at run time, nothing bundled) | `documentation/phase-6-plan.md` | ☐ |
| D10 | **Phase 6: `deny.toml` licence exception for `bzip2-1.0.6`** (a permissive licence) | `documentation/phase-6-plan.md` | ☐ |
| D11 | **Phase 6: T-6.1.7's 24 h fuzz AC** is met by CI smoke runs per target plus a local campaign at `nice 19` (at least 2 h per target), recorded as a deviation; the 72 h per target stays with T-10.2.2 | `documentation/phase-6-plan.md` | ☐ |

## Update, 17 December

The audit below describes `main` as it was on 2 December. Four things have changed since, and the tables are marked where they are affected.

1. **FR-OPS-01's gap is closed** (PR #85, merged 2026-12-17). A copy or move now recreates each symlink with its own text and reports each fifo, socket or device node as a skip. Re-checked with the real engine on the merged code: a directory holding a relative link, a dangling link and a fifo came out with both links intact and `skipped=1`; a symlink selected on its own is copied as a link. What copy and move still do not carry over is recorded in `known_issues.md` ("FR-OPS-01: what a copy or move does not carry over, and says so"). FR-OPS-01 moves from "Not met" to "Met with exception".
2. **One root-only data-safety test failed on this PR's first CI run** (2 December, run 46937444239): `privileged::dm_error_device_disappearing_mid_move_loses_no_file`. This PR changed only documents and the lock file. PR #86 traced it to the test: it created the destination directory on the device and never synced it, so cutting the device could lose the directory before the job began. The test now syncs its fixture first and gained a case where the device is gone before the job starts. That diagnosis comes from the log and the code; the tier cannot be run on the developer machine. The tier has passed on `main` since (run 50031497429). The suite's rule is "no flaky annotations", and none was added: the race was removed.
3. **The suite grew** with #85: 104 tests in the ordinary run (was 100) over 57 rows of `docs/crash-safety.md` (was 54), and a check that starts from the tree, not from the plan (`model::check_carried_over`), so an entry the planner never planned is now caught.
4. **One ordinary data-safety test failed on this PR's second CI run** (17 December, run 50033115049): `sigkill_matrix::skip_sigkill_after_completion_record_resume_reports_the_entry_again`, a row #85 added. It had passed locally and on `main`. Reproduced on the developer machine: 77 failures in 960 runs with sixteen copies running at once, always the same assertion; 1 in 340 with the machine idle. The cause is in the test. Its job was a single `Skip`, whose `Completion` is not awaited, with `JobFinished` queued right behind it; the journal writer commits whatever is queued when it wakes, so the two records sometimes shared one `write`+`fsync`. Killed "after the `Completion` is durable", the job was then already finished, and the test asserted that it was interrupted. The engine did what `docs/crash-safety.md` says in both cases; nothing was lost or left half-done. This PR gives the row a fixture in which a step is still owed after the `Skip` (a `Symlink`, whose `Intent` is awaited), so `JobFinished` cannot be queued before the crash point fires: 0 failures in 2000 runs under the same load, and the whole ordinary tier then passed six times in a row with 32 test threads (104 of 104 each time). The other tests that assert "this job is interrupted" were read for the same assumption and do not make it: each dies at a record that is awaited, or before `JobFinished` is written, or at a record that is not awaited but is followed by a step whose `Intent` is (the failed-`Verify` row, which now says so in a comment). An independent review of the fix confirmed this site by site. Because the row no longer runs a job that is only a `Skip`, a unit test in `journal.rs` (`scan_offers_an_unfinished_job_whose_only_step_was_skipped`) now pins that case without a process to race: `Skipped` recorded, no `JobFinished`, the job is offered for recovery. `docs/crash-safety.md` explains the fixture under the `Skip` table. No retry and no "flaky" annotation was added.

Still open on the merged code, re-checked: the sparse-file gap (4 KiB allocated became 256 MiB), no out-of-space message or queue release in the UI, no select by mask. The decision stays **Not yet**. (All three closed since: "Update, 18 December".)

## How this audit was done

Every FR-NAV, FR-SEL and FR-OPS requirement marked P0 in `design.md` §6 was broken into its clauses. For each clause the audit looked for the WBS rows that trace to it, the code that implements it, and a test that would fail if it broke. Three read-only passes over the code produced the first findings; each finding that changes a verdict was then re-checked directly, either by reading the cited code or, for the two silent-result gaps, by running the real planner and executor (`crates/duet-ops/examples/copy_bench.rs`) against real files. Every test named below was confirmed to exist in the file it is attributed to.

A clause counts as **Met** only if it is implemented and a test covers it. **Met with exception** means it works but is untested, or works with a recorded limitation. **Not met** means at least one clause of the requirement is not implemented or does not work.

Where a requirement's text is ambiguous the reading is stated. FR-NAV-04 is marked "P0/P1"; `docs/acceptance-sketches.md` defines its P0 half as Full and Tree, and that is the half audited.

## Requirement audit

### Summary

Verdicts as of 2026-12-18, `main` at `7169cf9`. The "2 December" column is the original audit. The per-family tables after this one keep the 2 December evidence and add what changed since.

| Requirement | 2 December | 18 December | The gap now, if any |
|---|---|---|---|
| FR-NAV-01 two panels, splitter | **Not met** | Met with exception | Stacked arrangement built (#95). Drag resize and DPI change have no automated test (manual checks) |
| FR-NAV-02 active and target panel | Met with exception | Met | Inactive panel's cursor is a `cursor_inactive` frame, tested (#95) |
| FR-NAV-03 tabs, locked tabs | Met with exception | Met | Re-graded not met on `7169cf9` (the "locked with directory changes allowed" flag had no behaviour); closed by #101: TC's three lock states, return to the base directory, 20-tab restore tested. Differences from TC recorded in `known_issues.md` |
| FR-NAV-04 view modes (Full, Tree) | Met with exception | Met with exception | Recorded deviations only (Tree has no selection or quick search) |
| FR-NAV-06 sorting | **Not met** | Met with exception | Settings read and followed, Ctrl+F3–F7 (#96). Collation is ICU's root locale, not the user's; a 1M-entry re-sort takes 0.62–0.76 s on the UI thread (T-3.2.2) |
| FR-NAV-07 quick search and filter | Met | Met | |
| FR-NAV-08 history, hotlist | Met with exception | Met | Back/forward tested (#95) |
| FR-NAV-13 fuzzy quick search | Met with exception | Met with exception | Focus-loss exit unverified (recorded; UAT step); nearest-to-cursor tie-break has no test |
| FR-SEL-01 cursor and selection | Met | Met | |
| FR-SEL-02 Insert, Space | **Not met** | Met | Space computes a directory's size (#97) |
| FR-SEL-03 mask selection | **Not met** | Met | Mask dialogs, history, same name (#92); TC differences recorded in `known_issues.md` |
| FR-SEL-04 selection persistence | **Not met** | Met | A reread keeps the selection; the restore setting is read (#97). Live refresh keeps it too (#100) |
| FR-SEL-05 footer statistics | Met with exception | Met | Counting fixed and footer text tested (#92) |
| FR-OPS-01 copy, move, delete, links | Met with exception | Met with exception | Special files are reported, not copied; the write-protected prompt covers selected files only (#93) |
| FR-OPS-02 background queue | **Not met** | Met with exception | Reordering and the out-of-space notice built (#90). On btrfs the notice may name a subvolume's root; a real disk filling up is a UAT step |
| FR-OPS-03 progress and ETA | **Not met** | Met | Current-file progress (#98); with several copies in flight the oldest-started is "current" |
| FR-OPS-04 conflict resolution | Met | Met | The F5/F6 choice now applies (#91); paste and drag-and-drop always ask |
| FR-OPS-05 metadata preservation | **Not met** | Met with exception | Holes kept, ACL test cannot skip in CI (#89). SELinux label preservation unverified (no SELinux machine); metadata that could not be applied goes to stderr, not the job report |
| FR-OPS-06 copy strategy | Met | Met | |
| FR-OPS-07 crash safety | Met with exception | Met with exception | Power loss closed by batched durability (#94). Symlinks, hard links and final metadata are not flushed on their own (`known_issues.md`) |

**Count on 18 December: 12 met, 8 met with an exception, 0 not met** (11, 8, 1 on `7169cf9`, before #101 closed FR-NAV-03).

Two verdicts were judgement calls. FR-NAV-03 was graded more strictly on `7169cf9` than on 2 December, although its code had not changed; #101 then built the missing behaviour, so the stricter reading no longer matters. FR-NAV-06's "locale-aware collation" is counted as an exception, not a missing clause: collation follows the Unicode Collation Algorithm's root order, which is locale-aware in kind but not tailored to the user's locale.

Paths below are relative to `crates/`. `ws::` is a test in `duet-ui/src/workspace.rs`, `pn::` in `duet-ui/src/panel.rs`, `ft::` in `duet-ui/src/file_table.rs`.

### FR-NAV

| ID | WBS rows | Evidence | Verdict |
|---|---|---|---|
| FR-NAV-01 | T-4.1.4 | Two panels in one horizontal splitter (`duet-ui/src/workspace.rs`, `h_resizable("workspace-splitter")`); drag and Ctrl+Left/Right resize; ratio saved to `settings.toml` `panels.splitter_ratio` (`ws::splitter_ratio_round_trips_through_settings_toml_from_a_fresh_install`). **Stacked arrangement does not exist**: `panel.toggle_horizontal_split` is listed in `docs/commands.md` but nothing dispatches it. Drag and keyboard resize have no test. **Since closed by PR #95**: `panel.toggle_horizontal_split` stacks the panels and the choice survives a restart (`ws::toggle_horizontal_split_stacks_the_panels_and_survives_a_restart`); keyboard resize is Ctrl+Shift+arrows in both arrangements (`ws::keyboard_splitter_resize_works_side_by_side_and_stacked`). Drag resize and DPI change are still manual checks. | Met with exception (was **Not met**) |
| FR-NAV-02 | T-4.2.7 | The active panel is derived from focus and gets a header treatment. The cursor row uses `cursor_bg` in both panels regardless of focus (`file_table.rs`, the row and cell renderers), so "indicated by cursor rendering" does not hold. Tab switches panels. No test asserts any of it. **Since closed by PR #95**: the target panel draws its cursor as a frame in the `cursor_inactive` token (`ws::only_the_active_panel_fills_its_cursor`, `theme::inactive_cursor_frame_is_visible_in_both_built_in_themes`). | Met (was Met with exception) |
| FR-NAV-03 | T-4.3.2 | Tabs: `pn::new_tab_duplicates_active_dir_and_becomes_active`. Locked: `pn::locked_tab_navigation_opens_a_new_unlocked_tab_instead`. Persistence: `duet-config` `session::round_trips_through_save_and_load`, restored in pieces. "Locked with directory changes allowed" sets a flag (`pn::toggle_lock_and_lock_dir_change_semantics`) but the tab then behaves as an unlocked tab; there is no base directory to return to, which is the TC behaviour the requirement names. No test restores 20 tabs through a restart (the T-4.3.2 AC). **Re-graded 18 December** with no code change: the flag's behaviour is a clause of the requirement and it is not implemented, which is this report's definition of "Not met". **Since closed by PR #101**: an `[L+]` tab navigates in place and returns to its locked directory when left, on a header click, `Ctrl+\`, `tab.goto_locked_dir` and a restart (`pn::dir_change_locked_tab_returns_to_its_base_when_left`, `pn::dir_change_locked_tab_restores_at_its_base`); 20 tabs restore (`pn::twenty_tabs_restore_through_a_snapshot`). A locked directory missing at start-up drops the tab, like any tab (owner-confirmed 2026-12-18). | Met (was Met with exception, then **Not met** on `7169cf9`) |
| FR-NAV-04 | T-4.2.5 | Full and Tree render and persist per tab (`ws::view_mode_keys_switch_render_inherit_and_persist`, `ws::tree_mode_reveals_the_directory_and_enter_navigates_back_to_the_list`). Recorded in `known_issues.md`: Tree has no selection or quick search; Thumbnails show type icons. | Met with exception |
| FR-NAV-06 | T-3.2.2, T-4.2.4 | Sort by any column, both directions, natural numeric order and ICU collation are in `duet-index/src/sort.rs` (`natural_numeric_orders_file2_before_file10`, `unicode_collation_corpus_orders_by_base_letter_not_code_point`, `dirs_first_holds_regardless_of_direction`). **"Directories-first policy configurable" does not hold**: `panels.sort_directories_first`, `natural_sort` and `case_sensitive_sort` are in the settings schema and are read nowhere; `DirectoryModel::set_dirs_first` has no caller. Sorting is reachable only by clicking a column header; no `sort.*` command is dispatched and no key is bound, so Brief and Thumbnails, which have no header, cannot be re-sorted. Collation uses the ICU root locale, not the user's. **Since closed by PR #96**: the three settings are read off the UI thread and followed on hot reload (`pn::sort_settings_are_honoured_on_load_and_followed_when_they_change`); Ctrl+F3 to Ctrl+F7 sort in every view mode and the commands are in the palette (`pn::ctrl_f3_sorts_by_name_and_repeat_reverses`). Still: root-locale collation, and a 1M-entry re-sort on the UI thread over T-3.2.2's budget. | Met with exception (was **Not met**) |
| FR-NAV-07 | T-3.2.3, T-4.3.3 | `pn::typing_in_jump_mode_moves_the_cursor_to_the_best_fuzzy_match`, `pn::ctrl_p_starts_filter_mode_and_narrows_the_listing`, `duet-index` `model::changing_sort_reapplies_the_active_filter`. | Met |
| FR-NAV-08 | T-4.3.1, T-4.3.5 | History per tab is implemented (Alt+Left/Right, `file_table.rs` `navigate_history_back`/`_forward`) and **has no test**. Hotlist: `ws::confirming_a_hotlist_entry_navigates_the_target_panel_and_closes`, `ws::hotlist_entries_persist_to_a_real_hotlist_toml_file`. **Since closed by PR #95**: `ws::history_back_forward_across_three_dirs`. | Met (was Met with exception) |
| FR-NAV-13 | T-4.3.3 | `pn::escape_exits_the_quick_search_regime`, `pn::idle_timeout_exits_the_quick_search_regime`, `pn::arrow_key_exits_jump_mode_but_not_filter_mode`, `pn::mouse_click_exits_the_quick_search_regime`, `ft::quick_search_indicator_text_shows_jump_ordinal`. The focus-loss exit is wired but unverified (`known_issues.md`). The nearest-to-cursor tie-break and a non-contiguous subsequence match have no test. | Met with exception |

### FR-SEL

| ID | WBS rows | Evidence | Verdict |
|---|---|---|---|
| FR-SEL-01 | T-3.2.4, T-4.2.2 | Selection is a `RoaringBitmap` of entry ids, the cursor a separate id (`duet-index/src/model.rs`; `selection_keyed_by_entry_id_survives_reorder`). | Met |
| FR-SEL-02 | T-4.2.3, T-3.2.8 | Insert toggles and advances (`ws::copy_and_cut_paste_between_panels_through_the_clipboard` dispatches it twice and checks the cursor). Space toggles (`ft::toggle_cursor_selection_toggles_only_the_cursor_entry`). **Space does not compute the directory size**: the code says so (`file_table.rs`, the comment above `toggle_cursor_selection`: "deferred"). `duet-index`'s `DirSizeService` exists and is tested (`computes_total_size_of_a_small_tree`) but nothing in `duet-ui` calls it, and its cache is an in-memory map, not persisted as the T-3.2.8 row says. **Since closed by PR #97**: Space on a directory selects it and computes its size on a per-panel worker (`ws::space_on_a_directory_shows_its_computed_size`, `ws::esc_cancels_a_directory_size_walk`). The cache is still not persisted (T-3.2.8). | Met (was **Not met**) |
| FR-SEL-03 | T-4.2.3 | Invert, select all, deselect all and same-extension work (`ft::invert_selection_flips_every_visible_entry`, `ft::select_all_and_deselect_all`, `ft::select_same_extension_matches_only_the_cursor_entrys_extension`). **Select by mask, unselect by mask, mask history and select-same-name are not implemented**: `sel.by_mask` and `unsel.by_mask` exist only as catalogue ids; Num + and Num − are unbound; the comment above the selection actions in `file_table.rs` records the omission. T-4.2.3's AC is "every FR-SEL command is bound, works". The M1 exit demo ("select 100k files by mask") cannot be performed. **Since closed by PR #92**: Num + / Num − open Select group / Unselect group with history, Alt+Num ± select same extension, Alt+Shift+Num + same name, all tested with real keystrokes. | Met (was **Not met**) |
| FR-SEL-04 | T-3.2.4 | Survives a sort change (`model::selecting_500k_then_resorting_preserves_the_exact_set_by_id`). **Does not survive a refresh**: the only refresh in the product is the reread after a job finishes (`FileTable::reread_current_dir`), which loads a fresh model and drops the selection. `selection.restore_selection_after_operation` is in the schema and read nowhere. Related: `duet-index`'s watcher (T-3.2.5) is not connected to the UI and `DirectoryModel::apply_diff` is `todo!()`, so a panel does not show external changes until Duet itself runs a job or the user navigates. **Since closed by PR #97**: a reread keeps the selection of entries that still exist, and the post-job reread follows `restore_selection_after_operation` (`ws::reread_keeps_surviving_selection`, `ws::post_job_reread_drops_the_selection_when_restore_is_off`). Since PR #100 a live refresh keeps it too. | Met (was **Not met**) |
| FR-SEL-05 | T-3.2.4, T-4.2.3 | Statistics are kept incrementally (`model::selection_stats_track_count_and_bytes_incrementally`); the footer text is built in `workspace.rs` `panel_footer_text` and has no test. By reading: "m files" counts directories too, and a selected directory adds its own inode size to x while y leaves directories out, so x can exceed y. **Since closed by PR #92**: files and directories are counted apart, no byte figure includes an inode size, and the text is tested (`ws::panel_footer_text_*`). | Met (was Met with exception) |

### FR-OPS

| ID | WBS rows | Evidence | Verdict |
|---|---|---|---|
| FR-OPS-01 | T-5.1.1, T-5.1.5, T-5.1.8, T-5.2.1, T-5.2.6, T-5.2.7 | Each verb has an engine test and an end-to-end UI test: copy (`ws::f5_copy_end_to_end_copies_a_real_file_to_the_other_panels_directory`), move (`ws::f6_move_end_to_end_refreshes_both_panels_without_manual_renavigation`, `mover::cross_device_move_copies_then_removes_the_entire_source_tree`), rename, mkdir, trash, permanent delete, symlink, hardlink (`ws::confirming_…` for each). **As audited, copy and move left out symlinks, fifos, sockets and device nodes, and said nothing.** Measured with the real engine at `052a0dc`: copying a directory holding a symlink produces the directory without the link, `errors=0, skipped=0`; copying a symlink selected on its own copies nothing and reports success. The planner documented the cut (`duet-ops/src/planner.rs` module comment, and a test that asserted it) from before `Step::Symlink` existed. A same-device move of a directory is one rename and carries its links; a move of a symlink selected on its own does nothing; a cross-device move leaves the links behind in the source (by reading: the source directory's `EmptyDir` removal then fails and is reported). Also: T-5.1.8's AC "read-only files prompt" is not met; the failure goes to the error report (`deleter::a_permission_denied_removal_surfaces_as_a_real_failure`). **Since closed for selected files** (branch `feature/G3-delete-write-protected`): a permanent delete asks before removing a selected write-protected file, as `rm` does (`deleter::write_protected_targets_names_only_the_write_protected_files`, `permissions::a_skipped_write_protected_file_stays_intact_and_delete_all_removes_it`, `ws::a_write_protected_file_prompts_and_enter_skips_it`); files inside a selected directory are not asked about (`documentation/known_issues.md`). **Since closed by PR #85**: links are recreated and special files reported; the old planner test is gone. | Met with exception (was **Not met**) |
| FR-OPS-02 | T-5.1.3, T-5.1.13, T-5.2.2, T-5.1.10 | Queue (`queue::ten_queued_jobs_never_exceed_max_concurrency_and_all_complete`), pause and resume (`executor::pausing_mid_copy_stops_within_200ms`, `ws::operation_manager_end_to_end_pause_resume_via_keyboard`), cancel (`executor::cancelling_mid_job_stops_promptly_and_leaves_incomplete_steps_in_the_journal`). **Reordering**: the engine reorders a queued job and refuses a running one (`queue::reordering_a_running_job_is_refused_but_a_queued_job_reorders_freely`); nothing in `duet-ui` calls it. **Out of space**: the engine pauses every job (`queue::a_space_failure_pauses_every_other_active_job_until_resume_queue`), but the UI ignores `JobEvent::QueuePausedForSpace` and never calls `QueueManager::resume_queue`: the job shows "Paused" with no reason, and queued jobs do not start again in that session. "The UI never blocks" rests on the debug-build guard (`duet-vfs` `guard::flagged_thread_panics_in_debug_build`). **Since closed by PR #90**: Ctrl+Up/Down reorder waiting jobs (`ws::operation_manager_reorders_waiting_jobs_and_refuses_a_started_one`); the space pause raises one notice naming the filesystem and Shift+R resumes the queue (`ws::space_pause_shows_notice_and_resume_queue_restarts_queued_jobs`). | Met with exception (was **Not met**) |
| FR-OPS-03 | T-5.1.11, T-5.2.2 | Totals, throughput, ETA and files done/total (`executor::eta_accuracy_is_within_20_percent_after_ten_seconds`, `executor::eta_never_increases_for_more_than_one_consecutive_sample`, `operation_manager::progress_line_formats_a_live_sample`), sampled every 100 ms. **As audited, current-file progress was always 0** (`executor.rs`, disclosed in the module comment; the sampler wrote `current_file_bytes_done: 0`). **Since closed** (branch `feature/G3-current-file-progress`): each sample names the current file's step and its bytes done and total; with `concurrency > 1` the oldest-started copy in flight is current and `files_in_flight` counts the rest, and a batched copy waiting for its flush counts as `files_awaiting_sync`, not as current (`executor::current_file_progress_tracks_a_large_file`, `executor::the_oldest_active_copy_is_the_current_file`, `executor::the_current_file_does_not_flicker_under_concurrency`, `executor::current_file_snapshots_stay_consistent_across_pause_and_cancel`, `executor::copies_waiting_for_a_flush_are_syncing_not_current`). The operation manager draws a bar for the job and a line and bar for the current file, at a fixed row height (`operation_manager::current_file_line_names_the_file_and_its_progress`, `operation_manager::a_live_row_keeps_its_height_whatever_the_sample_says`); a BLAKE3 verify shows as "Verifying" (`executor::a_blake3_verify_reports_current_file_progress`). | Met (was **Not met**) |
| FR-OPS-04 | T-5.1.9, T-5.2.3 | All six policies FR-OPS-04 names, each with an engine test (`executor::conflict_policy_…`) and a dialog test; apply-to-all (`sticky_apply_to_all_never_leaks_between_two_separate_jobs`, a property test); side-by-side prompt with on-demand hashes (`hashing_each_side_shows_a_spinner_then_the_correct_blake3_digest`). | Met |
| FR-OPS-05 | T-3.1.5, T-5.1.6, T-5.1.7 | Mode, mtime, xattrs (`executor::copying_preserves_mode_beyond_the_writers_default`, `executor::copying_preserves_mtime_and_xattrs`); hardlink graph (`planner::plans_and_executes_an_rsnapshot_style_hardlinked_pair`, `mover::cross_device_move_preserves_a_hardlinked_pair_and_removes_both_sources`). **Sparse holes are lost on the `copy_file_range` path**, the one taken wherever reflink is unavailable. Measured with the real engine on ext4 and on tmpfs: a 256 MiB file with 8 KiB allocated came out with 256 MiB allocated (`cp` kept it at 8 KiB); content identical. Only the buffered fallback seeks over holes (`probe::sparse_buffered_copy_preserves_holes_and_content`). **ACL and SELinux**: the two tests (`meta::acl_xattr_round_trips_or_is_reported_unsupported`, `meta::selinux_xattr_round_trips_or_is_reported_unsupported`) pass on every branch, and the `getfacl`/`getfattr` corpus T-5.1.6's AC describes does not exist. Metadata that could not be applied is written to stderr, not to the job report. **Since closed by PR #89**: holes are kept on every local rung (`probe::copy_file_range_rung_preserves_holes`, `sigkill_sweep::sparse_copy_keeps_holes`); ACL preservation has a test that cannot skip in CI (`executor::copying_preserves_a_posix_acl`). Still: SELinux unverified, failures to stderr. | Met with exception (was **Not met**) |
| FR-OPS-06 | T-3.1.7, T-5.1.4, T-5.1.5 | Same-filesystem move is one rename (`mover::same_device_directory_move_produces_a_single_rename_step_and_moves_everything`). Ladder: FICLONE, then `copy_file_range`, then buffered (`duet-vfs/src/local/probe.rs`; `probe::accelerated_copy_reports_incremental_progress_via_copy_file_range`, `fs::server_side_copy_on_tmpfs_copies_content`). Reflink is confirmed on this machine's btrfs with `filefrag` (`docs/perf-baseline.md`); its test (`probe::reflink_copy_shares_its_physical_extent_verified_by_filefrag`) returns early in CI, which has no btrfs. | Met |
| FR-OPS-07 | T-3.1.4, T-5.1.2, T-5.2.5, T-10.2.1 | Staging through `.duet-partial-*` (`rw::killed_write_leaves_original_intact_and_partial_marked`), journal (`journal::real_sigkill_produces_a_journal_scan_can_recover`), recovery dialog (`ws::resuming_a_crashed_create_dir_creates_it_and_resolves_the_original_journal`, `ws::discarding_a_crashed_copy_deletes_the_orphaned_partial_and_resolves_the_original_journal`), and the whole data-safety suite. Exception: next section. **Power loss closed by PR #94** (batched durability); what remains is that symlinks, hard links and final metadata are not flushed on their own. | Met with exception |

### The two open items named in the gate brief

**T-5.1.10 and EACCES elevation.** Elevation is not a G3 item. It is FR-OPS-13, which `design.md` §6.3 marks P1, and its task is T-9.1.13 (Phase 9, open). T-5.1.10's own AC does not mention it ("injected transient errors retry and succeed; ENOSPC pauses all jobs and surfaces one clear message"); only the row's title does. Today a permission failure is not retried and reaches the job report with a hint that elevation is not available yet (`executor::a_permission_failure_is_not_retried_and_hints_at_elevation`); `helpers/duet-privileged` is a skeleton. T-5.1.10 stays "partial" for a different reason, which is a G3 item: the second half of its AC, "surfaces one clear message", is not met in the UI (FR-OPS-02 above). *Closed by PR #90; T-5.1.10 is "done for G3".*

**T-5.3.1 and trash interop.** The row traces to FR-CFG-07, which is outside the three requirement families G3 names; the part G3 does name, FR-OPS-01's "delete to trash", is implemented and tested (`deleter::trash_mode_moves_a_file_into_home_trash_and_writes_a_matching_trashinfo`, `ws::confirming_a_trash_delete_moves_the_file_into_the_trash_directory`, and 52 tests of the freedesktop rules in `duet-platform/src/trash.rs`). The live check against other file managers is still not done. It needs a desktop session and writes to the real trash, so it was not run here; it is on the owner UAT checklist. Nautilus is installed on the development machine; Dolphin is not, so the Dolphin half needs a KDE machine or stays open.

## Data-safety clause

### What ran

| Tier | Tests | Result | Where |
|---|---|---|---|
| Ordinary run (`cargo nextest run -p duet-ops --test data_safety`) | 100 at the audit, 104 on 17 December, 115 on 18 December | 100 passed on 2 December; 104 passed on 17 December on the merged branch (6 skipped each time: the root-only tier). In CI the same 104 ran inside `build + test`: green on `main`, and 103 of 104 on this PR's second run (50033115049), a timing-dependent test that this PR fixes. On `main` at `7169cf9` all 115 pass inside `build + test` (run 50183874028) | Developer machine; CI job `build + test` |
| Root-only (`--run-ignored ignored-only`, loop device and `dm-flakey`) | 6 at the audit, 10 now | 6 passed on PR #83 (run 45058949636) and on `main` (runs 46928853809 and 50031497429); 5 passed and 1 failed on this PR's first run (46937444239), a test race fixed by PR #86. 10 of 10 on PR #94 (run 50128969594) and on `main` at `7169cf9` (run 50183874028): the four added are PR #91's bind-mount same-file case and PR #94's three power-loss and writeback cases | CI job `data-safety (privileged -- loop device, dm-flakey)` |

The suite runs with `retries = 0` (`.config/nextest.toml`), so a pass is a pass on the first attempt. The root-only tier cannot run on the developer machine (no passwordless sudo); CI runs it on every PR.

### What it covers

From `docs/crash-safety.md` and the suite's modules:

- **`SIGKILL` at every row of the crash-safety table** (`sigkill_matrix.rs`, one test per row: 54 rows over ten `Step` kinds at the audit, 57 over eleven on 17 December, 61 now: `SetMeta` 3b from PR #89 and `CopyFile` 4a, 4b, 6a from PR #94). `checklist.rs` fails if a row has no test or a test no row.
- **`SIGKILL` at four boundaries of every step of real copy, move and delete plans**, and a second kill during recovery (`sigkill_sweep.rs`, 11 tests at the audit, 12 now).
- **An I/O error or a disconnect at every backend call** (`faults.rs`, 16 tests).
- **Real `EACCES`** (`permissions.rs`, 8), **real `ENOSPC`** on a size-limited tmpfs (`enospc.rs`, 5), **name conflicts on a cross-device move** (`conflicts.rs`, 3).
- **As root in CI** (`privileged.rs`, 6 at the audit, 10 now): `ENOSPC` on an ext4 loop device, a journal that cannot be written or fills up, device loss under `dm-error`, and power loss under `dm-flakey` during a cross-device move; since 17 December also power loss during a plain copy, `ENOSPC` at writeback, a writeback error consumed by another flush (PR #94), and a move onto itself through a bind mount (PR #91).
- **Sparse files** (PR #89): `sigkill_sweep::sparse_copy_keeps_holes`, and `model::check_carried_over` compares allocated blocks for files declared sparse.

After every fault the suite checks `design.md` §14.4's sentence against an independent model of the plan, then recovers once by resume and once by discard and checks both outcomes. It found thirteen engine defects, three of them data loss; all are fixed and pinned (`docs/crash-safety.md`, "What the suite found").

### What it does not cover

1. **Power loss during a plain copy.** Not a gap in the suite but in the product, and the open decision below. *Closed by PR #94*; symlinks, hard links and final metadata are still not flushed on their own (`known_issues.md`).
2. **A remote backend disconnecting mid-transfer.** The disconnect is injected at the VFS trait and by `dm` device loss; no remote backend exists until Phase 7.
3. **Scratch files whose own cleanup fails.** When a step fails for good and its `.duet-partial-*` file cannot be removed either, the file stays, marked, and no later recovery offers to discard it (`known_issues.md`).
4. **Three narrower recovery limits** (`known_issues.md`): a resumed symlink with a relative target is reported as a skip; one unreadable journal fails the whole startup scan; a crash in the microseconds between enqueueing a resumed job and closing the old journal lists both.
5. **The two silent-result gaps found by this audit** (symlinks left out, sparse files filled in). At the audit the suite's model was built from the plan alone, so it could not see what the planner never planned; PR #85 added a check that starts from the tree. It compares content, mode and times, not allocated blocks, so it still does not see a sparse file being filled in. Neither gap loses data: the source is intact in both. *Both closed*: symlinks by PR #85, sparse files by PR #89, whose check compares allocated blocks.
6. **A job killed after its `JobFinished` record is durable but before its report was shown.** The journal then holds a finished job, and startup recovery offers only jobs with work or scratch files left (`RecoveryReport::needs_attention`). Entries the job skipped or failed on are in the journal but are not put in front of the user again. Found while diagnosing the failure in item 4 of "Update, 17 December"; no data is lost. No test covers it (`known_issues.md`).

### T-10.2.1's status

The row was "partial" for three reasons. Reason (1), that the root-only tier had not been shown to pass, is closed: 6 of 6 passed on PR #83 and on `main`, and the one failure since was a test race that PR #86 removed. The ordinary tier's one CI failure (17 December) was also a test's own timing assumption, removed in this PR. Reason (2), no remote backend to disconnect, belongs to Phase 7. Reason (3) is the decision below. The row stays "partial" until (3) is decided. **18 December: done.** Reason (3) is closed by PR #94 and its three root-only cases pass in CI (run 50128969594 on the PR, 50183874028 on `main`); reason (2) is Phase 7's and does not hold the row.

## The open decision: should a plain copy be `fsync`'d?

**Decided 2026-12-17: option (c), batched durability**, built on `feature/G3-batched-durability`, merged as PR #94 (`PlanOptions::durability`, default `Batched`; `docs/crash-safety.md` "Power loss"; measurements in `docs/perf-baseline.md`). The analysis below is kept as it was written.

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

## Owner UAT checklist

This replaces the "Dogfooding clause" checklist of 2 December (its items 1 to 7 are kept as A1 to A7; its item 8's history half now has a test, #95). One full working day with Duet as the only file manager, on a release build of `main` with every PR you mean to pass the gate with (#100 and #101 are merged). The criterion is no data loss and no crash. Tick each step, note anything that went wrong, and append the record at the end to this report.

Start Duet with `RUST_LOG=info` so a failure leaves a log. The operation manager is Ctrl+O; the command palette is Ctrl+Shift+P.

### A. The dogfooding operations (data safety)

| # | Do | Expect |
|---|---|---|
| A1 | Cross-device move (home btrfs → `storage_2` ext4) of a folder where one file of the same name already exists at the destination; answer **Skip**. | The skipped file is still in the source; the destination's file keeps its content, mode and mtime. |
| A2 | Cross-device move with verification on, one file `chmod 000` in the set. | That file stays in the source and is in the error report; every other file moves. |
| A3 | Cross-device copy of about 10 000 files; `kill -9` Duet within the first second; restart, choose **Resume**. Repeat with the kill near the end. | `diff -r` source and destination is clean; no `.duet-partial-*` left; no error or skip in the report. |
| A4 | Same kill, choose **Discard**. | No `.duet-partial-*` left; the source is complete. |
| A5 | Kill Duet with two jobs running, one of which has already reported an error. | Both are offered at the next start; Inspect shows what is left; the earlier error is not lost. |
| A6 | Trash a file in the home directory and one on `storage_2` from Duet; restore both from Nautilus's Trash. Then trash from Nautilus and restore from Duet's trash browser. | Both show in Nautilus with the right original path and restore to where they were; the reverse direction works too. |
| A7 | Copy and cut files between Duet and Nautilus, both directions. | Pasted files arrive; a cut removes the source only after the paste. |

### B. What changed on 17–18 December

| # | Do | Expect |
|---|---|---|
| B1 | Start a quick search (type letters in a panel), then Alt+Tab away and back. | The search has ended (FR-NAV-13; the one exit with no automated test). |
| B2 | Copy 10 000 files of 4 KiB from tmpfs to the rotating ext4 disk with F5. **Record the time.** | Completes; about 8 s was measured for PR #94 (6.4 s with no sync). Minutes would be a regression. |
| B3 | Make a sparse file (`truncate -s 4G vm.img`, or a real VM image) and F5 it to ext4 and to btrfs on another device. Compare `du -h` and `du -h --apparent-size` on both sides. | The copy's allocated size matches the source's, not the apparent size (#89). |
| B4 | Fill a small filesystem mid-job (a loop-mounted ext4 or a USB stick), with a second job queued. | One notice names the full filesystem's mount point; the operation manager shows a banner; after freeing space, Shift+R in the operation manager resumes, and the queued job starts (#90). |
| B5 | In the operation manager with two waiting jobs, press Ctrl+Up / Ctrl+Down on a waiting one, then on a running one. | The waiting job moves one place; the running one is refused with a hint. |
| B6 | On a real numeric keypad: Num +, Num −, Shift+Num +, Alt+Num +, Alt+Num −, Alt+Shift+Num +. Then the top-row + with and without a quick search running. | Select group, Unselect group, Select group with directories, select / unselect same extension, select same name; top-row + types into a running search, otherwise opens Select group. Note any chord that behaves differently from TC 11 (D3, D4). |
| B7 | Ctrl+F3, Ctrl+F4, Ctrl+F5, Ctrl+F6, Ctrl+F7; press the active one again. | Sort by name, extension, date, size, unsorted; a repeat reverses. **Note which keys the desktop swallows** (D5). |
| B8 | Space on a large directory (`/usr`); then Space on another large one and press Esc while it reads "computing…". | The first shows its size and is counted in the footer's selected bytes; the cursor does not move (D8). Esc cancels the second and its cell goes back to `<DIR>`. |
| B9 | Select a few files, create a file from a terminal, then press F2; repeat with Ctrl+R. | The panel rereads, shows the new file, and keeps the selection and cursor (D7). |
| B10 | Palette → "Toggle side-by-side vs. stacked panel layout"; resize with Ctrl+Shift+Up/Down; quit and restart. | Panels stack (left on top); the arrangement and ratio survive the restart. Toggle back. |
| B11 | Cursor on a directory, Ctrl+Right; on another, Ctrl+Left. Then Ctrl+Shift+Left/Right. | Ctrl+Right opens it in the right panel, Ctrl+Left in the left (TC transfer, D6); Ctrl+Shift+arrows move the splitter. |
| B12 | Look at the target (inactive) panel's cursor in the light and the dark theme (switch the desktop's colour scheme). | A visible frame in both themes, distinct from the active panel's filled cursor. |
| B13 | F5 onto a folder holding a file of the same name; choose Overwrite (Ctrl+2) in the dialog. Repeat with Ask (Ctrl+0). | Overwrite replaces it with no prompt (#91); Ask prompts. |
| B14 | F5 or F6 a file onto its own directory (both panels on the same folder). | Refused: "… are the same file; nothing can be copied or moved onto itself". Nothing changes on disk. |
| B15 | `chmod a-w` a file, select it with another file, Shift+F8. | A prompt lists the write-protected file with Delete them too (Alt+D) / Skip them (Alt+S) / Cancel; Enter skips it and deletes the other (#93). |
| B16 | From a terminal, create and delete files in the directory a panel shows. | The panel follows within about half a second and keeps the selection and cursor. |
| B17 | From a terminal, `rm -rf` the directory a panel shows. | The panel moves to the nearest existing parent, cursor on the vanished name, with a notice. |
| B18 | Copy a large file (several GiB) and several small ones at once; open the operation manager. | A job bar plus a "Copying ⟨name⟩ x of y (p%)" line with its own bar, readable in both themes; "+N copying alongside" and "writing N to disk" appear when they apply (#98). |
| B19 | Back up `settings.toml`, put a syntax error in it, start Duet, drag the splitter, quit. | A notice says the setting could not be saved and the file is byte-identical to the broken one (`cmp` with a copy). Fix it; the next change is saved. |
| B20 | Lock a tab with directory changes allowed (tab header right-click menu); navigate two levels down, switch to another tab and back; navigate down again and press `Ctrl+\`; quit and restart. Then delete its locked folder from a terminal while Duet is closed and start again. | The tab is marked `[L+]` (`![L+] base › here` while away); it returns to its locked folder on the switch, on `Ctrl+\` and after the restart. With the folder gone at start-up the tab is not restored (owner-confirmed rule). |

### Record

| Field | Value |
|---|---|
| Commit tested | not reported; builds after PRs #108 and #109, inferred from the merge order |
| Date | 2026-12-18 to 2026-12-23 |
| Hours of use | |
| B2 time (10 000 × 4 KiB to the rotating disk) | |
| Keys the desktop swallowed (B7) | |
| Data loss | none reported |
| `~/.local/state/duet/crashes` (`$XDG_STATE_HOME/duet/crashes`) at the end of the day | must be empty |
| Decisions D1–D11 confirmed or reversed | not individually confirmed; none reversed |
| Owner verdict | "fix the GNOME title bar too, other than that everything works great, copying looks fine" — gate passed, 2026-12-23 |

Known before starting, so they are not mistaken for new defects: a fifo, socket or device node is reported as a skip, not copied; write-protected files *inside* a selected directory are not asked about; paste and drag-and-drop always ask on a conflict; Brief and Thumbnails do not show the sort; a 1M-entry directory pauses the UI for under a second when re-sorted; an `[L+]` tab whose locked folder is missing at start-up is dropped from the session, like any other tab (owner-confirmed rule).

## What remains before G3 can pass

| # | Item | Owner |
|---|---|---|
| 1 | ~~Copy and move must not drop symlinks and special files silently (FR-OPS-01).~~ **Done**, PR #85, merged 2026-12-17, with data-safety cases. | — |
| 2 | ~~**Preserve holes on the `copy_file_range` path** (FR-OPS-05), and give ACL and SELinux preservation a test that can fail.~~ **Done**, PR #89, merged 2026-12-17. SELinux stays unverified: no machine that runs the suite has SELinux. | — |
| 3 | ~~**Show the out-of-space pause and let the user lift it** (FR-OPS-02, T-5.1.10's AC).~~ **Done**, PR #90, merged 2026-12-17. | — |
| 4 | ~~**Selection**: select and unselect by mask with history (FR-SEL-03), Space computes directory size (FR-SEL-02), selection kept across a reread and `restore_selection_after_operation` honoured (FR-SEL-04).~~ **Done**: masks, history and same name by PR #92; Space's size and the reread by PR #97; both merged 2026-12-17. | — |
| 5 | ~~**Sorting**: read `sort_directories_first` (and the two settings beside it), and give sorting a keyboard path (FR-NAV-06).~~ **Done**, PR #96, merged 2026-12-17: the settings are read off the UI thread and followed on hot reload; Ctrl+F3..F7 per the CSV (`uncertain`, not hand-verified on TC 11), repeat reverses; palette commands. Remaining gaps in `known_issues.md`. | — |
| 6 | ~~**Smaller P0 clauses**: stacked panel arrangement (FR-NAV-01); current-file progress (FR-OPS-03); queue reordering in the operation manager (FR-OPS-02); select all with same name (FR-SEL-03).~~ **Done**, all four built rather than moved out of P0 (decision D2): stacked panels PR #95, current-file progress PR #98, reordering PR #90, same name PR #92. | — |
| 7 | ~~**The `fsync` decision** for plain copies (option a, b or c above), then T-10.2.1 can be marked done or reworded.~~ **Done**: option (c) (decision D1), built by PR #94, merged 2026-12-17; T-10.2.1 is done. | — |
| 8 | **The dogfooding day**: the "Owner UAT checklist" above, on a build of `main` that includes #100 and #101. | Owner |
| 9 | **Trash and clipboard interop**, live (steps A6 and A7 of the checklist). | Owner |
| 10 | ~~**FR-NAV-03's "locked with directory changes allowed"**~~ **Done**, PR #101, merged 2026-12-18 (`c3f78d7`): TC's "Locked, but directory changes allowed" as one of three exclusive lock states. Start-up rule confirmed by the owner the same day: a missing locked folder drops the tab. | — |
| 11 | **Confirm or reverse decisions D1 to D11** ("Decisions taken under delegation"). | Owner |
| 12 | ~~**PR #100** (live refresh, T-3.2.5)~~ **Merged** 2026-12-18 (`5f062ac`). Not a gate item; steps B16 and B17 of the checklist exercise it. | — |

Not blocking G3, recorded so they are not lost. Closed since 17 December: cursor rendering in the inactive panel, the footer's counting, tests for history and for the splitter (#92, #95); T-5.1.8's prompt for selected files (#93); the F5 dialog's default conflict policy, which never applied (#91); live directory watching (#100). Still open: the "met with exception" rows of the Summary; files inside a selected directory are not asked about before a permanent delete; Duet's small-file copy path is 3 to 6 times slower than `cp -r` with no sync (NFR-07 asks for at least 80% of `cp -a`); a 1M-entry re-sort exceeds T-3.2.2's budget on the UI thread. Smaller follow-ups found in the reviews are in `documentation/backlog.md`.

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

On 18 December (this update), against `main` at `7169cf9`:

| Row | Was | Now |
|---|---|---|
| T-3.2.2 | done | partial: a 1M-entry name sort on a realistic corpus takes 0.62–0.76 s against 400 ms, on the UI thread (PR #96's measurement) |
| T-4.3.2 | done, with a deviation | done (PR #101's cell, with the owner-confirmed start-up rule added); it was partial on `7169cf9` while FR-NAV-03 was re-graded |
| T-10.2.1 | done, pending CI on the root-only tier | done: the three new root-only cases passed in CI on PR #94 and on `main` |
| T-5.1.10 | done for G3 | done (the AC holds; elevation is T-9.1.13) |
| T-3.2.5, T-3.2.6, T-3.2.7, T-3.2.8 | service-only notes | PR #100's text, taken on merging `main` |
| T-4.1.4, T-4.2.3, T-4.2.4, T-4.2.7, T-4.3.1, T-5.1.4, T-5.1.6, T-5.1.8, T-5.1.11, T-5.2.1, T-5.2.2 | done | done, with the PR number that closed each G3 item added; T-5.1.4 also notes that `naive_copy` writes holes as zeros |

The user-visible ones are also in `documentation/known_issues.md` under "G3 audit".

## State of CI and the local gate

**18 December.** `main` at `7169cf9` (PR #99's merge) is green on all eight checks (run 50183874028): `build + test` 1449 passed, 14 skipped; `data-safety (privileged)` 10 of 10; clippy, rustfmt, both gpui lints, `cargo-deny` and the advisory perf gate passed. Every merge from #94 to #99 was green on `main` (runs 50132459874, 50157029822, 50160569006, 50162392118, 50168614068, 50183874028). PR #100 merged afterwards as `5f062ac`; `main`'s run on it (50190819742) was still in progress when this report was last updated. The audit counts above were taken on `7169cf9`; #100 changes none of them (it adds live refresh, which FR-SEL-04 does not depend on). This update changes documents only; no local gate was needed beyond checking that every test name cited exists on `main`.

The 17 December state follows.

Local gate on this branch after merging `main` at `630e556` and fixing the test (17 December), all green: `cargo build`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo fmt --all --check`; `cargo nextest run --workspace` (1196 passed, 10 skipped: the 1195 of `main` plus one unit test added here; 1171 and 10 on 2 December); `scripts/check-gpui-isolation.sh`; `scripts/check-gpui-component-facade.sh`; `cargo deny check`; `cargo test --workspace --doc`. No smoke run of the binary: this branch changes documents, one test fixture and the lock file, nothing the binary runs.

CI history that matters for the gate:

- PR #83's run was green on all eight checks.
- This PR's first run (2 December) failed one check, the root-only data-safety test described under "Update, 17 December". PR #86 fixed it.
- This PR's second run (17 December, run 50033115049) passed seven checks, the root-only tier among them, and failed `build + test` on the one timing-dependent test described in item 4 of the same section. The fix is in this PR.
- `cargo-deny` has failed on `main` twice for reasons outside the repository: on 2 December because `pin-project-lite` 0.2.17 was yanked (fixed on `main` by #85 and #86), and on 17 December because three advisories were published against `serde_json` 1.0.151 (RUSTSEC-2026-0649, -0650, -0659) and `serde` 1.0.229 was yanked. PR #88 moved `main` to `serde_json` 1.0.157 and `serde` 1.0.230 the same day; this branch had made the identical lock-file change, so the two agree. `main` has been green on all eight checks since (runs 50041574039 and 50044415838).
