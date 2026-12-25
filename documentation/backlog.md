# Backlog

Follow-ups found in the G3 reviews (2026-12-17/18) that are not part of a
gate item. Each was checked as still open on `main` at `7169cf9`
(2026-12-18). An item that becomes a WBS row moves to `task.md`; an item
that is user-visible is also in `known_issues.md`, which describes the
behaviour, while this file says what to do about it. Remove an item in
the PR that closes it.

Closed since the list was started: loading `Settings` once before the
window opens instead of about 17 UI-thread reads of `settings.toml`
(PR #99).

## Performance

- **1M-entry name sort is over budget and runs on the UI thread.**
  0.62–0.76 s on the realistic corpus against T-3.2.2's 400 ms
  (`docs/perf-baseline.md`, "Sorting"). Precompute the collation keys in
  parallel on the core runtime, sort there, and apply the order with a
  generation check, as mask selection does. Closes T-3.2.2 (partial).
- **The sort bench is not in CI.** `benches/benches/sort.rs` has a
  committed baseline, but `.github/workflows/ci.yml` runs only
  `entry_store` and `local_listing`.
- **A wall-clock test fails under load.**
  `duet-ops` `planner::tests::plans_100k_files_within_two_seconds_with_accurate_totals`
  asserts 2 s; it took 4.66 s at load average ~40 (2.18 s alone). Move it
  to a bench or make the bound load-tolerant.

## Sorting (FR-NAV-06)

- No sort indicator in the rows area of Brief and Thumbnails (the footer
  says the order in words).
- `panels.default_sort_column` and `default_sort_order` are read nowhere.
- `sort.toggle_dirs_first`, `sort.toggle_natural` and
  `sort.toggle_direction` are in the catalogue but not wired.

## Copy, move and delete

- **Paste and drag-and-drop ignore `operations.default_conflict_policy`**
  and always ask (FR-OPS-04; `known_issues.md`).
- **`[operations]` settings are read once at startup**; no hot reload.
- **The F5 destination does not accept a file name**, so a file cannot be
  duplicated in place under a typed name (TC can); since PR #91 such a
  copy is refused as a same-file copy.
- **No guard against copying or moving a directory into its own
  subtree** (`known_issues.md`, FR-OPS-04 same-file entry).
- **Write-protected files inside a selected directory are not asked
  about** before a permanent delete (T-5.1.8). Needs a keep-set for
  `RemoveKind::Recursive` that keeps the fd-relative removal.
- **`operations.copy_durability` is not read by the F5 dialog**; every
  plain copy uses the default, `Batched` (PR #94).

## Keymap

- TC's Ctrl+Up (open the directory under the cursor in a new tab) is not
  in `docs/keymap-tc.csv`.

## After the startup-config change (PR #99)

- `theme_controller::spawn_reread` has no generation counter: fast
  light/dark toggles or a hot reload racing a re-read can leave a stale
  theme.
- `theme_controller::spawn_file_watch` creates `themes/` and registers
  inotify on the UI thread (`known_issues.md`, "UI-thread I/O left after
  the startup-config change").
- `SortPrefs` reads `settings.toml` a second time at startup; seed it
  from `StartupConfig`.
- No notice when `settings.toml` exists but fails to load at startup
  (`session.json` has one; the settings writer reports only when a save
  is dropped).
- No tests for the light/dark theme re-read or for a malformed
  `settings.toml` at startup with the config I/O guard armed.
