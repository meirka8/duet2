# Phase 6 plan (architect, 2026-12-17)

Archives become ordinary `FileSystem` backends stacked by a ref-counted mount
table; the executor gets a router (`Vfs`, implements `FileSystem`, dispatches by
`MountId`) instead of `LocalFs`. Copy-out uses the existing naive copy fallback;
copy-in uses `Caps::STAGED_COMMIT` + one new `Step::CommitContainer` that
rebuilds the archive and publishes via the parent's `open_write().commit()`.
Formats live in a new `crates/duet-archive` (ADR-008), registered through a
`MountProvider` trait.

## Decisions (main session, owner-delegated)

- RAR read: sandboxed external `7z`/`7zz`/`unrar`/`bsdtar` subprocess, optional
  at runtime, nothing bundled (no non-free UnRAR licence).
- `deny.toml` exception for `bzip2-1.0.6` licence (permissive) — accepted.
- 24 h fuzz AC (T-6.1.7): CI smoke runs per target; the 24 h campaign runs
  locally at `nice 19` (≥ 2 h/target), recorded as a deviation; full 72 h/target
  stays with T-10.2.2.

## Formats

zip (`zip`, UTF-8 flag → 0x7075 → UTF-8 heuristic → CP437); tar (`tar`); gz
(`flate2`, zran checkpoints via `libz-rs-sys` if `inflatePrime` exists, else
spill cache); bz2 (`bzip2` + `libbz2-rs-sys`); xz (`lzma-rust2`, own block
index); zstd (`zstd`, frame seek points); 7z (`sevenz-rust2`); iso (`cdfs`, no
UDF); deb (`ar`, synthetic `control/` `data/`); rpm (hand-written lead/header +
newc cpio); cab (`cab`, `lzxd`). Session password cache with `zeroize`.

## Branches (each off main, one PR)

| # | Branch | Rows | Builder | Extra reviewers | Depends |
|---|---|---|---|---|---|
| B1 | feature/phase-6-mount-table | T-6.1.1 | vfs | safety | — |
| B2 | feature/phase-6-branch-view | T-6.1.13 (+ generic `walk.rs`) | ui | ux | — |
| B3 | feature/phase-6-drives-platform | T-6.1.14 backend (udisks2/zbus, mountinfo, GVFS) | vfs | safety (D-Bus); release-eng re zbus RUSTSEC ignores | — |
| B4 | feature/phase-6-archive-framework | T-6.1.2 (duet-archive, `ar`, MemberPath sanitiser, limits, conformance → `duet_vfs::conformance`) | vfs | safety | B1 |
| B5 | feature/phase-6-browse-archives | UI for T-6.1.1/2 (router in workspace, Enter mounts, password dialog) | ui | ux | B1,B4,B2 |
| B6 | feature/phase-6-zip-read | T-6.1.3 read (zip64, encodings, 100k ≤ 500 ms bench) | vfs | safety | B4 |
| B7 | feature/phase-6-tar-family | T-6.1.4 (seek index, persisted, spill cache) | vfs | safety | B4 |
| B8 | feature/phase-6-7z-rar-read | T-6.1.5 read (solid 7z locality, sandboxed rar) | vfs | safety | B4 |
| B9 | feature/phase-6-containers | T-6.1.6 iso/deb/rpm/cab | vfs | safety | B4 (B7) |
| B10 | feature/phase-6-engine-cross-mount | T-6.1.10 read (router in planner/executor, caps-driven degrade, PathMapping, delayed symlinks, check-ops-backend-agnostic.sh) | ops | safety | B4 |
| B11 | feature/phase-6-unpack | T-6.1.9 Alt+F9 (+ Alt+F6 test) | ui | ux | B5,B10 |
| B12 | feature/phase-6-archive-write-engine | T-6.1.10 + T-6.1.3 close (STAGED_COMMIT, CommitContainer, crash rows, zip writer) | ops+vfs | safety (mandatory) | B6,B10 |
| B13 | feature/phase-6-writers-tar-7z | T-6.1.5 close, tar write | vfs | safety | B12 |
| B14 | feature/phase-6-pack | T-6.1.8 Alt+F5 (split, password, move-to-archive) | ui+ops | safety, ux | B12 (B13) |
| B15 | feature/phase-6-conformance-write | T-6.1.12 | qa | — | B12,B13 |
| B16 | feature/phase-6-archive-hardening | T-6.1.7 (corpus, fuzz/ crate, docs/archive-security.md) | qa | safety | B6–B9 |
| B17 | feature/phase-6-archive-search | T-6.1.11 | vfs | ux | B2,B5,B6/B7 |
| B18 | feature/phase-6-drive-bar | T-6.1.14 close | ui | ux | B3 |

Waves (≤ 3 builds at once): B1,B2,B3 → B4 → B5,B6,B7 → B8,B9,B10 → B11,B12,B16 →
B13,B14,B17 → B15,B18. B5 after B2 (file_table.rs); B10 and B12 sequential
(duet-ops).

## AC deviations to record

`zip:` on `sftp:` shown with MemFs (re-test at T-7.1.3); USB stick within 1 s
needs owner UAT (CI uses `udisksctl loop-setup`); 24 h fuzzing local; single-frame
`.tar.zst` beyond the spill cap re-decompresses evicted members.

## Risks

`zip` crate churn (pin); `sevenz-rust2` solid/AES write maturity (property
tests); `block_on` around `server_side_copy` (executor.rs ~2509) vs blocking-pool
archive reads; mount lease leaks (debug leak report); large mechanical diff
swapping LocalFs for the router in workspace.rs.
