# Duet — Design Document

**A GPU-accelerated, keyboard-first orthodox (dual-pane) file manager for Linux**

| Field | Value |
|---|---|
| Document ID | DUET-DD-001 |
| Version | 0.1 (Draft) |
| Status | For review |
| Author | *(you)* |
| Date | 2026-08-02 |
| Supersedes | — |
| Related | `task.md` (DUET-WBS-001) |

### Revision history

| Ver | Date | Author | Change |
|---|---|---|---|
| 0.1 | 2026-08-02 | — | Initial draft |

### Approval gates (waterfall)

| Gate | Artifact | Exit criterion | Owner |
|---|---|---|---|
| G0 | Feasibility report | All Phase 0 spikes green or mitigated | Author |
| G1 | This document, §4–§6 frozen | Requirements baselined, IDs assigned | Author |
| G2 | This document, §7–§13 frozen | Architecture + interfaces baselined | **Passed 2026-08-11 — see `documentation/G2-gate-report.md`** |
| G3 | Alpha build | FR-CORE-\* complete, data-loss suite passing | Author |
| G4 | Beta build | FR-VFS-\*, FR-PLUG-\* complete | Author |
| G5 | 1.0 release | All P0/P1 requirements, packaging done | Author |

> **Note on codename.** "Duet" is a working title (dual pane, two voices in sync). Binary name `duet`, config dir `~/.config/duet`. Rename before G5 if a better name lands; §16.4 tracks the naming task.

---

## 1. Purpose

This document specifies the design of **Duet**, a native Linux file manager in the *orthodox file manager* (OFM) tradition established by Norton Commander and refined by Total Commander (TC). It is written waterfall-style: requirements are baselined before architecture, architecture before implementation, and each is traceable to the work breakdown in `task.md`.

The animating observation is this: on Linux, the OFM niche is served by Krusader (KDE/Qt, feature-rich, heavy), Double Commander (Free Pascal/Lazarus, the closest TC clone, but visibly slow on large directories and dated in rendering), Midnight Commander (TUI, excellent, but a TUI), and split-view modes bolted onto Dolphin/Nemo (not real OFMs — no command-line integration, no selection model, no operation queue). None of them feel like Zed feels. That gap — *TC's interaction model at Zed's latency* — is the product thesis.

## 2. Scope

### 2.1 In scope

Local file management, dual-pane UI with tabs, the full TC keyboard model, a robust background file-operation engine, a virtual filesystem layer (archives + remote protocols), a viewer and light editor, directory comparison and synchronisation, a multi-rename tool, a search engine with content matching, and a sandboxed WASM plugin system covering the four Total Commander plugin classes.

### 2.2 Out of scope (1.0)

- Windows and macOS builds. The architecture must not *preclude* them (§7.5), but no platform work is funded before 1.0.
- Binary compatibility with Total Commander's native `.wcx`/`.wfx`/`.wdx`/`.wlx` DLLs (Wine-hosted plugin loading). Tracked as a post-1.0 stretch (§17, OQ-7).
- A full text editor. F4 opens a *light* editor; heavier editing delegates to `$EDITOR` or Zed.
- Cloud-sync semantics (conflict-free replication, offline queues). Remote backends are session-scoped, not synced.
- Mobile/touch UI.

## 3. Stakeholders and personas

| Persona | Description | Primary need |
|---|---|---|
| **P1 — The TC refugee** | Used TC on Windows for 15 years, now on Linux. Muscle memory is in their fingers. | Keys must match TC *exactly*. A wrong default keybinding is a bug, not a preference. |
| **P2 — The power sysadmin** | Moves hundreds of GB between disks, over SSH, into archives. | Operation queue that never loses data, never lies about progress, resumes after failure. |
| **P3 — The developer** | Lives in a terminal and Zed; wants a file manager that doesn't break flow. | Sub-frame latency, command line at the bottom, embedded terminal, hackable config in plain text. |
| **P4 — The extension author** | Wants a custom column, a custom archive format, a custom viewer. | Documented, stable, safe plugin API with a real SDK and a registry. |

P1 is the primary persona. When P1 and P3 conflict, P1 wins on defaults and P3 wins on configurability.

## 4. Goals and non-goals

### 4.1 Goals

- **G-1 Latency as a feature.** Keystroke-to-pixel under one frame at 120 Hz. Directory changes visible before the user notices the transition.
- **G-2 TC-faithful interaction.** Selection model, function-key bar, command line, panel semantics, and default keymap match TC 11 behaviour unless a Linux convention makes that actively wrong.
- **G-3 Data safety is non-negotiable.** No file operation may lose or silently corrupt data, including under power failure, ENOSPC, network disconnect, or SIGKILL. This is a release gate, not a quality goal.
- **G-4 Everything is a command.** Every action is a named command; the keymap is a pure mapping from chords to commands; a command palette exposes all of them.
- **G-5 The core is UI-agnostic.** All non-rendering logic lives in crates that do not depend on GPUI, so the shell is replaceable (§7.4 risk mitigation).
- **G-6 Extensibility without ambient authority.** Plugins are WASM components with explicitly granted capabilities. A malicious plugin cannot read `~/.ssh`.

### 4.2 Non-goals

- Feature parity with GNOME Files' desktop integration surface (desktop icons, Nautilus scripts, GNOME search provider).
- Being a general Qt/GTK citizen. Duet renders itself; it will honour system fonts, cursor themes, icon themes, and dark-mode preference, but it does not use platform widgets.
- Mouse-first workflows. The mouse must work correctly and completely, but the design optimises for hands-on-keyboard.

## 5. Prior art and competitive analysis

| Product | Stack | Strengths | Weaknesses Duet exploits |
|---|---|---|---|
| Total Commander 11 | Win32, Delphi | The reference interaction model; 30 years of plugin ecosystem | Windows only; Wine-hosted TC is a second-class citizen on Linux |
| Double Commander | Free Pascal / Lazarus (GTK2/Qt5) | Closest TC clone on Linux, cross-platform, real plugin support (native WCX/WFX) | Sluggish on 100k+ entry directories; non-virtualised drawing; dated rendering; HiDPI/Wayland rough edges |
| Krusader | C++ / Qt / KDE Frameworks | Very complete; KIO gives it enormous protocol reach for free | Pulls in a large KDE dependency graph; feels heavy outside Plasma; KIO is both its superpower and its coupling |
| Midnight Commander | C, ncurses | Rock solid, ubiquitous, keyboard perfection | TUI-only: no thumbnails, no smooth scrolling, no rich viewer |
| Yazi / lf / nnn | Rust / Go / C, TUI | Modern, fast, async | TUI; not orthodox in the TC sense (single-pane-plus-preview) |
| Dolphin / Nemo split view | Qt / GTK | Beautiful, integrated | Split view is a viewport trick, not an OFM: no operation queue UI, no command line, no selection-by-mask, no F-key model |

**Conclusion:** the differentiated position is *Double Commander's semantics with Zed's rendering and a modern sandboxed plugin story, without a desktop-environment dependency*. §6 requirements are written to hit exactly that.

Also worth an explicit answer, because reviewers will ask: **why not contribute to Double Commander instead?** Because the performance ceiling there is set by the Lazarus widget-set (non-virtualised list drawing, synchronous directory enumeration on the UI thread) and by a Pascal codebase whose contributor pool is small. Fixing that is a rewrite in a language most contributors don't use. If the goal were "more features", contributing wins; the goal is "different feel", which is architectural.

## 6. Requirements

Requirement IDs are stable and referenced by every task in `task.md`. Priority: **P0** = 1.0 blocker, **P1** = 1.0 target, **P2** = post-1.0.

**T-1.2.1 review pass (2026-08-11):** every requirement below was walked against the four personas in §3. Substantive review is available in full at `docs/acceptance-sketches.md` alongside each P0 sketch, since "how would we know this works" and "does this actually serve a persona" turned out to be the same exercise in practice — writing a concrete test for a requirement that had no real persona behind it kept surfacing that fact naturally. Two corrections came out of this pass:

- **The NFR table below had no `Pri` column at all** — a direct violation of this task's own AC ("no requirement without a priority"). Added, with each target justified against G-1/G-3 (latency and data-safety as non-negotiable, per §4.1) or explicitly marked lower.
- No functional requirement was deleted. Everything currently listed traces to at least one of P1–P4 without strain — this is a fairly disciplined draft already (which tracks: §5's competitive analysis, written from real domain knowledge of the prior-art tools, was already doing double duty as the "why does this exist" check T-1.1.1 would otherwise have forced). The one item flagged as under-scoped for its persona rather than over-scoped is NFR-11 (accessibility): keyboard-completeness is load-bearing for P1 *and* P3 and reads more like a P0 than the table's lack of a priority column previously implied — see its new entry below.

### 6.1 Functional — panels and navigation (FR-NAV)

| ID | Requirement | Pri |
|---|---|---|
| FR-NAV-01 | Two independent file panels, side-by-side or stacked, with a draggable and keyboard-adjustable splitter; ratio persisted per session. | P0 |
| FR-NAV-02 | Exactly one panel is *active* (source); the other is *target*. Active panel indicated by cursor rendering and header treatment. Tab switches. | P0 |
| FR-NAV-03 | Each panel hosts N tabs; tabs persist across restart; tabs can be locked (navigation opens a new tab instead) and locked-with-directory-changes-allowed, matching TC semantics. | P0 |
| FR-NAV-04 | Column modes: Full (name, ext, size, date, attrs), Brief (multi-column names), Thumbnails, Tree. Per-tab, persisted. | P0/P1 |
| FR-NAV-05 | Columns are configurable sets (add/remove/reorder/width), including plugin-provided columns; named layouts switchable by keyboard. | P1 |
| FR-NAV-06 | Sorting by any column, ascending/descending, directories-first policy configurable, natural (version) sort for numeric runs, locale-aware collation. | P0 |
| FR-NAV-07 | Quick search within a panel: typing letters jumps to matching entry; a modifier-prefixed mode filters the panel instead of jumping. Match algorithm and reset semantics specified in FR-NAV-13. | P0 |
| FR-NAV-08 | History (back/forward) per tab, and a directory hotlist (bookmarks) with keyboard-invoked overlay. | P0 |
| FR-NAV-09 | Breadcrumb path bar that is also an editable path input; typing a path with completion navigates. | P1 |
| FR-NAV-10 | Branch view (flat recursive listing of the current subtree), with and without hidden files. | P1 |
| FR-NAV-11 | Drive/mount bar listing local block devices, removable media, and active network mounts; mount/unmount/eject actions. | P1 |
| FR-NAV-12 | Directory tree panel synchronised with the active panel, optional. | P1 |
| FR-NAV-13 | **Quick-search jump uses fuzzy subsequence matching, not plain prefix matching**, on the visible (post-filter/-sort) entry names. On the first character typed with the panel focused (no modifier held, not captured by a bound command, not while an editable field has focus), Duet enters *search regime*: every subsequent character is appended to a query buffer and re-scores all entries; the cursor jumps to the highest-scoring match, with entries physically nearer the current cursor row breaking ties in favour of the smaller visual jump. Search regime is exited (buffer cleared) by: **Escape**, an idle timeout (default 1200 ms since the last keystroke, configurable in `settings.toml`), the cursor being moved by a non-search command (arrows, PgUp/Dn, Home/End, mouse click), or the panel losing focus. While active, an unmissable but non-blocking indicator is shown (e.g. an inline pill anchored to the panel's footer or near the cursor row) displaying the literal typed query and the match's ordinal position among all matches (e.g. `find: rmr (2/5)`); it disappears the instant regime exits. This is distinct from the modifier-prefixed *filter* mode in FR-NAV-07, which hides non-matching rows rather than moving the cursor — filter mode keeps its own match-count indicator per T-4.3.3's existing AC and is unaffected by this requirement. | P0 |

### 6.2 Functional — selection (FR-SEL)

| ID | Requirement | Pri |
|---|---|---|
| FR-SEL-01 | Cursor and selection are independent concepts, as in TC: the cursor is a position, the selection is a set. | P0 |
| FR-SEL-02 | Insert toggles selection and advances; Space toggles selection and computes directory size for the entry under the cursor. | P0 |
| FR-SEL-03 | Select/unselect by wildcard mask, with mask history; invert selection; select all; select same extension; select all with same name. | P0 |
| FR-SEL-04 | Selection persists across sort changes and refreshes where entries still exist; restore-selection-after-operation is configurable. When the cursor's entry is gone after a refresh, the cursor moves to its neighbour, or to the entry's new name if the user renamed it. If no job of the user's removed it, if another file has taken its place under the same name, or if all marked entries are gone the same way, delete asks there whatever `confirm_delete` says, and the cursor returns to its entry if that reappears, until the user moves the cursor, marks something, or views, opens or confirms the entry under it. | P0 |
| FR-SEL-05 | Selection statistics in the panel footer: n of m files selected, x of y bytes, live-updating. | P0 |
| FR-SEL-06 | Mouse selection modes: left-click-select (Windows style) and right-click-select (Norton style), configurable. | P1 |

### 6.3 Functional — file operations (FR-OPS)

| ID | Requirement | Pri |
|---|---|---|
| FR-OPS-01 | Copy, move, rename, create directory, delete (to trash and permanently), create symlink and hardlink, with the source→target panel convention. | P0 |
| FR-OPS-02 | All operations run in a background queue with per-job progress, pause/resume, cancel, and reordering; the UI never blocks. | P0 |
| FR-OPS-03 | Two-level progress (current file + total), throughput, ETA, and files-remaining count, refreshed at a fixed cadence independent of I/O chunking. | P0 |
| FR-OPS-04 | Conflict resolution: skip, overwrite, overwrite-if-older, overwrite-if-different-size, rename-target, auto-rename, and *apply to all*; also per-conflict interactive prompt with side-by-side metadata. | P0 |
| FR-OPS-05 | Metadata preservation: mode, mtime/atime, extended attributes, POSIX ACLs, SELinux labels, sparse-file holes, and the hardlink graph within a copy set. Ownership preserved when privileged. | P0 |
| FR-OPS-06 | Same-filesystem moves use `renameat2`; same-filesystem copies attempt reflink (`FICLONE`) then `copy_file_range` then a buffered fallback. | P0 |
| FR-OPS-07 | Crash-safe: an interrupted operation leaves either the old file intact or a clearly-marked partial file, never a silently truncated destination. Journal permits resume. | P0 |
| FR-OPS-08 | Optional post-copy verification (checksum compare) as a per-job flag and a global default. | P1 |
| FR-OPS-09 | Multi-rename tool: pattern-based batch rename with counters, metadata placeholders, regex search/replace, case conversion, live preview, and undo of the last rename batch. | P1 |
| FR-OPS-10 | Directory comparison and synchronisation: compare two trees by name/size/date/content, show differences, and execute a selected sync plan through the operation queue. | P1 |
| FR-OPS-11 | Split and combine files (TC's split/merge with `.crc` verification), and CRC/checksum creation and verification (SFV, MD5, SHA-1, SHA-256, BLAKE3). | P2 |
| FR-OPS-12 | Change attributes/permissions dialog including recursive apply, with symbolic and octal entry, and timestamp editing. | P1 |
| FR-OPS-13 | Elevated operations: when an operation fails with EACCES/EPERM, offer to retry via a polkit-authorised helper rather than requiring the whole app to run as root. | P1 |
| FR-OPS-14 | Undo for the last N reversible operations (move, rename, trash); non-reversible operations are excluded and clearly marked. | P2 |

### 6.4 Functional — virtual filesystems (FR-VFS)

| ID | Requirement | Pri |
|---|---|---|
| FR-VFS-01 | A uniform VFS abstraction; panels, operations, search, and the viewer address everything through it. Local disk is one backend among several. | P0 |
| FR-VFS-02 | Archives browsable as directories: zip, tar (+gz/bz2/xz/zstd), 7z, rar (read), iso, deb, rpm, cab, ar. Enter descends into the archive. | P1 |
| FR-VFS-03 | Archive creation and modification for formats that support it; pack/unpack commands with a format+options dialog. | P1 |
| FR-VFS-04 | Remote backends: SFTP/SSH, FTP/FTPS, WebDAV, S3-compatible object storage, SMB. Connection manager with saved profiles; secrets in the system keyring. | P1 |
| FR-VFS-05 | Nested VFS: an archive inside an archive inside SFTP must work, with a bounded nesting depth and a clear path representation. | P2 |
| FR-VFS-06 | Backends declare capabilities (random read, random write, rename, hardlink, xattr, atomic replace, seek cost); the operation engine adapts strategy rather than assuming POSIX. | P0 |
| FR-VFS-07 | MTP/PTP devices and GVFS mounts are reachable, at minimum by surfacing existing FUSE/GVFS mount points. | P2 |

### 6.5 Functional — viewing, search, tools (FR-TOOL)

| ID | Requirement | Pri |
|---|---|---|
| FR-TOOL-01 | Internal viewer (F3): text with encoding detection and manual override, hex, binary, image, and "auto" mode; search within the viewer; handles multi-GB files without loading them. | P0 |
| FR-TOOL-02 | Quick view panel: the inactive panel shows a live preview of the cursor entry. | P1 |
| FR-TOOL-03 | Internal light editor (F4) with save, encoding and line-ending control; configurable to delegate to an external editor. | P1 |
| FR-TOOL-04 | Search (Alt+F7): name masks, regex, size/date/attribute filters, content search (literal and regex, encoding-aware), search inside archives, and *feed results to panel*. | P0 |
| FR-TOOL-05 | Saved search definitions, reusable as filters. | P2 |
| FR-TOOL-06 | Command line at the bottom of the window that executes in the user's shell with the active panel as cwd, with history, completion, and keys to insert the current filename/path. | P0 |
| FR-TOOL-07 | Embedded terminal panel (toggleable) sharing the active panel's cwd. | P2 |
| FR-TOOL-08 | File associations: open with default application, "Open With" menu built from the desktop-entry database, and internal association overrides. | P0 |
| FR-TOOL-09 | Thumbnails for images, video, PDF, and anything covered by installed `*.thumbnailer` entries; compliant on-disk thumbnail cache. | P1 |
| FR-TOOL-10 | Properties dialog: metadata, permissions, ownership, xattrs, checksums on demand, and per-type extended metadata from content plugins. | P1 |
| FR-TOOL-11 | Command palette listing every registered command with its binding, fuzzy-searchable. | P0 |
| FR-TOOL-12 | Button bar (TC's toolbar) that is user-editable and can invoke commands, external programs, or menus. | P2 |

### 6.6 Functional — configuration and integration (FR-CFG)

| ID | Requirement | Pri |
|---|---|---|
| FR-CFG-01 | All configuration is plain-text TOML under XDG paths, hot-reloaded on change, with a settings UI that edits the same files. | P0 |
| FR-CFG-02 | Keymap is a separate file; the default keymap is TC-faithful; alternative base keymaps (mc, Dolphin-ish) are selectable; user overrides layer on top. | P0 |
| FR-CFG-03 | Import tool for `wincmd.ini` (colours, hotlist, button bar, associations) from an existing TC install. | P2 |
| FR-CFG-04 | Theming: named themes with a documented token set, dark/light following the desktop preference by default; icon theme resolution from the XDG icon theme. | P1 |
| FR-CFG-05 | Clipboard interop: cut/copy files to and from other file managers via `text/uri-list` plus the GNOME and KDE cut-marker conventions. | P0 |
| FR-CFG-06 | Drag and drop within Duet, and to/from other applications, on both Wayland and X11. | P1 |
| FR-CFG-07 | Trash implementing the freedesktop trash specification, including top-level `.Trash-$uid` on other mounts, plus a trash browser. | P0 |
| FR-CFG-08 | `org.freedesktop.FileManager1` D-Bus interface so other applications' "Show in file manager" reaches Duet; single-instance activation. | P1 |
| FR-CFG-09 | CLI: `duet [--left DIR] [--right DIR] [--new-tab] PATH...`, plus `--goto FILE` to open and highlight. | P1 |
| FR-CFG-10 | Localisation infrastructure (Fluent), with English complete and the string catalogue extractable. | P1 |

### 6.7 Functional — plugins (FR-PLUG)

| ID | Requirement | Pri |
|---|---|---|
| FR-PLUG-01 | Plugins are WebAssembly components, loaded out of the host's address space, with no ambient filesystem or network authority. | P1 |
| FR-PLUG-02 | Five plugin classes: **filesystem** (mount a VFS backend), **packer** (archive format), **content** (custom columns and metadata fields), **viewer** (custom preview), **command** (register commands and menu items). The first four mirror TC's WFX/WCX/WDX/WLX. | P1 |
| FR-PLUG-03 | Capability grants are declared in the manifest, shown to the user at install time, and enforced at the host boundary. | P1 |
| FR-PLUG-04 | A plugin registry (a git-hosted index) with install/update/remove from inside the app, plus local `--dev` loading from a directory. | P2 |
| FR-PLUG-05 | An SDK crate and a `cargo generate` template such that a "custom column" plugin is under 50 lines. | P1 |
| FR-PLUG-06 | A misbehaving plugin (panic, infinite loop, memory blowup) degrades its own feature only; fuel/epoch limits and memory caps are enforced. | P1 |

### 6.8 Non-functional (NFR)

| ID | Requirement | Target | Measurement | Pri |
|---|---|---|---|---|
| NFR-01 | Cold start to interactive | ≤ 150 ms | `hyperfine` on warm page cache, instrumented "first frame with real listing" marker | P0 |
| NFR-02 | Keystroke-to-pixel latency | p50 ≤ 6 ms, p99 ≤ 12 ms | In-process frame instrumentation; cross-checked with a high-speed camera once | P0 |
| NFR-03 | Directory listing, 100k entries | first paint ≤ 100 ms, fully sorted ≤ 400 ms | Bench harness on tmpfs and ext4 | P0 |
| NFR-04 | Directory listing, 1M entries | usable (scrollable, sortable) ≤ 3 s, no UI stall > 16 ms | Bench harness | P0 |
| NFR-05 | Scroll performance | sustained monitor refresh rate on 1M rows | Frame-time histogram, no frame > 8.3 ms at 120 Hz | P0 |
| NFR-06 | Memory | ≤ 150 MB RSS with two panes × 100k entries and thumbnails off | `/proc/self/status` sampling in bench | P0 |
| NFR-07 | Copy throughput | ≥ 95% of `cp` for large files; ≥ 80% of `cp -a` for 100k small files | Bench against coreutils on the same disk | P0 |
| NFR-08 | Data integrity | zero loss/corruption across the crash-injection suite | §14.4 suite must pass 100% | P0 |
| NFR-09 | Binary size | ≤ 40 MB stripped, ≤ 25 MB for the core without bundled archive codecs | CI check | P1 |
| NFR-10 | Startup dependencies | runs on a minimal Wayland or X11 session with no GTK/Qt/KDE runtime | Container test matrix | P0 |
| NFR-11 | Accessibility | **keyboard-complete (no mouse-only actions) is P0** — load-bearing for both P1 (TC refugee, keyboard-first by definition) and P3 (developer, "sub-frame latency... doesn't break flow" implies never reaching for a mouse); screen-reader support is a documented gap with a tracked plan (P2, tracked as R-G4/B-1) | Manual audit; §17 OQ-4 | P0 (keyboard) / P2 (screen-reader) |
| NFR-12 | Crash rate | < 0.1% of sessions in beta telemetry (opt-in only) | Optional crash reporter | P2 |

## 7. Technology selection

### 7.1 The question actually being asked

"Is GPUI a good base for this?" splits into three:

1. Can GPUI render a 1M-row virtualised table at 120 Hz with sub-frame input latency on Linux? — **Almost certainly yes.** That is precisely the workload Zed's editor and project panel exercise, and the framework is built around a retained entity model with an immediate-mode element tree and GPU-side quad/text batching.
2. Does GPUI give a file manager the *platform integration* it needs — clipboard with custom MIME types, cross-application drag and drop, native-ish dialogs, accessibility? — **Unknown, and this is the real risk.** These are editor-irrelevant capabilities, so Zed has had no pressure to build them. See §7.4.
3. Is the toolkit even the hard part? — **No.** Perhaps 20–25% of the effort in this document is UI. The VFS layer, the operation engine, and the plugin runtime dominate, and they are toolkit-independent.

Answer 3 dictates the architecture: build the core so it does not know GPUI exists (§7.5, ADR-002).

### 7.2 GPUI: what it is today

GPUI is a hybrid immediate/retained-mode, GPU-accelerated Rust UI framework from the Zed team. Relevant current facts:

- It is published to crates.io as `gpui`, with platform backends split into `gpui_platform` (feature-gated `wayland`, `x11`, `font-kit`). It remains **pre-1.0 with frequent breaking changes**, and the maintainers say so explicitly.
- State lives in `Entity<T>` handles owned by the framework; views are entities implementing `Render`; elements are styled with a Tailwind-like builder API; layout is Taffy-based flexbox.
- It ships an action/keybinding system (named actions dispatched through a focus tree with context predicates) — a near-exact match for FR-CFG-02 and G-4.
- It provides a foreground/background executor pair integrated with the platform event loop, and `TestAppContext` for headless UI testing (which makes §14.3 possible).
- **`gpui-component`** (community, by Longbridge) supplies the widget layer: virtualised `Table` and `List`, dock/panel layout with resizable and tiled arrangements, input, select, combobox, context menus, dialogs, notifications, markdown rendering, a theme system, and a tree-sitter-backed code editor component. This is a very large head start — the virtualised table alone is the single most important widget in this product.

### 7.3 Alternatives considered

| Option | Verdict |
|---|---|
| **GPUI + gpui-component** | **Chosen.** Best latency ceiling; virtualised table and dock layout exist; keymap/action system matches our command model; Rust ecosystem for the core is excellent. |
| Iced | Elm-ish, mature-ish, pure Rust, good Wayland story. Weaker virtualised-table story; retained/immediate hybrid ergonomics for a huge table are less proven. Viable fallback. |
| Slint | Excellent tooling and a real designer story; embedded focus. DSL boundary adds friction for a keyboard-command-heavy app. |
| egui | Simplest, truly immediate mode. Text rendering and native integration are the weak spots for a shipping desktop app. |
| Qt (via cxx-qt) / KDE Frameworks | Best integration and the widest protocol reach (KIO). But it is Krusader's position, and it re-imports the weight the product exists to avoid. |
| GTK4 (gtk-rs) | Great integration, `GtkColumnView` is virtualised. Loses the differentiator: it will feel like other GTK apps, and GTK's input-to-paint path is not the target. |
| Tauri/Electron | Rejected on NFR-01/02/06 grounds. |

**ADR-001: Use GPUI + gpui-component for the shell.** **Accepted, unconditionally, at G0 (2026-08-10).** All Phase 0 spikes (S-1…S-8) are complete; neither kill criterion fired — see `documentation/spikes/G0-feasibility-report.md` for the full consolidation. S-2 (clipboard) and S-3 (drag-and-drop) both found real gaps in GPUI's native API surface, but both have costed, tractable workarounds well inside the ~10-day threshold that would have triggered a revisit (5–7 days and "defer outbound to P1" respectively) — the Iced fallback is not invoked. Two items carry forward as open validation work rather than architecture risk: NFR-05's 120Hz frame-time target is unverified (no 120Hz display was available during Phase 0) and must be re-checked on real hardware before T-4.2.1 signs off; §7.4 R-G10/R-G11 track this.

**ADR-002: The core is UI-framework-agnostic.** No crate below `duet-ui` may depend on `gpui`. Cross-layer communication is by plain Rust types, channels, and a small `Executor` trait the shell implements. Consequence: swapping the shell costs the UI crates only (~25% of the codebase), and the core is testable headlessly and reusable from a future TUI or CLI.

**ADR-003: Pin GPUI to a specific version and update deliberately.** Given documented breaking changes, pin an exact version, keep a `gpui-compat` shim module for anything churn-prone, and schedule bumps as explicit tasks with a compile-and-smoke gate rather than picking them up implicitly.

**ADR-004: Plugins are WebAssembly components, not native `.so`/`.dll` loading.** **Accepted, finalized at G2 (2026-08-11)** — S-7's spike (`documentation/spikes/S-7.md`) measured host↔guest call overhead at 0.76–1.16µs median across six runs, 60–130x under the 100µs budget FR-PLUG-06 needs for a per-row content-plugin call, and confirmed epoch-based interruption actually kills a runaway `loop {}` guest in ~2s without destabilizing the host process. Both of S-7's AC items passed with wide margin, so nothing about WASM's performance ceiling threatens FR-PLUG-01's "no ambient filesystem or network authority" security model or FR-PLUG-06's misbehaving-plugin isolation — the two things a native `.so` (in-process, full ambient authority, a panic takes down the host) structurally cannot provide. `plugins-sdk/wit/` (T-2.6.1) already defines and validates all five plugin-class interfaces against this decision; there is no remaining design question here, only implementation (Phase 8).

**ADR-005: Duet owns its trash, clipboard, and mount integration directly rather than depending on GIO/GVFS.** **Accepted, finalized at G2 (2026-08-11)** — this was "Proposed" pending S-2's clipboard spike, which is now in: GPUI's native clipboard API cannot carry custom MIME types at all (confirmed at both the type and Wayland-backend level, `documentation/spikes/S-2.md`), so *some* direct protocol-level ownership was already forced regardless of GIO. Given that, going the rest of the way — trash via a direct freedesktop trash-spec implementation (§9.10) rather than `gio_file_trash`, mounts via `udisks2`/`zbus` rather than `GVolumeMonitor` — avoids a second, heavier dependency (GLib/GIO) for a problem already solved at the protocol level for clipboard, and keeps `duet-platform` honestly reflecting what it does (talks to `wl_data_device`, freedesktop specs, and D-Bus interfaces directly) rather than wrapping a GNOME-specific abstraction that itself wraps those same things. The cost — reimplementing what GIO gives for free — is real but bounded and already partly paid: S-2's `smithay-client-toolkit` prototype is the pattern the rest of `duet-platform` follows. *Addendum (T-5.3.3, 2026-09-09): once ADR-007 had gpui vendored, the clipboard went in as a small patch to gpui's own data-device code (`ClipboardEntry::Custom`, `vendor/README.md`) rather than a second Wayland client beside it; `duet-platform::clipboard` owns only the formats.*

**ADR-006 / OQ-5: Hybrid — `opendal` for S3/WebDAV/FTP, hand-rolled for SFTP and SMB.** **Decided at G2 (2026-08-11).** Not a strict either/or: `design.md` §7.5's dependency list already separated `russh`/`libssh2` (SFTP) from `opendal` (S3/WebDAV/FTP breadth) before this ADR was formally written, and that split holds up under scrutiny rather than being an oversight to resolve one way —
- **S3, WebDAV, FTP/FTPS via `opendal`**: these are exactly the protocols where `opendal` earns its dependency weight — broad, actively-maintained backend coverage Duet has no differentiated reason to reimplement, and FR-VFS-04's P1 priority means engineering time is better spent on the operation engine (Phase 5, the actual differentiator) than re-solving S3 multipart upload semantics. `opendal`'s own `Operator` abstraction is *not* exposed directly through `duet-vfs`; each protocol gets a thin `FileSystem` adapter (T-7.1.x) translating `opendal`'s capability/error model into Duet's own (`Caps` bitflags, `ErrorKind` taxonomy, `AsyncWriteCommit`'s write-then-atomic-publish split) — `opendal` is an implementation detail behind `duet-vfs`'s existing trait (T-2.2.2), never a leak into the rest of the app.
- **SFTP via `russh`, hand-rolled `FileSystem` adapter**: SFTP is P1 and, per persona P2 ("the power sysadmin... over SSH"), a primary workflow rather than a nice-to-have — worth the extra control over connection pooling, resumable uploads (`APPEND_RESUME` capability), and host-key/TOFU handling (§13) that a generic abstraction would make harder to get exactly right. `opendal` support for SFTP has also historically lagged its S3/WebDAV/FTP support in maturity, reinforcing the split rather than complicating it.
- **SMB, hand-rolled**: no mature pure-Rust `opendal` SMB backend exists as of this writing; a hand-rolled or FFI-wrapped (`libsmbclient`) adapter is the only real option regardless of this ADR's outcome.

This closes OQ-5 (§17) and resolves it as the owner-less "G2" deadline required.

**ADR-007: Vendor-and-patch `gpui` and `blade-graphics` for the Wayland out-of-date swapchain freeze.** **Accepted (2026-09-04).** UAT on GNOME/Mutter found the window freezing (still visible, never repainting) some seconds after a maximize. Root cause, established from `WAYLAND_DEBUG` traces and a programmatic reproduction: once a maximized/fullscreen window covers the whole output, Mutter re-evaluates it for direct scanout and sends new `zwp_linux_dmabuf_feedback_v1` tranches; Mesa retires the Vulkan swapchain on any such change, and from then on every `vkAcquireNextImageKHR` returns `VK_ERROR_OUT_OF_DATE_KHR` until the client recreates it. `blade-graphics 0.7.1` hands gpui a placeholder frame in that case and `gpui 0.2.2`'s `BladeRenderer::draw` never checks for it or reconfigures, so the window never presents again. Neither upstream has a fix (0.2.2 is the latest published gpui; blade `main` still returns the placeholder). The fix is the ordinary Vulkan contract, recreate-and-reacquire, and is two hunks totalling ~20 lines, but it lives inside vendored code. Options weighed: (a) drop maximize/fullscreen from Duet's own chrome (shipped briefly as a stopgap, PR #58, superseded) — hides one trigger but not the defect, since any dmabuf-feedback change (un-maximize, fullscreen, a compositor scanout decision on a merely output-sized window) hits the same path; (b) an app-level workaround — impossible without the renderer's private state, and detecting the condition would mean scraping a dependency's log line; (c) fork-and-patch. (c) it is, kept as small as it can be: byte-for-byte copies of the two crates.io releases under `vendor/`, stripped of non-build files, with the patched hunks marked `DUET PATCH`, wired through `[patch.crates-io]` so no crate's declared version changes and ADR-002/R-G7's isolation is untouched. The cost is honest and bounded: every ADR-003 bump of either crate must re-apply or retire the hunks, and `vendor/README.md` carries the recipe plus a no-click verification run (`DUET_DEBUG_CHROME_CYCLE_MS`, a diagnostics-only hook in `duet-ui::workspace::run`) so the bump gate can prove the freeze stays fixed on the real compositor. *Addendum (2026-12-30): `xattr 0.2.3`, a dependency of gpui's, is vendored the same way, with one hunk, so that it builds against a libc without `ENOATTR` and zbus can be moved off RUSTSEC-2026-0724 and -0740 (`vendor/README.md`).*

**ADR-008: Archive formats live in their own crate, `duet-archive`, behind one framework.** **Accepted (2026-12-23, T-6.1.2).** `duet-vfs` keeps the trait, the mount table and the router; formats are a separate crate that depends on it and registers with the table through `MountProvider` (`ArchiveProvider<F>` implements `TypedProvider` for any `ArchiveFormat`). Reasons: codecs are the heaviest and most churn-prone dependencies (zip, 7z, xz, zstd) and must be feature-gated for NFR-09 without touching the VFS core; the parsers are the main untrusted-input surface and get their own fuzz targets (T-6.1.7); and every format shares one sanitiser (`MemberPath`), one tree with one duplicate/conflict/symlink policy (`ArchiveIndex`), one set of resource limits (`ArchiveLimits`) and one read-only `FileSystem` (`ArchiveFs`), so a format implements only probe, parse (async, or blocking on the blocking pool for codec libraries) and open-member (with a per-mount state for solid and streaming decoders), and cannot skip the safety checks. Every node the tree creates, implicit parent directories included, counts against `max_nodes`; at the default limits an index can reach 700–830 MB (measured by the safety audit with archives built to hit every cap). `MountState` is shared by concurrent member reads, so a shared solid decoder must be locked and checked for position. The plugin packer (T-8.1.5) registers through the same `MountProvider`. The read-only conformance checks moved into `duet_vfs::conformance` (feature `conformance`) so backend crates run them against themselves. Member names never become host paths: extraction copies from the archive tree through the ordinary copy engine (T-6.1.9/T-6.1.10).

### 7.4 GPUI risk register (specific, not generic)

**Updated post-G0 (2026-08-10) with measured findings from `documentation/spikes/S-1.md`…`S-8.md`, consolidated in `documentation/spikes/G0-feasibility-report.md`.** Rows marked *(measured)* have moved from anticipated risk to known, costed fact.

| ID | Risk | Impact | Mitigation |
|---|---|---|---|
| R-G1 | Pre-1.0 breaking changes churn the UI layer | Medium, recurring | ADR-003 pinning; `gpui-compat` shim; UI layer kept thin. Not exercised by Phase 0 (single-version pin throughout) — status unchanged. |
| R-G2 | *(measured)* Clipboard cannot carry `text/uri-list` and the GNOME/KDE cut markers | **Confirmed — GPUI's `ClipboardItem`/`ClipboardEntry` API has no custom-MIME-type path at all, and the Wayland backend only ever offers plain text for clipboard (as opposed to drag-and-drop, where `text/uri-list` is already wired).** | S-2 built and self-verified a `smithay-client-toolkit`/`wl_data_device` fallback that round-trips `text/uri-list` + `x-special/gnome-copied-files` + `application/x-kde-cutselection` correctly. **Estimated integration cost: 5–7 engineer-days** (Wayland only; X11/`x11rb` support is the largest unbudgeted remainder). Feed into T-5.3.3's estimate. |
| R-G3 | *(measured)* Cross-application drag and drop absent or one-directional | **Confirmed one-directional.** Inbound (external app → Duet) is fully implemented natively in gpui 0.2.2 on both Wayland (`wl_data_device`) and X11 (XDND) — works with zero extra code via `on_drop::<ExternalPaths>()`. Outbound (Duet → external app) has no source/start-drag implementation anywhere in the crate. | S-3's source-level analysis (not a live test — see G0 report) is conclusive: inbound needs no mitigation. Outbound is **deferred to P1** per this row's own documented fallback; recommended path is an upstream `gpui` contribution (the connection is already owned cleanly on GPUI's side) rather than a second independently-driven Wayland connection, which risks corrupting GPUI's own event loop. |
| R-G4 | No accessibility tree (AT-SPI) | Medium — NFR-11 | Ship keyboard-complete; document the gap; investigate AccessKit's AT-SPI adapter and, if viable, upstream to GPUI post-1.0. Not exercised by Phase 0. |
| R-G5 | Font/icon/cursor theme integration weaker than native toolkits | Low–Medium | Read fontconfig for the UI font, XDG icon theme for icons, XCursor for cursors; verify on the compositor matrix. Not exercised by Phase 0. |
| R-G6 | HiDPI, fractional scaling, multi-monitor mixed-DPI defects | Medium | Test matrix in §14.5; these are known-hard on Wayland and must be tested continuously, not at the end. Not exercised by Phase 0. |
| R-G7 | `gpui-component` is a single-maintainer-ish community project tracking a moving upstream | Medium | Vendor a pinned copy; keep our usage inside a `duet-widgets` façade so a fork or replacement is local. Not exercised by Phase 0 (only one version used throughout). |
| R-G8 | *(partially measured)* IME/complex text input in the path bar and rename fields | Low–Medium, plus **one confirmed real gap**: `gpui-component` 0.5.1's `Input` lays out RTL text (Arabic/Hebrew tested) in pure logical order with no BiDi visual reordering. | S-6: 4000-char paste, emoji/ZWJ/skin-tone/flag sequences, and IME marked-text plumbing (`replace_and_mark_text_in_range`) all pass headlessly via `gpui::TestAppContext`. GPUI's IME support is real (Wayland `zwp_text_input_v3`, X11 XIM, XKB compose-table dead keys), not stubbed. RTL BiDi gap needs an owner decision (fix upstream, or accept as documented 1.0 limitation) before T-4.3.4. Live multi-keystroke CJK composition is *structurally* untestable by any automated harness — it's IME-engine-mediated, several process hops from GPUI — and remains deferred to T-4.3.4's manual acceptance pass, not merely postponed for convenience. |
| R-G9 | Native file/folder chooser needed for some flows | Low | Use `xdg-desktop-portal` via zbus; also acceptable to use Duet's own chooser. Not exercised by Phase 0. |
| R-G10 | *(new, from S-1)* `gpui-component`'s own initialization cost (font enumeration via cosmic-text, theme init) consumes ~248MB RSS **before any application window, data, or table exists** | Medium — eats ~83% of NFR-06's 300MB single-pane budget before Duet's own data structures are counted | Not previously anticipated as its own risk (§7.4 originally treated RSS purely as a data-scaling concern). Needs either an NFR-06 renegotiation acknowledging this floor, or an investigation into whether `gpui-component`'s init cost can be reduced (e.g. lazy font enumeration). Track before T-4.1.1/T-4.2.1. |
| R-G11 | *(new, from S-1)* NFR-05 (sub-8.3ms frame time at 120Hz) has **not been empirically validated** — every display available during Phase 0 was capped at 60Hz | Medium — this is the product's core differentiator, currently resting on an assumption | S-1's harness (`spikes/s1-virtualised-table/`) measured GPUI's own per-cell render cost at ~60µs/frame (well under budget) but could not measure true end-to-end display-refresh frame time. Re-run S-1's harness on genuine 120Hz hardware before T-4.2.1's AC is signed off — do not treat this as passed by default. |

### 7.5 Language and dependency policy

Rust, edition 2024, latest stable. Dependency additions require a note in the ADR log covering: license, maintenance signal, transitive weight, and whether it can be feature-gated. Archive and network codecs are feature-gated so the base binary stays inside NFR-09.

Notable intended dependencies: `tokio` (I/O and the operation runtime), `rustix` (raw syscalls without libc unsafety sprawl), `notify` (inotify), `walkdir`/custom traversal, `rayon` (bulk stat/hash), `zbus` (D-Bus: udisks2, portals, FileManager1), `keyring`/`secret-service` (credentials), `wasmtime` (plugins), `russh` or `libssh2` (SFTP), `opendal` (S3/WebDAV/FTP breadth), `zip`/`tar`/`sevenz-rust2`/`unrar` (archives), `image` (decode), `blake3`/`sha2` (hashing), `fluent` (i18n), `serde`/`toml`, `tracing`.

## 8. Architecture

### 8.1 Crate layout

```
duet/
├── crates/
│   ├── duet-types/        # VPath, EntryId, Metadata, Capabilities, error taxonomy. No deps beyond std/serde.
│   ├── duet-vfs/          # FileSystem trait, registry, mount table, path resolution
│   │   ├── mount/         #   MountTable, MountProvider registry, leases, spill cache, router `Vfs` (T-6.1.1)
│   │   ├── local/         #   POSIX backend (the fast path)
│   │   ├── archive/       #   (empty: archive formats live in duet-archive, ADR-008)
│   │   └── remote/        #   sftp, ftp, webdav, s3, smb
│   ├── duet-archive/      # archive formats as read-only filesystems: probe, index, MemberPath sanitiser, limits, ar, zip, tar family (ADR-008)
│   ├── duet-ops/          # operation engine: planner, executor, journal, queue, conflict policy
│   ├── duet-index/        # directory model: listing, watching, sorting, filtering, caching
│   ├── duet-search/       # name + content search, mask/regex compiler, result streaming
│   ├── duet-meta/         # mime detection, icon lookup, thumbnails, desktop entries, associations
│   ├── duet-commands/     # command registry, keymap parsing/resolution, command palette index
│   ├── duet-config/       # settings, themes, hotlist, persistence, hot reload
│   ├── duet-plugin/       # wasmtime host, WIT bindings, capability enforcement, registry client
│   ├── duet-platform/     # clipboard, DnD, trash, mounts, D-Bus, polkit helper client, portals
│   ├── duet-widgets/      # GPUI façade over gpui-component (isolation layer for R-G7)
│   ├── duet-ui/           # panels, tabs, dialogs, viewer, editor, palette — the only GPUI-aware layer
│   └── duet/              # binary: wiring, CLI, single-instance, lifecycle
├── helpers/
│   └── duet-privileged/   # small setuid-free polkit-activated helper for FR-OPS-13
├── plugins-sdk/           # WIT definitions + Rust SDK + template
├── benches/               # criterion + custom harnesses for NFR-01..07
└── tests/                 # integration, conformance, fault-injection suites
```

Dependency rule (CI-enforced by `cargo-deny`-style graph lint): `duet-ui` and `duet-widgets` may depend on `gpui`; **nothing else may**.

### 8.2 Process and thread model

- **Main/UI thread.** Runs GPUI's event loop and the foreground executor. Does no I/O, no `stat`, no hashing, no syscalls that can block on a network filesystem. Ever. This one rule is most of NFR-02.
- **Startup sequence.** `duet_ui::run` reads every config document the shell needs to start (`settings.toml`, `session.json` and a `stat` per restored tab, `hotlist.toml`, the interrupted-operation journal scan, both theme files) once, as `StartupConfig`, *before* it marks the UI thread and opens the window; the workspace and the app-wide installs read fields of it, never files. Later changes arrive through `duet_config::watch` on a background thread, or are written by the app itself through the settings and state writers; anything else read after startup (mask and command-line history, icon tables, sort settings, a theme file after a light/dark switch) is read on the core runtime and handed back over a channel.
- **I/O runtime.** A multi-threaded Tokio runtime for VFS work: listings, remote protocols, archive reads. Sized to `min(8, cpus)`.
- **Operation workers.** Separate from the I/O runtime so that a saturated copy queue cannot starve interactive listing. Default concurrency: one worker per distinct *device* for rotational media (detected via `/sys/block/*/queue/rotational`), up to four for NVMe, configurable.
- **CPU pool.** Rayon for hashing, thumbnail decode, bulk sort, and content search.
- **Plugin host.** In-process `wasmtime` engine but with per-instance fuel/epoch interruption and memory limits; each plugin instance is pinned to the I/O runtime, never the UI thread. A future out-of-process mode is designed for but not built (§9.9).

Message flow is one-directional: UI → command → core service (async task) → event stream → UI applies a diff. No core component holds a UI handle; the UI subscribes.

### 8.3 High-level component diagram (textual)

```
        ┌──────────────────────── duet-ui (GPUI) ────────────────────────┐
        │  Workspace                                                     │
        │  ├── PanelView(left)   ── TabStrip ── FileTable(virtualised)    │
        │  ├── PanelView(right)  ── TabStrip ── FileTable/QuickView       │
        │  ├── CommandLine · FunctionBar · StatusBar · OperationTray      │
        │  └── Overlays: palette, dialogs, viewer, editor, search         │
        └───────▲──────────────────────────────────┬─────────────────────┘
                │ events (diffs, progress, errors)  │ commands
        ┌───────┴──────────────────────────────────▼─────────────────────┐
        │ duet-commands  (registry · keymap · dispatch · palette index)   │
        └───────┬──────────────────────────────────┬─────────────────────┘
                │                                  │
     ┌──────────▼─────────┐  ┌────────────────┐  ┌─▼───────────────────┐
     │ duet-index         │  │ duet-ops       │  │ duet-search         │
     │ listing/watch/sort │  │ queue/journal  │  │ name+content        │
     └──────────┬─────────┘  └────────┬───────┘  └─┬───────────────────┘
                └──────────┬──────────┴────────────┘
                           ▼
                 ┌───────────────────┐        ┌──────────────────┐
                 │ duet-vfs          │◄───────┤ duet-plugin      │
                 │ local/archive/net │        │ wasm host + caps │
                 └─────────┬─────────┘        └──────────────────┘
                           ▼
        ┌──────────────────────────────────────────────────────────┐
        │ duet-platform: trash · clipboard · DnD · udisks2 · portal │
        └──────────────────────────────────────────────────────────┘
```

## 9. Component design

### 9.1 `duet-vfs` — the virtual filesystem layer

The central abstraction. Everything above it addresses files by `VPath`, never by `std::path::Path`.

```rust
/// Location within a mounted filesystem. Rendered as e.g.
///   file:///home/u/x.zip           (a local file)
///   zip:file:///home/u/x.zip!/a/b  (inside that archive)
///   sftp://host/srv/logs           (remote)
pub struct VPath { mount: MountId, inner: UnixPathBuf }

bitflags! {
    pub struct Caps: u32 {
        const RANDOM_READ      = 1 << 0;  // seekable reads
        const RANDOM_WRITE     = 1 << 1;
        const RENAME           = 1 << 2;
        const ATOMIC_REPLACE   = 1 << 3;  // rename-over semantics
        const HARDLINK         = 1 << 4;
        const SYMLINK          = 1 << 5;
        const XATTR            = 1 << 6;
        const PERMISSIONS      = 1 << 7;
        const TIMESTAMPS       = 1 << 8;
        const SPARSE           = 1 << 9;
        const REFLINK          = 1 << 10;
        const WATCH            = 1 << 11; // can push change events
        const CHEAP_STAT       = 1 << 12; // stat is not a round-trip
        const APPEND_RESUME    = 1 << 13; // interrupted writes can resume
        const CHEAP_SEEK       = 1 << 14; // seeking costs ~lseek, no re-decompression (T-6.1.1)
    }
}

#[async_trait]
pub trait FileSystem: Send + Sync {
    fn scheme(&self) -> &'static str;
    fn caps(&self) -> Caps;
    /// Per-path caps (default: `caps()`); the router answers for the backend serving `p`.
    fn caps_for(&self, p: &VPath) -> Caps { self.caps() }
    /// Read-order key (solid block / stream offset); `None` = order does not matter.
    fn read_locality(&self, p: &VPath) -> Option<u64> { None }
    /// Streaming listing: the panel renders the first chunk before the last arrives.
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>>;
    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata>;
    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>>;
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>>;
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()>;
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()>;
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()>;
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()>;
    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>>;
    /// Backend-accelerated same-filesystem copy; returns Unsupported to fall back.
    async fn server_side_copy(&self, from: &VPath, to: &VPath) -> Result<CopyOutcome>;
}
```

Design notes:

- **`AsyncWriteCommit`** separates writing from publishing. Implementations write to a temporary sibling and `commit()` renames over the destination (`ATOMIC_REPLACE`), or, where that is impossible (FTP), write in place and report reduced durability so the engine can warn.
- **Capability-driven strategy, not capability-driven refusal.** If `REFLINK` is absent, the engine degrades to `copy_file_range`, then to buffered copy. If `CHEAP_STAT` is absent (SFTP, S3), the listing engine batches metadata and the sorter tolerates late-arriving fields rather than blocking. The engine asks what a backend can do at a path (`caps_for`), never which one it is: `scripts/check-ops-backend-agnostic.sh` keeps it so (T-6.1.10).
- **`ListOpts`** carries which metadata fields the caller actually needs. A brief-mode panel asks for names only; a full-mode panel asks for size/mtime/mode. On remote backends this is the difference between one round trip and ten thousand.
- **Mount table.** `MountId → Arc<dyn FileSystem>`, plus the parent link that makes nesting work (`zip:` mounted *on* a `file:` path). Reference-counted; an archive mount is torn down when the last tab, operation, and viewer referencing it are gone.
  As built (T-6.1.1, `duet_vfs::mount`): roots (`file:`, a remote host) are registered on the `MountTable`; a nested mount is opened on first use by the `MountProvider` registered for its scheme (archive formats register from `duet-archive`, ADR-008; the plugin packer T-8.1.5 reuses the trait). Users hold RAII `MountLease`s — tabs, jobs, the viewer, and every child mount on its parent — and the last one dropped tears the mount down; its parsed index stays in a small LRU keyed by `MountId` and is reused while the container's size and mtime are unchanged, so re-entering an archive does not re-parse it. Depth is capped by `vfs.max_nesting` (default 5) with a `Fatal` error raised before anything is read. A provider that needs `RANDOM_READ` from a parent that lacks it gets a private local copy under `$XDG_CACHE_HOME/duet/mounts/` (per-instance, `flock`-owned, swept at startup). Teardown triggered on the UI thread defers its I/O (closing the backend, removing spill files) to the next reap on the core runtime. A debug build reports leases still held at shutdown (`MountTable::leak_report`). Providers implement `TypedProvider` (a named index type, an optional cheap `revalidate` of a cached index) and receive `MountOptions` — a `SecretSource` for encrypted containers (`ErrorKind::NeedsPassword`/`BadPassword`) and a `CancelToken`; blocking parser libraries read through `BlockingSource` inside `spawn_blocking`. Mount ids are canonicalised lexically so one container is one mount, and `..` cannot climb out of an archive. Spill copies happen when the parent lacks `RANDOM_READ` or `CHEAP_SEEK`, run on the blocking pool, stay within a byte budget (a tenth of the cache volume by default, counting copies still being written against free space), are handled fd-relative below a root opened without following symlinks, and reach the provider as an open descriptor, never a path to reopen. Passwords are `zeroize`d. Opens are single-flight per mount and refused on the UI thread.
- **Router.** `duet_vfs::mount::Vfs` implements `FileSystem` over the whole table by dispatching each call on its path's `MountId`, opening nested mounts on demand and holding a lease for the call (and for any reader, writer, sync handle or listing it returns). It answers `caps()` with the empty set and `caps_for(p)` per backend; cross-mount `rename`/`link` fail with `ErrorKind::CrossMount` (the virtual `EXDEV`) and `server_side_copy` across mounts is `Unsupported`, so the engine falls back to copy-then-remove. The executor and the panels address files through it instead of `LocalFs` from Phase 6 on. A job reads archives through a pinned router (`Vfs::pin`, T-6.1.10): it holds a lease on each source archive and on those around it, goes to exactly those mounts and to no other archive, and compares the container's file again at each member's end; one that changed or is gone is `Fatal` with `mount::ArchiveChanged` as the source, never `Retryable`. `MountLease::container` names the outermost file as it was opened (`duet_types::ContainerStamp`, for the plan and a later resume), and `ContentTraits` says per entry whether reading it takes a password and whether its owner and mode are somebody else's.
- **Archives (T-6.1.2, ADR-008).** An archive mount is a read-only `ArchiveFs` over an in-memory `ArchiveIndex` built by its format under `ArchiveLimits`. It claims `CHEAP_STAT` plus the member-stream caps the format derives from the container's (`ar`: `RANDOM_READ | CHEAP_SEEK`) and nothing that writes; mutations are refused with `Fatal`. Member names pass through `MemberPath` (no `..`, absolute, drive-prefixed, NUL or overlong names; CP437/UTF-8 decoding); rejected members are left out and recorded; symlinks resolve only inside the archive.
- **Tar family (T-6.1.4).** One `tar:` scheme; the codec (none, gzip, bzip2, xz, zstd) is chosen by magic bytes. A tar has no directory, so mounting walks the whole stream once on the blocking pool (cancellable; the ratio limit applies to the decompressed bytes as they come). While a compressed stream is walked its codec records checkpoints into a seek index kept with the archive's index (and so in the mount table's index cache): zran-style deflate checkpoints (bit offset + 32 KiB window) and gzip member starts, zstd frame starts, xz block starts, bzip2 stream starts. A member read starts at the nearest checkpoint or continues an idle decoder the mount keeps; a decoder is owned by one stream at a time, so concurrent reads never mix members and reads in `read_locality` order are O(n). Plain members are byte ranges of the container (`RANDOM_READ | CHEAP_SEEK`); compressed ones claim `RANDOM_READ` only. Single-frame zstd / single-block xz / single-stream bzip2 have one checkpoint; for those a spill cache in the mount table's spill area (`MountOptions::scratch`, private budgeted scratch files) keeps the last 512 MiB of the stream (written while indexing) and, once a member of 1–256 MiB is read again, that member, so only the first two reads of an earlier member decompress from the start (`known_issues.md`). Decoder memory is budgeted per mount (512 MiB), and every member read checks the container is still the indexed file (size, mtime, dev, ino; `duet-archive` `container.rs`, all formats), failing `Retryable` otherwise.
- **Local backend fast path.** Uses `getdents64` through `read_dir`, exploits `d_type` to skip `stat` for entries where the panel doesn't need more, and issues `statx(AT_STATX_DONT_SYNC)` in parallel batches on the CPU pool for the rest. All path traversal uses `*at` syscalls relative to an open directory FD to avoid TOCTOU and repeated path walks.

### 9.2 `duet-index` — listing, watching, and the panel model

Each panel tab owns a `DirectoryModel`:

```
DirectoryModel {
    entries:    EntryStore,      // struct-of-arrays, see below
    order:      Vec<u32>,        // sorted+filtered indices — this is what the table renders
    selection:  RoaringBitmap,   // by stable EntryId
    cursor:     EntryId,
    generation: u64,             // bumped on every mutation; drives cheap diffing
}
```

- **Struct-of-arrays.** Names in one interned arena (`Box<str>` slabs, no per-entry `String` allocation), sizes in a `Vec<u64>`, times in a `Vec<i64>`, flags in a `Vec<u32>`. Sorting permutes `order`, never the data. This is what makes 1M entries feasible inside NFR-06.
- **Streaming population.** `read_dir` chunks arrive on the I/O runtime and are applied to the model on a fixed cadence (one flush per frame, max), so a huge directory paints progressively instead of stalling.
- **Sorting.** Locale-aware collation with a natural-numeric mode, precomputed sort keys for the active column so comparisons are integer or byte-slice compares. Stable across refreshes so the cursor doesn't jump.
- **Watching.** `notify`/inotify with a 50 ms debounce and coalescing; `IN_Q_OVERFLOW` triggers a full rescan; network and FUSE mounts fall back to interval polling with a configurable period. Backends that lack `WATCH` get polling from this layer, not from the backend.
- **Directory sizes.** Computing a directory's recursive size is an explicit, cancellable background job (Space key, or "calculate all"), with results cached by `(dev, ino, mtime)` and invalidated by watch events.
- **Quick-search regime (FR-NAV-13).** A small piece of transient state on the tab (query buffer, last-keystroke timestamp, active flag), not part of `DirectoryModel` itself since it's UI-session state, not data. Scoring reuses a fuzzy-subsequence matcher (`nucleo` — the same crate family Zed/GPUI's own fuzzy finder already depends on transitively, so no new dependency weight — or `fuzzy-matcher` as a lighter fallback) run over the current `order` slice's visible names on every keystroke; O(entries) per keystroke is fine at panel scale (even 1M rows is a cheap linear scan for a subsequence matcher, unlike a full sort). The idle-timeout reset is a simple `cx.spawn` timer reset on each keystroke, cancelled on exit-regime.

### 9.3 `duet-ops` — the operation engine

The most safety-critical component. Structure: **plan → execute → journal**.

**Planning.** A job is a `Plan`: a materialised, ordered list of `Step`s produced by walking the source set. Planning is itself async and cancellable and produces the totals (files, bytes) that make honest progress possible. Steps are concrete: `CreateDir`, `CopyFile`, `Reflink`, `Rename`, `Link`, `SetMeta`, `Remove`, `Verify`.

**Copy strategy ladder** (local → local):

1. `ioctl(FICLONE)` — instant, if same filesystem supports reflink (btrfs, xfs with reflink=1, bcachefs).
2. `copy_file_range(2)` — kernel-side copy, avoids userspace bounce.
3. Sparse-aware buffered copy: `SEEK_HOLE`/`SEEK_DATA` to skip holes, 1–4 MiB buffers, `posix_fadvise(POSIX_FADV_DONTNEED)` on the source behind the read cursor so a 200 GB copy doesn't evict the user's page cache.
4. `io_uring` batching for many small files — feature-gated, benchmarked in Phase 9, adopted only if it wins by >15% (T-9.3.5).

**Move.** Same `st_dev` → `renameat2`. Cross-device → copy, verify (if enabled), `fsync`, then unlink source. Never unlink before the destination is durable.

**Metadata.** After content, in this order: the mode closed to what both the group and everybody else will have (with owner-write), then owner and group (the group alone if the owner is refused, as it is without privileges), then xattrs other than ACLs (`listxattr`/`setxattr`, SELinux label included; `security.*` is meant to be skipped unless privileged and requested — today it is attempted and an `EPERM` degrades to a warning), then the POSIX access ACL (shut to all but the owner: some filesystems apply its mode before the list), then the mode exactly as the source has it, which opens the ACL too, then timestamps *last* (`utimensat`, because everything before perturbs ctime). So a copy is never open to somebody who may not read the source, whenever the job is killed. Owner-write is there because the kernel refuses a `user.` xattr on a file its owner cannot write; the last mode because `chown` clears setuid and setgid and setting an ACL rewrites the permission bits. Rights that depended on a group or an ACL that cannot be kept go to nobody. A copy gets no ACL from its new folder if the source has none. A folder that was there already keeps its own mode, ACL and times. A patch with only a mode and times applies the mode once.

**Hardlink graph.** A `HashMap<(dev, ino), VPath>` for the duration of a job; the second occurrence of an inode becomes a `Link` step rather than a second copy. This preserves the structure of e.g. a rsnapshot tree and is a thing users notice when it's missing.

**Conflicts.** Policy is a resolved enum per step, decided by: job-level default → per-conflict user answer → "apply to all" answers. *(As built: the executor checks a step's pre-resolved policy, then an "apply to all" answer, then asks the live prompt if the job has one, and only then falls back to the job-level default. So the job-level default and the prompt are alternatives: the F5/F6 dialog's job either asks (its "Ask", the default) or applies its chosen policy to every conflict without asking, never both. Paste and drag-and-drop always ask, so their job-level default is never consulted; see `known_issues.md`.)* The prompt shows both sides (size, mtime, and a hash on request) and offers the TC set: skip / overwrite / overwrite-if-older / overwrite-all / rename / auto-rename / abort.

**Journal (FR-OPS-07).** Each job appends to `~/.local/state/duet/jobs/<id>.journal`, an fsync'd append-only record of intended and completed steps. Guarantees:

- Destination files are written to `.duet-partial-<rand>` and renamed into place only when complete and (optionally) verified. A SIGKILL therefore leaves the old destination intact and a visible partial file.
- *(Added 2026-12-17, G3 audit item 7.)* Against power loss as well: a copied file is renamed into place only once its content is durable, and its step is reported done only once the rename is. By default this is batched -- staged copies wait in a per-job window (4096 files, 64 MiB or 400 ms) that is made durable with one `syncfs` per filesystem and a check of each file -- so the guarantee costs about one flush per window rather than an `fsync` per file (`PlanOptions::durability`, `operations.copy_durability`; `docs/crash-safety.md`, "Power loss").
- On next launch, incomplete journals surface as "3 interrupted operations — review". The user can resume (re-plan the remainder, using `APPEND_RESUME` where the backend allows), discard partials, or inspect.
- Deletes are journaled before execution so the undo stack (FR-OPS-14) has something to work from for trash operations.

**Queue.** Jobs are queued, not fire-and-forget. UI surface: a tray at the end of the command line's row showing aggregate progress, expanding to a full manager with per-job pause/resume/cancel/reorder/priority and an errors-and-skips list that can be re-run.

**Progress.** Updated on a 100 ms timer sampling atomic counters — decoupled from I/O chunk size so throughput never distorts the refresh rate. ETA uses an exponentially-weighted moving average with separate small-file and large-file regimes, because a naive average lies badly on mixed sets.

**Error taxonomy.** Every failure is classified as `Retryable` (EINTR, EAGAIN, transient network), `Permission` (→ offer FR-OPS-13 elevation), `Space` (ENOSPC/EDQUOT → pause the whole queue, not just the job), `NotFound`, `Conflict`, or `Fatal`. *(Added with the archives:* `Memory` *— Duet's own limits for reading archives leave no room; shown with its message, not retried.)* Retryable errors get bounded exponential backoff. The job never dies silently: it ends `Completed`, `CompletedWithSkips`, `Cancelled`, or `Failed`, always with a report.

### 9.4 `duet-commands` — commands and keymap

```toml
# keymap.toml — the TC-faithful default, layered by user overrides
[[binding]]
context = "panel"
key     = "f5"
command = "ops.copy"

[[binding]]
context = "panel && selection.nonempty"
key     = "shift-f6"
command = "ops.rename_in_place"
```

- A **command** is `{ id, title, category, args_schema, precondition, handler }`. Everything the app can do is registered here, including plugin-provided commands. This satisfies G-4 and makes FR-TOOL-11 (palette) and FR-CFG-02 (rebinding) fall out for free.
- **Contexts** are boolean predicates over UI state (`panel`, `viewer`, `editor`, `dialog`, `cmdline`, plus state terms like `selection.nonempty`, `entry.is_dir`, `vfs.scheme == 'file'`). GPUI's own action-dispatch context system is used as the substrate.
- **Chord support** for multi-key sequences, with a pending-chord indicator, since some TC bindings and most user customisations want it.
- **Base keymaps** ship as separate files: `tc.toml` (default), `mc.toml`, `modern.toml`. User file layers on top and can `unbind`.
- **Conflict detection** at load time with a diagnostic surface — silently shadowed bindings are a classic source of "the app is broken" reports.

Default keymap extract (full table in Appendix A; every entry validated against TC 11 in T-1.4.2):

| Key | Command | Key | Command |
|---|---|---|---|
| Tab | focus.other_panel | F2 | panel.reread |
| F3 | view.open | F4 | edit.open |
| F5 | ops.copy | F6 | ops.move_or_rename |
| F7 | ops.mkdir | F8 / Del | ops.delete |
| Ins | sel.toggle_and_advance | Space | sel.toggle_and_size |
| Num + / − / \* | sel.by_mask / unsel.by_mask / sel.invert | Ctrl+U | panel.swap |
| Ctrl+←/→ | panel.transfer_left / panel.transfer_right | Ctrl+PgUp | nav.parent |
| Ctrl+\\ | nav.root | Ctrl+D | hotlist.open |
| Ctrl+T / Ctrl+W | tab.new / tab.close | Ctrl+B | panel.branch_view |
| Ctrl+M | tool.multi_rename | Ctrl+Q | panel.quick_view |
| Alt+F7 | tool.search | Alt+F5 / Alt+F9 | archive.pack / archive.unpack |
| Alt+F1 / Alt+F2 | drive.change_left / right | Alt+Enter | file.properties |
| Ctrl+Enter | cmdline.insert_name | Ctrl+Shift+Enter | cmdline.insert_path |

### 9.5 `duet-ui` — the shell

- **Workspace** owns two `PanelView`s, the splitter, the command line with the operation tray at the end of its row, and the function bar; there is no status bar (each panel's footer has its own status, and what else there is to say is a notification); overlays (palette, dialogs, viewer) are rendered above via a layered root.
- **FileTable** is the performance-critical view. It renders only visible rows (from `gpui-component`'s virtualised `Table`, wrapped by `duet-widgets`), reading directly from the `EntryStore` columns by index. No per-frame allocation, no per-row `String` formatting: size and date strings are formatted into a per-frame arena and cached by value.
- **Quick view** swaps a panel's table for a preview surface driven by the same viewer stack as F3 (§9.6), so there is one preview implementation, not two.
- **Dialogs** are modal overlays with a shared focus-trap and a keyboard-complete contract (NFR-11): every dialog is fully operable with Tab/arrows/Enter/Escape, verified by a test.
- **Rendering discipline.** The UI subscribes to model generations and re-renders on change; nothing polls. Long strings are elided at layout time using measured text, not character counts.

### 9.6 Viewer and editor

- **Viewer** is a mode dispatcher over a `Source` (any `AsyncReadSeek` from the VFS): `Text`, `Hex`, `Image`, `Media` (metadata only in 1.0), `Plugin`.
- **Text mode** never loads the whole file. A line-index is built incrementally in the background (offset table, chunked); scrolling seeks. Encoding detection via BOM → `chardetng` heuristics → user override; the detected encoding is shown and switchable. Files with no line breaks (minified JS, single-line JSON) fall back to wrapped fixed-width chunking so they don't blow up the indexer.
- **Search in viewer** streams over chunks with an overlap window so matches spanning chunk boundaries are found.
- **Hex mode** with configurable width, ASCII gutter, and offset base.
- **Editor** wraps `gpui-component`'s code editor (rope-backed, tree-sitter highlighting). Saves through `AsyncWriteCommit` so the atomic-replace guarantee applies to edits too. Explicitly *not* a Zed competitor; a "delegate to external editor" setting is first-class.

### 9.7 `duet-search`

Two-stage: a **traversal** stage (parallel walk, respecting mount boundaries and a `--one-filesystem` flag, with symlink-loop detection via a visited-inode set) feeding a **matcher** stage (name masks compiled to a matcher; regex via `regex`; content search via `grep-searcher`/`memchr` with encoding handling and a binary-file heuristic). Results stream to the UI as they arrive and can be *fed to a panel* (FR-TOOL-04) as a synthetic listing — which is the feature that makes search actually useful in an OFM, because the result set then supports the entire selection and operation model.

### 9.8 `duet-meta` — MIME, icons, thumbnails, associations

- MIME by extension (shared-mime-info database) with magic-byte sniffing fallback; a small in-memory LRU keyed by extension so a 100k-entry directory does ~30 distinct lookups, not 100k.
- Icons resolved from the XDG icon theme with the standard inheritance chain, rasterised once per (icon, size, scale) and cached in a GPU atlas.
- Thumbnails follow the freedesktop thumbnail spec (`~/.cache/thumbnails/{normal,large,x-large}`, `Thumb::URI`/`Thumb::MTime` validation, `fail/` directory for known-bad). Generation order: internal decoders for common images → installed `/usr/share/thumbnailers/*.thumbnailer` subprocesses (sandboxed with a timeout and a memory cap) for everything else. Using the system thumbnailers is what buys PDF, video, and SVG support without writing decoders.
- Associations: parse `mimeapps.list` and the desktop-entry database; "Open With" lists real applications; launching uses `gio`-equivalent semantics implemented directly (field codes `%f %F %u %U`, `Terminal=true` handling, `DBusActivatable`).

### 9.9 `duet-plugin` — the extension system

**Runtime.** `wasmtime` with the Component Model; interfaces defined in WIT; WASI Preview 2 with *no* preopened directories by default.

**WIT sketch:**

```wit
package duet:plugin@0.1.0;

interface host {
    record entry { name: string, size: u64, mtime: s64, mode: u32, is-dir: bool }
    /// Only paths the host has granted. Enforced host-side, not trust-based.
    open-granted: func(handle: u32) -> result<stream, error>;
    progress: func(done: u64, total: u64) -> bool;      // false => user cancelled
    log: func(level: level, msg: string);
    secret-get: func(key: string) -> result<string, error>;   // requires cap:secrets
}

interface content-plugin {            // ≈ TC .wdx
    fields: func() -> list<field-def>;
    value: func(path: string, field: u32) -> result<field-value, error>;
}

interface packer-plugin {             // ≈ TC .wcx
    probe: func(head: list<u8>, name: string) -> bool;
    list: func(archive: u32) -> result<list<entry>, error>;
    extract: func(archive: u32, member: string, out: u32) -> result<_, error>;
    can-write: func() -> bool;
    add: func(archive: u32, member: string, src: u32) -> result<_, error>;
}

interface fs-plugin { /* ≈ TC .wfx: connect, list, get, put, remove, mkdir, rename */ }
interface viewer-plugin { /* ≈ TC .wlx: probe + render-to-surface or render-to-markdown */ }
interface command-plugin { /* register commands, receive invocation with selection */ }
```

**Capability model.** Manifest declares needs; the host enforces:

```toml
[plugin]
id = "exif-columns"; version = "0.2.1"; kind = "content"
[capabilities]
read-files = ["*.jpg", "*.jpeg", "*.tiff"]   # host opens and hands over a handle; plugin never has a path
network    = false
secrets    = []
```

The plugin never receives a filesystem path it can open. It receives *handles* the host opened after checking the grant. That is the whole security argument, and it is why this is a WASM design rather than a `.so` design.

**Resource limits.** Per-instance: memory cap (default 64 MiB), fuel or epoch-based interruption (default 2 s per call for content plugins, unbounded-with-cancellation for fs plugins), and a panic → instance restart with the feature marked degraded (FR-PLUG-06).

**Distribution.** A git-hosted index repo of manifests pointing at release artifacts (the model Zed uses for extensions). `duet plugin install <id>`, plus in-app browse/install/update. `--dev-plugin <dir>` for local iteration.

**Native bridge (post-1.0, OQ-7).** An out-of-process `duet-native-plugin-host` speaking the same protocol over a pipe could host real C-ABI plugins and, under Wine, actual TC `.wcx`/`.wdx`. Designed-for (the protocol is transport-agnostic), not built.

### 9.10 `duet-platform` — desktop integration

| Concern | Approach | Risk |
|---|---|---|
| Trash | Direct freedesktop trash-spec implementation: `~/.local/share/Trash/{files,info}`, `$topdir/.Trash/$uid` or `$topdir/.Trash-$uid` for other mounts, correct `.trashinfo` with relative paths | Low |
| Clipboard | `text/uri-list` + `x-special/gnome-copied-files` + `application/x-kde-cutselection`, via `smithay-client-toolkit` (not GPUI's native clipboard API — see R-G2) | **R-G2 — measured at G0, 5–7 day cost** |
| DnD | Wayland `wl_data_device` / X11 XDND — **inbound only for 1.0**; outbound deferred to P1 | **R-G3 — measured at G0, inbound native, outbound absent** |
| Mounts | `udisks2` over zbus for block devices; parse `/proc/self/mountinfo` for the live picture; surface GVFS mounts under `/run/user/$UID/gvfs`. *As built (T-6.1.14 backend, 2026-12-17): `duet_platform::mounts::Drives`, on zbus **6** (gpui's own zbus 5 copy stays separate). udisks changes come from InterfacesAdded/Removed, PropertiesChanged and NameOwnerChanged, accepted only from the current owner of udisks' name (followed through NameOwnerChanged from the bus daemon), each burst settled for 75 ms and collapsed into one `GetManagedObjects` re-read; mountinfo is watched with `POLLPRI` on the Tokio reactor (no polling); GVFS is re-read on mount-table changes and on `org.gtk.vfs.MountTracker` signals from the session bus (D-Bus only, no GIO). Pseudo filesystems, `/proc` `/sys` `/dev` `/run` (except `/run/media`), container layers, snaps and AppImage mounts are filtered out. A `DeviceBusy` unmount is answered with a `/proc/*/cwd` + `/proc/*/fd` scan of the mount point naming each holding process. Root and system volumes outside `/run/media`, `/media`, `/mnt` are never offered for unmount; eject is offered only for removable hardware whose mounted volumes may all be unmounted, and powers a USB stick off after unmounting them; a drive still busy after that is reported as such, without a process scan.* | Low |
| Elevation | polkit action + a tiny D-Bus-activated helper exposing only `copy/move/delete/chmod/chown` on validated paths — never `pkexec duet` | Medium (§13) |
| Open URI / portals | `xdg-desktop-portal` via zbus for `OpenURI`, `Trash` fallback, and screenshot-free file chooser when embedding demands it | Low |
| FileManager1 | Implement `org.freedesktop.FileManager1` (`ShowFolders`, `ShowItems`, `ShowItemProperties`) | Low |
| Single instance | D-Bus name ownership; second launch forwards its CLI to the running instance unless `--new-instance` | Low |

## 10. Data model and file formats

```
~/.config/duet/
    settings.toml          # everything except keys and themes
    keymap.toml            # user layer
    keymaps/tc.toml        # shipped bases (read-only, copied on customise)
    hotlist.toml           # bookmarks
    connections.toml       # remote profiles (no secrets — keyring refs only)
    themes/*.toml
    plugins/<id>/          # installed plugin bundles + per-plugin config
~/.local/state/duet/
    session.json           # panes, tabs, cwds, cursor positions, sort state
    history/               # command line, search, paths
    mask_history.toml      # Select/Unselect group masks, newest first (FR-SEL-03)
    jobs/*.journal         # operation journals (§9.3)
~/.cache/duet/
    dirsize.db             # directory size cache
    icons/                 # rasterised icon cache
```

`settings.toml` sketch:

```toml
[panels]
sort_directories_first = true
natural_sort           = true
show_hidden            = false
default_view           = "full"          # full | brief | thumbnails | tree

[operations]
verify_after_copy      = false
preserve_xattrs        = true
preserve_acls          = true
concurrency            = "auto"          # auto | 1 | 2 | 4 ...
delete_default         = "trash"         # trash | permanent
confirm_delete         = "always"        # always | non-empty-dirs | never

[appearance]
theme      = "system"
font       = "system-ui"
font_size  = 13
row_height = "compact"

[terminal]
shell = "$SHELL"
```

**Compatibility policy.** Config files carry a `schema_version`. Migrations are forward-only and run on load with a backup written alongside. Unknown keys are preserved on rewrite (round-trip-preserving TOML) so a newer Duet's settings survive an older Duet touching them.

## 11. Performance design

The NFR targets in §6.8 are met by five specific decisions, each with an owning task:

1. **Nothing blocking on the UI thread.** Enforced by a debug-build assertion: a guard on the UI thread that panics if a syscall wrapper from `duet-vfs` is entered (T-3.1.6), mirrored in `duet-config` (`duet_config::guard`) for config reads, writes and migration backups, which use `std::fs` below `duet-vfs`.
2. **Struct-of-arrays entry storage with an interned name arena** (§9.2) — kills allocation pressure and cache misses on the sort/scan path.
3. **Streaming listings with frame-cadence flushes** — decouples "directory is huge" from "UI is stuck".
4. **Virtualised rendering** — the table renders O(visible), not O(entries), and formats strings only for visible rows.
5. **Metadata laziness** — the panel requests only the columns it displays; expensive fields (directory sizes, checksums, plugin columns, thumbnails) are computed on demand, cached, and rendered as placeholders until ready.

A continuous benchmark suite (`benches/`) runs in CI on a fixed runner with a generated corpus (`10`, `1k`, `100k`, `1M` entries; deep trees; long names; unicode names; broken symlinks; sparse files; hardlink farms) and **fails the build on a >10% regression** against the recorded baseline. Performance is a test, not an aspiration.

## 12. Error handling, logging, diagnostics

- One error type per crate, `thiserror`-derived, converging on `duet_types::Error` with the taxonomy from §9.3. Errors carry the `VPath` and the syscall/errno when relevant.
- **User-facing errors are actionable**: what failed, on which file, why, and what the user can do (retry / skip / elevate / open location). No raw errno strings in the primary line.
- `tracing` with per-crate filters; `--log-level` and `DUET_LOG`; a ring buffer of the last N events dumped alongside any crash.
- Panics in non-UI tasks are caught at the task boundary, reported as job failures, and never kill the app. A panic on the UI thread writes a crash file and attempts a session-state save before dying.
- Opt-in, off-by-default crash reporting; nothing leaves the machine without an explicit choice (§13).

## 13. Security and privacy

| Concern | Decision |
|---|---|
| Plugin sandbox | WASM, no ambient authority, host-mediated handles, resource limits (§9.9) |
| Path traversal | All local operations use `*at` syscalls against an open dirfd; no re-resolution of user-visible paths at execute time (TOCTOU) |
| Symlinks | Never followed implicitly during recursive delete or recursive chmod; explicit "follow symlinks" is per-operation and off by default |
| Archive extraction | Zip-slip and absolute-path members rejected; symlink members rejected unless explicitly enabled; decompression-ratio bomb detection with a configurable ceiling |
| Elevation | Narrow polkit helper with a fixed verb set and argument validation; never run the GUI as root; refuse to start as root with a warning unless `--i-know-what-im-doing` |
| Secrets | Remote credentials in the Secret Service keyring; never in config files; memory zeroised on drop |
| Remote trust | Strict SSH host-key checking with an explicit TOFU prompt; TLS certificate validation on by default with per-profile pinning |
| Thumbnailers | Untrusted decoders run as subprocesses with a timeout, memory cap, and no network |
| Telemetry | None by default. Any future opt-in telemetry must be documented, local-first, and inspectable |

## 14. Test strategy

| Level | Content | Gate |
|---|---|---|
| **14.1 Unit** | Path arithmetic, mask compilation, conflict-policy resolution, sort comparators, config migration. Property tests (`proptest`) for path round-tripping and mask matching. | Every PR |
| **14.2 VFS conformance** | One suite, run against *every* backend (local, each archive, each remote, plus a fault-injecting wrapper). A backend is "done" when it passes. Includes capability-honesty checks: a backend claiming `ATOMIC_REPLACE` must actually provide it. | Per backend, G4 |
| **14.3 UI integration** | Headless via GPUI's `TestAppContext`: keymap dispatch, focus and selection semantics, dialog keyboard-completeness, panel diff application. | Every PR |
| **14.4 Data-safety (release gate)** | Crash injection at every step boundary of copy/move/delete (SIGKILL harness); ENOSPC via a small loop device; EACCES; disconnect mid-transfer; `dm-flakey` for I/O errors. **Assertion: for every injection point, either the source is intact and the destination is absent/partial-and-marked, or the destination is complete. Never anything else.** | G3, and every release |
| **14.5 Platform matrix** | GNOME/Wayland, KDE/Wayland, sway, X11+i3, XFCE. HiDPI 1×/1.5×/2×, mixed-DPI multi-monitor. Filesystems: ext4, btrfs (reflink), xfs, tmpfs, exFAT, NTFS3, NFS, SMB, sshfs, FUSE. | G4, G5 |
| **14.6 Performance** | The §11 suite; regression-gated. | Every PR (fast subset), nightly (full) |
| **14.7 Fuzzing** | `cargo-fuzz` on archive parsers, config parsers, encoding detection, and the plugin WIT boundary. Continuous. | Nightly |
| **14.8 Manual/exploratory** | A scripted acceptance pass driven by the FR table; plus a "TC muscle-memory" session with a P1-persona tester who is *not* the author. | G3, G4, G5 |

## 15. Build, packaging, distribution

- CI: build + clippy + fmt + test on stable, MSRV pinned to the GPUI requirement; nightly for miri on the unsafe surface in `duet-vfs`.
- Artifacts: Flatpak (primary — solves the "no GTK/Qt runtime" story cleanly, with `--filesystem=host` documented honestly), AppImage, `.deb`, `.rpm`, AUR `PKGBUILD`, and a static-ish tarball.
- Flatpak caveat to resolve in Phase 10: a sandboxed file manager is in tension with being a file manager. Decide (T-10.2.3) between full `--filesystem=host` with a clear permission note, or portal-mediated access with a documented UX cost.
- Reproducible-ish builds, `SOURCE_DATE_EPOCH` honoured; release artifacts signed; `SBOM` generated via `cargo-cyclonedx`.
- Docs site built from the repo: user manual, keymap reference, plugin author guide, and the config schema.

## 16. Milestones

| ID | Milestone | Contents | Gate |
|---|---|---|---|
| **M0** | Feasibility | Phase 0 spikes; ADR-001 confirmed or revised | **G0 — passed 2026-08-10, ADR-001 confirmed. See `documentation/spikes/G0-feasibility-report.md`.** |
| **M1** | Walking skeleton | Two panels, local VFS, listing, navigation, keymap, palette; no operations | — |
| **M2** | Alpha | All FR-NAV/SEL P0, FR-OPS P0, viewer, search, trash, clipboard; data-safety suite green | G3 |
| **M3** | Beta | Archives, remote backends, plugin system, multi-rename, sync, thumbnails | G4 |
| **M4** | RC | Platform matrix clean, performance targets met, docs complete, packaging built | — |
| **M5** | 1.0 | All P0/P1; announcement; plugin registry live | G5 |

**Effort estimate.** `task.md` sums to roughly **520–620 ideal engineer-days** for M5. As a solo side project at ~8 productive hours/week that is unrealistic as scoped; §16.1 therefore defines a defensible reduced scope.

### 16.1 Reduced-scope path (recommended for a solo effort)

If this is one person's evenings, cut to **M2 + archives-read-only** and ship that as 1.0: Phases 0–5 plus tasks 6.1–6.3, dropping remote backends, the plugin system, sync, and the editor to post-1.0. That is roughly **180–220 ideal days**, it is a genuinely useful product on day one, and — importantly — it is the subset where GPUI's advantages are most visible and its gaps (§7.4) least exposed. The plugin system in particular should not be built until there is a user base asking for it; a plugin API with no plugins is a maintenance liability with no payoff.

## 17. Open questions

| ID | Question | Needed by | Owner |
|---|---|---|---|
| OQ-1 | Does GPUI expose enough clipboard control for `text/uri-list`, or must we own the data device? | G0 | S-2 |
| OQ-2 | Cross-application DnD on Wayland — feasible within GPUI, or protocol-level work? | G0 | S-3 |
| OQ-3 | `gpui-component`'s Table at 1M rows — does it hold, and is its delegate API workable for SoA data? | G0 | S-1 |
| OQ-4 | AT-SPI accessibility: is AccessKit integration tractable, and should we upstream it? | G4 | — |
| OQ-5 | Own the remote-protocol stack, or lean on `opendal` for breadth and accept its abstraction? | G2 | **Decided — ADR-006, §7.3: hybrid** |
| OQ-6 | Flatpak permission posture (§15) | G5 | — |
| OQ-7 | Native/Wine plugin bridge — worth it, or does it poison the security model? | Post-1.0 | — |
| OQ-8 | Name and visual identity | G5 | — |

## Appendix A — Default keymap

**Source and provenance.** This appendix is generated from `docs/keymap-tc.csv` (T-1.4.1), 151 bindings (153 rows since G3 audit item 4a, 2026-12-17: the owner-supplied TC 11 rows `Alt+Num +`/`Alt+Num -` for select/unselect same extension were added and `Shift+Num +` was corrected from an `uncertain` same-extension guess to TC 11's flipped Select group) covering Total Commander 11's function-key bar, Ctrl/Alt/Shift F-key variants, navigation, selection, panel management, tabs, view modes and sorting, tools (search/compare/sync/archives), global and menu-equivalent shortcuts, and the viewer/editor/dialog contexts. **Provenance caveat, stated honestly:** T-1.1.1's week of hands-on TC 11 usage under Wine was explicitly skipped for this pass (see the deviation note at the top of Phase 1 in `task.md`) — there was no running TC install to verify against. Every row was built from long-standing, well-documented TC domain knowledge and is tagged `known` (high confidence, well-established), `inferred` (plausible from TC's general design/feature history but not hand-checked), or `uncertain` (genuine doubt about the exact chord or its existence, flagged rather than guessed). Of the 153 rows, **101 are `known`, 30 `inferred`, and 22 `uncertain`** (recounted from the file on 2026-12-17, after G3 item 6 corrected `Ctrl+Left`/`Ctrl+Right` from `known` "copy the path to the other panel" to `uncertain` `cm_TransferLeft`/`cm_TransferRight`; before that the file held 103/30/20. G3 audit item 5 renamed `sort.by_ext` to the catalogue's `sort.by_extension` and left the five `sort.*` rows `uncertain`: the owner decided to keep the keys, nobody has checked them against TC 11; the count first written here, for 151 rows, read 102/27/22, while the file then held 103/27/21). Every `inferred`/`uncertain` row must be spot-checked against a real TC 11 install before this table is treated as authoritative for implementation — that check is not yet done.

**Adoption policy (per G-2).** `design.md` §4.1 commits: *"Selection model, function-key bar, command line, panel semantics, and default keymap match TC 11 behaviour unless a Linux convention makes that actively wrong."* P1 (§3, "the TC refugee") is the primary persona and treats a wrong default binding as a bug. Applying that policy across all 151 bindings produced **zero cases requiring an actual key remap.** Every apparent conflict resolves one of three ways: (1) the collision dissolves once GPUI's context-predicate system (§9.4) scopes the binding to `panel` vs. `cmdline`/text-field focus, so both TC's file-level meaning and the universal text-editing meaning coexist on the same chord; (2) TC's own binding already happens to match the Linux convention, so there is nothing to resolve; or (3) TC's binding is kept and the resulting friction is documented for the onboarding/help surface rather than fixed by changing the key, because changing it would violate P1's core need. That last category is not a deviation — it's an *adopt-with-eyes-open*, and it's called out below because P1's contract ("a wrong default keybinding is a bug, not a preference") cuts both ways: getting a TC default *right* by keeping something a Linux user finds surprising is exactly as important as getting it wrong would be.

### A.1 The three required conflicts (per `task.md` T-1.4.2's AC)

#### A.1.1 Ctrl+C / Ctrl+V / Ctrl+X

**TC behaviour:** modern TC versions bind `Ctrl+C`/`Ctrl+V` to copying/pasting files via the OS clipboard as a URI list, and `Ctrl+X` to a clipboard "cut" (move-on-paste). Confidence: `inferred` — the general capability is well attested, but the precise semantics (does cut immediately mark the source for deletion, or only on successful paste?) were not confidently recalled.

**Resolution: Adopt, with mandatory context-scoping — no deviation.** The apparent "Linux users expect text clipboard semantics" conflict is a false alarm once the binding is scoped correctly:

- **`panel` context** (file list has focus): `Ctrl+C`/`Ctrl+V`/`Ctrl+X` operate on the *file* clipboard (`clipboard.copy_files` / `clipboard.paste_files` / `clipboard.cut_files`), matching both TC's own behaviour and the identical convention already used by Nautilus, Dolphin, and every other Linux file manager (see the `text/uri-list` clipboard integration already committed in §9.10). There is no conflict here at all — TC and Linux file managers converge on the same idiom.
- **`cmdline`/text-field context** (command line, rename field, path bar, search box): the same chords perform ordinary text copy/cut/paste (`text.copy`/`text.paste`/`text.cut`), which is what every Linux (and TC) text field does regardless of the app around it.

This requires the keymap engine to dispatch on focus, which §9.4 already designs for (`context = "panel"` vs. predicate terms). No new architecture is needed — this appendix is the reason that context system exists. The alternate clipboard triad (`Ctrl+Ins`/`Shift+Ins`/`Shift+Delete`) is included in the table for the same text-field context, since it is a universal, independent-of-TC Windows/X11 convention worth preserving; note `Shift+Delete` is deliberately *not* ambiguous in practice because `panel` and `cmdline` are mutually exclusive focus states — the permanent-file-delete meaning (§A.3, F8 cluster) never fires while a text field has focus.

#### A.1.2 Ctrl+W

**TC behaviour:** `Ctrl+W` closes the active tab (`tab.close`), per the seed table already committed in §9.4. Confidence: `known`.

**Resolution: Adopt as-is — no conflict, no deviation.** TC itself adopted the by-now-universal browser convention (`Ctrl+T`/`Ctrl+W` for new/close tab) when it added tabs. Linux users' expectation and TC's actual default are the same binding. This is the one case in the required set where there was never a real disagreement to resolve — it's included here only because `task.md` asked for it to be *explicitly* addressed, not left as an unstated assumption.

#### A.1.3 F10

**TC behaviour:** `F10` activates/focuses the main menu bar. Confidence: `known`, but for an unusual reason — this is not TC application code; it is the standard Win32 system accelerator that every classic Windows app inherits for free (the same mechanism `Alt` alone triggers). TC does nothing to override it.

**Resolution: Adopt (bind to `menu.activate`), with a documented caveat rather than a key change.** There is no Linux desktop-environment or window-manager convention that reserves `F10` globally, so G-2's "unless a Linux convention makes that actively wrong" clause does not fire — but two adjacent facts are worth recording so a future contributor doesn't rediscover them the hard way:

1. **Midnight Commander (`mc`)**, which shares TC's Norton Commander lineage and is the base for Duet's alternate `mc.toml` keymap (§9.4), binds `F10` to **Quit**. A user whose muscle memory comes from `mc` rather than TC will hit `F10` expecting to quit and instead get a menu activation. This is exactly why `mc.toml` exists as a separate base keymap rather than a single blended default — `tc.toml` gets TC's `F10`, `mc.toml` gets `mc`'s. No action needed beyond keeping the base-keymap separation real (not just declared).
2. **GNOME Terminal and several other GTK-based terminal emulators intercept `F10` for their own menu bar activation**, a long-standing, well-documented annoyance independent of any app running inside them. Because Duet ships an embedded terminal (P3 persona, §3), a user who presses `F10` while focus is inside that embedded terminal's own terminal view may see the terminal's menu behaviour rather than Duet's, depending on how the embedded terminal widget claims key events. This is a focus-scoping detail for the terminal integration to get right, not a keymap deviation — flagged here so it lands in test coverage for the terminal feature when it's built, rather than surfacing as a confusing bug report later.

### A.2 A related conflict `task.md` didn't ask for, but should have: Ctrl+A

Not in the required set, but too significant to leave out given P1's "wrong default is a bug" contract, and squarely inside this reviewer's remit (muscle-memory protection). **TC behaviour:** `Ctrl+A` at the panel level opens **Change Attributes** (a chmod-like dialog) — *not* "select all," which is what `Ctrl+A` means almost everywhere else, including inside TC's own text fields. Confidence: `known` — this is the single most-cited "gotcha" keybinding in TC's own user community.

**Resolution: Adopt TC's binding exactly at the panel level — this is the case the whole exercise exists to protect.** A naive Linux-first implementation would "fix" this by binding `Ctrl+A` to select-all, which would be *exactly* the kind of change P1's persona description calls a bug: TC users' fingers expect Change Attributes here, and select-all already has its own TC-native, equally muscle-memorized binding (`Ctrl+Num+`, unconditional select-all, distinct from the mask-prompting `Num+`). The context-scoping from §A.1.1 does the rest of the work: inside any text field, `Ctrl+A` means `text.select_all` exactly as expected, because that's a different context than `panel`. Net effect: zero accidental chmod dialogs from text editing, zero broken muscle memory for P1 in the file list. **Recommendation for a later UX task (not a keymap change):** because the failure mode here is a surprising modal dialog rather than a silent no-op, it's worth a one-time, dismissible first-run tooltip the first time a *new* user (not detected as a TC-experienced one) presses `Ctrl+A` in a panel — cheap to build, meaningfully reduces the "is this broken?" moment for persona P3/P4 users who don't have TC muscle memory to fall back on.

### A.3 Adopted-as-is friction points worth flagging (not required, included for completeness)

Two more TC defaults will surprise anyone whose keyboard reflexes come from GNOME/GTK apps or browsers rather than TC, and both are kept per G-2/P1 with the same reasoning as Ctrl+A:

- **F2 = Refresh, not Rename.** Nearly every other Linux (and Windows Explorer-lineage) file manager binds `F2` to rename. TC put rename on `Shift+F6` instead and gave `F2`/`Ctrl+R` to refresh. Kept as-is: P1's fingers already expect `F2` = refresh; changing it would just move the surprise onto the primary persona instead of removing it.
- **F5 = Copy, not Refresh.** Browsers and most GTK file managers bind `F5` to refresh. In TC (and therefore Duet), `F5` starts a file **copy** — a much higher-stakes mismatch than Ctrl+A's, since an instinctive `F5` tap here can move real data rather than just pop a harmless dialog. Kept as-is for the same P1 reason. **This is the strongest argument in the whole appendix for the copy/move confirmation dialog needing an unmissable, high-contrast preview of what's about to happen** (file count, total size, source → destination) before any bytes move, rather than a generic "Copy 3 items?" — a design already implied by NFR-11's keyboard-complete dialog contract in §9.5 but worth restating here as the concrete reason it matters for this specific key.

A third is a clash with the desktop rather than with habit:

- **Ctrl+F3 / Ctrl+F4 = sort by name / extension, which stock KDE Plasma and Xfce take for "switch to desktop 3 / 4".** A window manager's global shortcut is grabbed before the focused application sees the key, so on those desktops, with their default shortcuts, the two keys switch desktops and Duet never receives them. Xfce's window manager is believed to bind Ctrl+F1 to Ctrl+F12 to workspaces 1 to 12 by default (not checked on a live session), in which case Ctrl+F5 to Ctrl+F7 are taken there too. GNOME binds none of them. Kept by owner decision (G3 audit item 5): these are the keys TC users are expected to reach for, and a user on those desktops can free them in the desktop's own shortcut settings. The F-key-to-field mapping itself (Ctrl+F3 name, F4 extension, F5 date, F6 size, F7 unsorted) is the CSV's, still `uncertain`: nobody has checked it against a TC 11 install. The same five commands are in the command palette, and a column header click sorts in Full view, so sorting never depends on the keys alone. Duet's own rules, also unverified against TC 11: the key of the active sort reverses it; date and size sort newest / largest first on the first press, name and extension A to Z; Ctrl+F7 always selects the unsorted order and never reverses it.

All three are marked `Adopt, friction flagged` in the table below rather than `Adopt` plain, so they stay visible to whoever builds the onboarding flow and the F1 help content in T-11.2.1.

### A.4 Additions beyond TC (net-new bindings; not in `docs/keymap-tc.csv` because they are not TC bindings)

These are Duet-only additions layered on top of the TC-faithful base, chosen because they occupy chords TC does **not** claim in their context (so nothing gets clobbered) and, where one exists, follow a well-established Linux desktop convention:

| Key | Command | Rationale |
|---|---|---|
| `Ctrl+H` | `panel.toggle_hidden` | Universal GTK/Nautilus/Thunar/PCManFM convention for toggling hidden-file visibility. TC's own binding for this is `uncertain` in the source table (best guess `Ctrl+F8`, unverified) — Duet ships `Ctrl+H` as the reliable primary and keeps `Ctrl+F8` as a secondary alias once/if verified, rather than leaving the feature bound only to an unconfirmed chord. |
| `Ctrl+L` | `cmdline.focus_path` | Universal browser/Nautilus convention for jumping to a location/address bar. TC does not bind bare `Ctrl+L` to anything at the panel level. |
| `F11` | `window.toggle_fullscreen` | Universal Linux desktop convention for fullscreen toggle. Not bound by TC by default. |
| `Ctrl+`` | `cmdline.focus` (toggle) | Focus the command line from a panel, or the active panel from the command line, without touching the line's text. The VS Code / terminal-toggle convention. TC needs no such key because typed letters go to its command line; in Duet typed letters are quick-search (FR-NAV-13), so a dedicated chord is required. `Alt+F8` keeps its TC meaning (focus + recall). Added after T-5.3.5 UAT. Like every key of the main window it does nothing while a dialog, a list or the viewer is open: only that one's own keys act (Ctrl+Shift+P opens the palette over the viewer as well). |
| `Ctrl+C` (command line, while a command runs, no text selected) | `cmdline.interrupt` | Interrupts the command started with Enter: SIGINT to its process group, SIGKILL on a second press. The terminal convention. With text selected it copies (and the footer says "Copied. Ctrl+C again stops the command.", the selection cleared); the lines waiting behind the command are given up in any case, and with no command running, but lines or a `cd` waiting, those are; otherwise it is `text.copy` (A.1.1), so nothing TC defines is displaced; TC has no equivalent because it runs console commands in a console window. Added after the G3 UAT. |
| `Ctrl+D` (command line, while a command runs) | `cmdline.end_input` | Closes the running command's input (end of file), the terminal convention. Not bound otherwise. While a command runs, `Enter` sends the field's text to its input instead of starting a new command; a separate answer field takes the command field's place and says so (prefix `input ›` and an "Input for …" placeholder); none of the command line's other keys apply in it. Added after the G3 UAT. |
| `Ctrl+E` (viewer) | `view.set_encoding` | Cycle the text encoding override in the viewer (UTF-8, windows-1252/1251/1255, KOI8-R, UTF-16 LE/BE). TC's Lister uses bare letter keys (`A`/`S`/`V`) which are `uncertain` in the source table; one chord that cycles is the smaller surface. Added with T-5.3.6. |
| `F7` (viewer) | `view.search` | Second key for find in the viewer, next to `Ctrl+F`: TC's Lister binds F7 to Find and many hands reach for it. |
| `Enter` / `Shift+Enter` (viewer find bar) | `view.search_next` / `view.search_prev` | Find next/previous while the find bar has focus (the browser convention). The viewer body has no find-next key because Appendix A gives F3 to "close" pending hands-on verification. |
| `Ctrl+4` (viewer) | `view.mode_image` | Image mode, continuing TC's `Ctrl+1/2/3` text/hex/binary row (TC's own image mode is `4`, `uncertain`). |
| `F9` | `tool.search` | Second key for Find Files, next to TC's `Alt+F7`, which GNOME's window manager grabs for "move window" by default (`org.gnome.desktop.wm.keybindings begin-move`), so on a stock GNOME session the application never sees it. **The one deviation in this table**: TC's own `F9` activates the menu above the source panel (A.6.8), and Duet has no menu bar for it to open; revisit if one is ever added. Not `Ctrl+F`, which was tried first: gpui-component's text input binds `Ctrl+F` to its own find and swallows it even when that find is off, so it only worked with a panel focused. `F9` reaches the workspace from the panels and the command line alike. Added with T-5.3.7. |
| `Alt+E/X/V/W/O/B/K/H/Y/M/A`, `Ctrl+E` (Find Files dialog) | the dialog's switches (`search.by_regex`, ...) | Name regex, text regex, case, whole words, not containing, skip binary, files/dirs, hidden, follow symlinks, one filesystem, search archives (`search.in_archives`, T-6.1.11); `Ctrl+E` cycles the text encoding as in the viewer. TC's own dialog uses `Alt+letter` accelerators on its checkboxes, but its letters are not in the source table; these are Duet's, picked so no text-field binding is shadowed. `Alt+L` (feed to panel) is TC's "Feed to listbox" accelerator. Added with T-5.3.7. |
| `Alt+Shift+Num +` | `sel.same_name` | FR-SEL-03's "select all with same name". TC 11 has no default key for it (only a menu/button command), so this is Duet's own, next to TC's `Alt+Num +` (same extension); also in the row context menu and the command palette. Owner decision, G3 audit item 4a. Not in `docs/keymap-tc.csv`, which holds TC's own keys only. |
| top-row `+` / `-` | `sel.by_mask` / `unsel.by_mask` | **A deviation.** gpui names the keypad keys apart from the top row (KP_Add arrives as key `add`, KP_Subtract as `subtract`), so the keypad `Num +`/`Num −` always open the Select/Unselect group dialog, even while a quick search or quick filter is running (a filter of `2024` followed by `Num +` opens the dialog, it does not become `2024+`). The top-row keys are typing keys: while a quick search or filter is running they go into the query (names contain dashes); with none running they open the dialog too, for keyboards without a keypad. TC sends top-row characters to its command line instead. Owner decision, G3 audit item 4a. |
| `Up` / `Down`, `Alt+D` (Select group / Unselect group dialog) | mask history, include directories | Up/Down step through the mask history (newest first) the way TC's combo box drop-down does; the dialog opens on the newest mask, so the first Up shows the one before it. `Alt+D` switches "Include directories" (TC's `Num +` selects files only; `Shift+Num +` opens the dialog with the switch on). Added for G3 audit item 4a. |
| `Ctrl+0` / `Ctrl+1` / `Ctrl+2` / `Ctrl+3` (F5/F6 dialog) | conflict choice: Ask / Skip / Overwrite / Auto-rename | **A deviation in form, not in default.** TC's copy dialog has an "Overwrite" dropdown that starts on "Ask user"; Duet's dialog has no dropdown, so the four common choices are chords scoped to the dialog (digits alone must stay typeable in the destination field). The dialog starts on `operations.default_conflict_policy`, which is `ask` like TC. If that setting is changed to `overwrite`, the dialog opens on Overwrite (shown in `warning_fg`) and a plain Enter overwrites without a prompt. Ask hands each conflict to the per-conflict prompt; any other choice applies to every conflict of the job. |
| `Alt+S` (Find Files dialog) | `search.show_skipped` | Lists the archives a search left out, with the reason, instead of the results, and goes back. TC has no such list. Added with T-6.1.11. |
| `C` / `L` (a job's report) | copy the check commands / copy the list of files to check | `C` copies only the commands that check a drive, as in the list of interrupted jobs, since they are pasted into a terminal. `L` copies every file to check (finished on a drive that then failed), with its source, one per line, written out so that no name breaks a line; the report shows the first 200. Never together: a name can be anything. TC has no such report. Bare letters, scoped to the report, where nothing is typed. Added with PR 196. |
| `Alt+S` (password dialog) | *(dialog only, no command)* | Shows the password being typed, and hides it again. `Enter` tries it, `Esc` gives up, also while one is tried. Added with T-6.1.5. |
| `Enter` (viewer, on an encrypted file) | `archive.set_password` | Asks for the password again after it was given up. Does nothing on other files. Added with T-6.1.5. |
| `F3` (Find Files result list) | `search.view_result` | Views the result, as in TC; the dialog and its results are there again when the viewer closes. Added with T-6.1.11. |
| `Enter` / `Tab` (Find Files result list) | `search.open_result` / `dlg.next_field` | Enter goes to the result (TC's "Go to file"); Tab walks the fields and then the list. Added with T-5.3.7. |
| `Alt+D` / `Alt+S` / `Esc`, `Tab`/arrows + `Enter` (write-protected prompt of a permanent delete) | delete them too / skip them / cancel | **Deviation from TC's dialog shape, T-5.1.8.** TC asks once per write-protected file during the delete, with Delete / All / Skip / Skip all / Cancel. Duet asks once, before anything is removed, about all the selected write-protected files together, after planning: "Delete them too" is TC's All, "Skip them" its Skip all, and per-file answers are not offered (the list is shown; deselect a file to treat it differently). Asking before the job starts means no delete is left half done waiting for an answer. Skip is focused, being the choice that loses nothing. TC's buttons have no documented accelerators; `Alt+D`/`Alt+S` follow Duet's own conflict dialog (Alt+letter per answer). Files inside a selected directory are not asked about (`documentation/known_issues.md`). |
| `Ctrl+Up` / `Ctrl+Down` (operation manager) | `ops.queue.reorder_up` / `ops.queue.reorder_down` | Move the waiting job under the cursor one place earlier or later in the queue (FR-OPS-02). TC's background-transfer queue has no reorder keys; `Ctrl+Up`/`Ctrl+Down` is the common "move item" chord, and plain `Up`/`Down` already move the cursor. A job that has started or finished cannot be moved and the manager says so. The palette runs both while the manager is open. Added with the G3 queue controls. |
| *(none; command palette)* | `panel.toggle_horizontal_split` | Side-by-side or stacked panels (FR-NAV-01, TC 11's "Horizontal panels" in the Show menu). TC 11 has no default key for it, so Duet adds none; Duet has no menu bar, so the palette is the way in. When stacked the left panel is on top: `panel.transfer_left` (`Ctrl+Left`) opens in the top panel and `panel.transfer_right` in the bottom one. Added for G3 audit item 6. |
| `Ctrl+Shift+Left` / `Ctrl+Shift+Right`, and `Ctrl+Shift+Up` / `Ctrl+Shift+Down` when stacked (panel) | `panel.resize_splitter_left` / `panel.resize_splitter_right` | Keyboard splitter resize (FR-NAV-01): Left/Up makes the first (left or top) panel smaller, Right/Down larger, in steps of 2 %. TC 11 has no splitter keys. From d6646c4 until G3 item 6 resizing sat on plain `Ctrl+Left`/`Ctrl+Right`, which belong to TC's `cm_TransferLeft`/`cm_TransferRight` (A.6.4) -- an undocumented deviation; those keys are TC's again. The Shift variants are free in a panel (a text field keeps them for selecting by word). Up/Down do nothing side by side. |
| *(none; command palette, tab header click and right-click menu)*, `Ctrl+\` in such a tab | `tab.goto_locked_dir`, `tab.lock`, `tab.lock_dir_change`, `nav.root` | TC's tab lock options (FR-NAV-03). The three states are exclusive, like TC's `cm_SetTabOptionNormal`/`PathLocked`/`PathResets`: a locked tab opens every navigation in a new tab; a tab "locked, but directory changes allowed" navigates in place and goes back to its locked directory when the user switches to another tab (TC's default, "Return to locked tab root directory on tab change", `DirTabRevert=1`), on a click on its header while it is active, on `tab.goto_locked_dir` (TC's `cm_GoToLockedDir`, no default key in TC, none in Duet), on `Ctrl+\`, which goes to the locked directory instead of `/` in such a tab, and after a restart. Labels: `[L] name`, `[L+] base`, and `![L+] base › here` away from the base (TC writes `*name` for both kinds and `!*name` away from the base; TC 11 shows both paths). **Sources**, all from Total Commander's change log (`https://www.ghisler.com/history.txt`): 28.01.15 (header click returns to the base), 23.10.20 (the option and `DirTabRevert`), 22.10.20 (`!` prefix), 02.12.16 (`\` goes to the locked dir), 04.10.22 (only a `cm_Exit` restart restores a directory other than the locked root), 06.01.20 (locking or unlocking away from the base keeps the tab where it is). **Confidence: medium.** The change log states each behaviour, but none was checked against a running TC 11; the `\` row and the restart rule are read from bug-fix entries rather than stated as features. Not offered: `DirTabRevert=0`. **Keyboard route:** the tab header's menu (mouse) has the same three entries as the palette commands `tab.lock`, `tab.lock_dir_change` and `tab.goto_locked_dir`, which are the keyboard way to them (Ctrl+Shift+P); a header click only goes back to the base in the panel that has the focus (the first click in the other panel focuses it). `Ctrl+\` at the locked directory does nothing. A locked directory that vanishes is replaced by the folder the panel walks up to (Duet's rule, `known_issues.md`). Added for the G3 re-audit of FR-NAV-03. |
| `Menu` (the keyboard's Menu/Application key, panel) | `menu.context` | The same row menu as `Shift+F10` (A.6). Windows opens context menus on this key and on `Shift+F10` alike; TC inherits both from Windows, and `docs/keymap-tc.csv` lists only `Shift+F10`. gpui reports the key as `menu` on X11, Wayland and Windows. The menu opens below the cursor row, not at the mouse (a row scrolled out of view is brought back first); Up/Down/Enter work in it, Esc closes it and the keyboard is back on the panel. While a menu is open (keyboard or right-click) the panel, workspace and table keys are off, so a key such as `Alt+T` or `F7` cannot open a dialog under it; the menu also closes if the focus leaves it. **On `..`** (keyboard and right-click alike) the menu is the shown folder's: Paste, New Folder…, Add Folder to Hotlist, Reread -- only commands that work today; TC shows the folder's shell menu there. **In the Tree view** there is no row menu yet and the key says so with a notice. Added after the G3 UAT, round 2. |
| `Shift+Esc` | `app.close_notices` | Closes all notices, also those `Esc` alone leaves because they have commands to be typed somewhere else (how to check a drive after a power cut). TC has no notices; as far as we remember its `Shift+Esc` minimises the program to an icon (not in `docs/keymap-tc.csv`, not hand-checked), which on Linux is the window manager's. Not while a dialog, the viewer or a list is open: only its own keys act then (each notice has its ×). Also in the command palette. |
| `Shift+R` (operation manager) | `ops.queue.resume_all` | Resume the queue after it paused because a disk was full (FR-OPS-02, design.md §9.3). Next to `R` (resume the job under the cursor). Jobs paused by hand stay paused. Added with the G3 queue controls. |
| `Alt+Shift+F1` / `Alt+Shift+F2`, and in the open drive menu `Delete` / `Shift+Delete`, a letter, `Enter` | `drive.change_left` / `drive.change_right`; `drive.unmount` / `drive.eject` | Second keys for TC's drive menus, next to `Alt+F1` / `Alt+F2` (kept, A.6): stock GNOME grabs both (`org.gnome.desktop.wm.keybindings panel-main-menu` = `<Alt>F1`, `panel-run-dialog` = `<Alt>F2`) and KDE gives them to its launcher and KRunner, so there the application never sees them. Alt+Shift+F1/F2 are free in TC and on GNOME; the palette shows them next to TC's keys. In the menu: Up/Down/Home/End/PgUp/PgDn move; **a letter only moves the cursor** to the next entry starting with it (pressed again it cycles through entries with that letter), and Enter opens. **A deviation in form**: TC's drive letters switch the panel at once, but here the entries are named by volume labels, which often share a first letter, and a jump that mounts or opens a drive on a stray keypress is a heavier mistake than an extra Enter. Esc closes; `Delete` unmounts and `Shift+Delete` ejects or powers off the selected volume (TC's drive menu offers them through the drive's right-click menu, not by key; not hand-checked against TC 11); neither repeats while held, and both wait for a cursor move after the selected volume left the list. A right click selects a row without opening it. Pressing `Alt+F1`/`Alt+F2` again closes the menu or moves it to the other panel. While it is open the workspace and panel keys are off, as for the row menu. The palette's `drive.unmount` / `drive.eject` find the drive the panel's folder is really on (symlinks resolved, same filesystem) and open the menu asking "Unmount “X”?" first; Enter confirms. An unmount or eject is refused while one of Duet's own unfinished operations uses the drive. Added with T-6.1.14 (B18). |
| *(none; command palette)* | `clipboard.copy_name` / `clipboard.copy_path` | **Linux-desktop deviation, G3 UAT.** Besides the clipboard, the names or paths (newline-separated, no trailing newline) are also written to the PRIMARY selection, so Shift+Insert or a middle click pastes them in a terminal, which is where a copied path is usually wanted. TC has no PRIMARY selection. File copies (`clipboard.copy`, `clipboard.cut`, Ctrl+C/Ctrl+X) leave PRIMARY alone. Limits: `known_issues.md`. |

Except `F9` and the top-row `+`/`-` (see their rows), none of these override existing P1 muscle memory, since TC never claimed the chords in the first place — they're pure additions, not deviations, and are listed here rather than in `docs/keymap-tc.csv` because that file is scoped to TC's *own* keymap, not Duet's superset.

### A.5 Implementation note: the numpad dependency

Not a Linux-convention conflict and not scoped by T-1.4.2, but adjacent enough to record: TC's selection model leans heavily on the numeric keypad (`Num+`/`Num-`/`Num*`, `Ctrl+Num+`/`Ctrl+Num-`). Many modern laptops ship without a physical numpad. (Implementation, G3 audit item 4a: gpui's Linux backend reports keypad keys under their own names -- `add`, `subtract`, `multiply` -- so the keypad chords are bound on those; the top-row `+`/`-` open the same dialogs when no quick search is running, see A.4.) This is a hardware-ergonomics problem common to every OS TC-alikes run on, not a Linux-specific one, so it doesn't belong in the deviation analysis above — but the config schema (T-1.6.1, `keymap.toml`) should ship documented non-numpad fallback bindings for the selection-by-mask/invert/select-all family, since "the selection keys don't work on my laptop" is a predictable support-burden item otherwise.

### A.6 Full binding table

Every row below is sourced directly from `docs/keymap-tc.csv`; the **Duet decision** column defaults to **Adopt** and only deviates in wording where §A.1–§A.3 above argue for it. No row in this table represents an actual keybinding change from TC's default — see §A.1's summary of why that outcome held across all 151 bindings.

##### A.6.1 File operations

| Key | Context | TC command | TC behaviour | Confidence | Duet decision | Notes |
|---|---|---|---|---|---|---|
| F3 | panel | `view.open` | Open the file under the cursor (or selection) in the internal/external viewer (Lister) | known | Adopt | Core TC function-key; F1-F8 bar unchanged since Norton Commander lineage |
| F4 | panel | `edit.open` | Open the file under the cursor in the configured editor (internal or external) | known | Adopt |  |
| Shift+F4 | panel | `ops.new_file` | Create a new empty file (prompts for a name) and open it in the editor | known | Adopt | Complement to F7 mkdir |
| F5 | panel | `ops.copy` | Copy selected files/dirs to the other panel's directory, or to a typed path; opens a copy dialog | known | **Adopt**, friction flagged -> §A.3 |  |
| Shift+F5 | panel | `ops.copy_same_dir` | Copy selected files into the SAME directory, prompting for a new name (e.g. 'file copy.txt') | known | Adopt |  |
| F6 | panel | `ops.move_or_rename` | Move (or rename, if target dir unchanged) selected files/dirs via a dialog pre-filled with current name/path | known | Adopt |  |
| Shift+F6 | panel | `ops.rename_in_place` | Rename the file/dir under cursor in place (no move dialog; target directory fixed to current) | known | Adopt |  |
| F7 | panel | `ops.mkdir` | Create a new directory; accepts nested path segments to create a tree in one go | known | Adopt |  |
| F8 | panel | `ops.delete` | Delete selected files/dirs (moves to Recycle Bin if enabled, else prompts for permanent delete) | known | Adopt |  |
| Delete | panel | `ops.delete` | Same as F8 | known | Adopt |  |
| Shift+F8 | panel | `ops.delete_permanent` | Delete selected files/dirs permanently, bypassing the Recycle Bin | known | Adopt |  |
| Shift+Delete | panel | `ops.delete_permanent` | Same as Shift+F8 | known | Adopt |  |
| F2 | panel | `panel.reread` | Refresh (reread) the active panel's directory listing from disk | known | **Adopt**, friction flagged -> §A.3 |  |
| Ctrl+R | panel | `panel.reread` | Alternate hotkey for Refresh, same as F2 | known | **Adopt**, friction flagged -> §A.3 |  |
| Ctrl+A | panel | `ops.change_attributes` | Open the Change Attributes (chmod-like) dialog for the selection -- NOT 'select all' | known | **Adopt**, friction flagged -> §A.3 | Single most-cited keybinding 'gotcha' in TC; see design.md Appendix A deviation discussion |
| Alt+F5 | panel | `archive.pack` | Pack the selection into a new archive (opens the Pack dialog: format, name, target) | known | Adopt | Matches design.md section 9.4 seed table |
| Alt+F9 | panel | `archive.unpack` | Unpack (extract) the archive under the cursor to a chosen target directory | known | Adopt | Matches design.md section 9.4 seed table |
| Alt+F6 | panel | `archive.test` | Test the integrity of the archive under the cursor | inferred | Adopt | TC groups Pack/Unpack/Test around Alt+F5/F6/F9; the precise F6-vs-F9 split needs hands-on confirmation |
| Alt+Enter | panel | `file.properties` | Open the OS-native Properties dialog for the selection | known | Adopt | Matches design.md section 9.4 seed table |
| Alt+Shift+Enter | panel | `file.properties_totalcmd` | Open TC's own multi-file properties / occupied-space summary (distinct from the OS dialog on Alt+Enter) | uncertain | Adopt | Recalled but the exact modifier chord is not fully certain; verify by hand |
| Ctrl+Enter | panel | `cmdline.insert_name` | Insert the name of the file under cursor into the command line | known | Adopt | Matches design.md section 9.4 seed table |
| Ctrl+Shift+Enter | panel | `cmdline.insert_path` | Insert the full path of the file under cursor into the command line | known | Adopt | Matches design.md section 9.4 seed table |
| Ctrl+P | panel | `cmdline.insert_current_path` | Insert the active panel's current directory path into the command line | inferred | Adopt |  |
| Ctrl+Z | global | `ops.undo` | Undo the last undoable file operation (rename, move, mkdir; not overwrite-copy) | inferred | Adopt | TC added Undo in a fairly recent version; exact undoable scope not hand-verified |
| Enter | panel | `archive.browse_as_dir` | Pressing Enter (or double-click) on a recognised archive opens it as a virtual directory for browsing inside | known | Adopt |  |

##### A.6.2 Navigation

| Key | Context | TC command | TC behaviour | Confidence | Duet decision | Notes |
|---|---|---|---|---|---|---|
| Tab | panel | `focus.other_panel` | Switch keyboard focus between left and right panel | known | Adopt | Matches design.md section 9.4 seed table |
| Enter | panel | `nav.open_or_enter` | Open the file under cursor (execute/associated app) or enter the directory under cursor | known | Adopt |  |
| Backspace | panel | `nav.parent` | Go up to the parent directory | known | Adopt |  |
| Ctrl+PgUp | panel | `nav.parent` | Go up to the parent directory (same as Backspace) | known | Adopt | Matches design.md section 9.4 seed table |
| Ctrl+PgDn | panel | `nav.enter_dir` | Enter the directory under the cursor (same as Enter on a directory), or the archive under it (`archive.enter`) | known | Adopt | On a file it opens the archive in it (`archive.enter`), whatever the name says. Enter opens plain archives (.zip and .tar with its compressed forms) and launches files that are archives only inside (.jar, .docx, .odt, .epub, .deb), as TC does; an association override wins over Enter |
| Ctrl+\ | panel | `nav.root` | Jump to the root of the active drive | known | Adopt | Matches design.md section 9.4 seed table; backslash is the literal key |
| Ctrl+D | panel | `hotlist.open` | Open the Directory Hotlist popup (favourites list with add/organize) | known | Adopt | Matches design.md section 9.4 seed table |
| Alt+Left | panel | `nav.history_back` | Go back in per-panel directory navigation history | inferred | Adopt | Browser-style history nav was added in a later TC version; default binding believed but not hand-verified |
| Alt+Right | panel | `nav.history_forward` | Go forward in per-panel directory navigation history | inferred | Adopt |  |
| Alt+F1 | panel | `drive.change_left` | Open a drive-selector popup for the LEFT panel, regardless of which panel is active | known | Adopt | Matches design.md section 9.4 seed table |
| Alt+F2 | panel | `drive.change_right` | Open a drive-selector popup for the RIGHT panel, regardless of which panel is active | known | Adopt | Matches design.md section 9.4 seed table |
| Up | panel | `nav.cursor_up` | Move cursor up one row | known | Adopt |  |
| Down | panel | `nav.cursor_down` | Move cursor down one row | known | Adopt |  |
| Left | panel | `nav.cursor_left_or_collapse` | In tree/brief multi-column view, move cursor left / collapse | inferred | Adopt |  |
| Right | panel | `nav.cursor_right_or_expand` | In tree/brief multi-column view, move cursor right / expand | inferred | Adopt |  |
| Home | panel | `nav.cursor_top` | Move cursor to first entry | known | Adopt |  |
| End | panel | `nav.cursor_bottom` | Move cursor to last entry | known | Adopt |  |
| PgUp | panel | `nav.page_up` | Move cursor up one page | known | Adopt |  |
| PgDn | panel | `nav.page_down` | Move cursor down one page | known | Adopt |  |
| [a-z0-9] | panel | `nav.quick_search` | Typing a printable character while a panel has focus starts incremental quick-search, jumping to/filtering matching filenames | known | Adopt | Direct descendant of Norton Commander's find-as-you-type |
| Ctrl+S | panel | `nav.quick_search_start` | Explicitly open the Quick Search bar | inferred | Adopt |  |
| Alt+Shift+P | panel | `nav.quick_filter_toggle` | Toggle Quick Filter mode (narrows the listing to matches, rather than just moving the cursor) | uncertain | Adopt | Existence of quick-filter is solid; the exact default chord is not confidently verified |
| Ctrl+Home | panel | `nav.cursor_top` | Possible alternate for Home (jump to first entry) | uncertain | Adopt | May be redundant with plain Home; not certain TC binds this separately |
| Ctrl+End | panel | `nav.cursor_bottom` | Possible alternate for End (jump to last entry) | uncertain | Adopt | May be redundant with plain End; not certain TC binds this separately |
| Num Enter | panel | `nav.open_or_enter` | Numeric-keypad Enter behaves the same as the main Enter key | known | Adopt |  |

##### A.6.3 Selection

| Key | Context | TC command | TC behaviour | Confidence | Duet decision | Notes |
|---|---|---|---|---|---|---|
| Ins | panel | `sel.toggle_and_advance` | Toggle selection of the entry under cursor and move cursor to next entry | known | Adopt | Matches design.md section 9.4 seed table |
| Space | panel | `sel.toggle_and_size` | Toggle selection of entry under cursor; if it's a directory, also computes and shows its size | known | Adopt | Matches design.md section 9.4 seed table |
| Num + | panel | `sel.by_mask` | Select files matching a wildcard mask (prompts, defaults to *.*) | known | Adopt | Matches design.md section 9.4 seed table; numeric-keypad plus |
| Num - | panel | `unsel.by_mask` | Deselect files matching a wildcard mask | known | Adopt | Matches design.md section 9.4 seed table |
| Num * | panel | `sel.invert` | Invert the current selection | known | Adopt | Matches design.md section 9.4 seed table |
| Ctrl+Num + | panel | `sel.all` | Select all files and directories unconditionally (no mask prompt) | known | Adopt |  |
| Ctrl+Num - | panel | `unsel.all` | Deselect everything unconditionally | known | Adopt |  |
| Shift+Up | panel | `sel.extend_up` | Extend range selection upward one row (Explorer-style range select, layered on TC's cursor/selection split per FR-SEL-01) | known | Adopt |  |
| Shift+Down | panel | `sel.extend_down` | Extend range selection downward one row | known | Adopt |  |
| Shift+PgUp | panel | `sel.extend_page_up` | Extend range selection up one page | known | Adopt |  |
| Shift+PgDn | panel | `sel.extend_page_down` | Extend range selection down one page | known | Adopt |  |
| Shift+Home | panel | `sel.extend_top` | Extend range selection to the first entry | known | Adopt |  |
| Shift+End | panel | `sel.extend_bottom` | Extend range selection to the last entry | known | Adopt |  |
| Shift+Num + | panel | `sel.by_mask` | Open the Select group dialog with its files-only/include-directories choice flipped | inferred | Adopt | TC 11 parity supplied by the project owner for G3 audit item 4a (2026-12-17), replacing an earlier `uncertain` same-extension guess; not hand-checked against a TC 11 install |
| Alt+Num + | panel | `sel.same_extension` | Select all files with the same extension as the entry under cursor | inferred | Adopt | TC 11 parity supplied by the project owner for G3 audit item 4a (2026-12-17); not hand-checked against a TC 11 install |
| Alt+Num - | panel | `unsel.same_extension` | Unselect all files with the same extension as the entry under cursor | inferred | Adopt | TC 11 parity supplied by the project owner for G3 audit item 4a (2026-12-17); not hand-checked against a TC 11 install |

##### A.6.4 Panel management

| Key | Context | TC command | TC behaviour | Confidence | Duet decision | Notes |
|---|---|---|---|---|---|---|
| Ctrl+U | panel | `panel.swap` | Swap the contents (paths) of the left and right panel | known | Adopt | Matches design.md section 9.4 seed table |
| Ctrl+Right | panel | `panel.transfer_right` | `cm_TransferRight`: open the directory under the cursor (the current directory when the cursor is on a file or `..`) in the right panel; with text in the command line, move its cursor one word instead | uncertain | Adopt (since G3 item 6) | Corrected 2026-12-17 from a "copy path to the other panel" reading; the direction is absolute. From TC 11 documentation, not hand-verified. From d6646c4 until G3 item 6 these keys resized the splitter instead, undocumented; the splitter moved to `Ctrl+Shift+←/→` (A.4) |
| Ctrl+Left | panel | `panel.transfer_left` | `cm_TransferLeft`: open the directory under the cursor (the current directory when the cursor is on a file or `..`) in the left panel; with text in the command line, move its cursor one word instead | uncertain | Adopt (since G3 item 6) | Mirror of Ctrl+Right; see note above |
| Ctrl+B | panel | `panel.branch_view` | Toggle Branch View: flatten the current directory and all subdirectories into one listing | known | Adopt | Matches design.md section 9.4 seed table. Built in T-6.1.13 (files only, TC's default). TC's Ctrl+Shift+B (branch view of the selected folders only) is **not built yet**: Ctrl+Shift+B does nothing in Duet (`known_issues.md`, FR-NAV-10 / T-6.1.13). |
| Ctrl+Q | panel | `panel.quick_view` | Toggle Quick View mode: the inactive panel becomes a live preview of the cursor position in the active panel | known | Adopt | Matches design.md section 9.4 seed table |
| Ctrl+F10 | panel | `panel.toggle_tree` | Toggle a directory-tree view in place of the file list | uncertain | Adopt | Recalled but exact modifier not confidently verified -- may be Alt+F10 instead |

##### A.6.5 Tabs

| Key | Context | TC command | TC behaviour | Confidence | Duet decision | Notes |
|---|---|---|---|---|---|---|
| Ctrl+T | panel | `tab.new` | Open a new tab (duplicate of current directory) in the active panel | known | Adopt | Matches design.md section 9.4 seed table |
| Ctrl+W | panel | `tab.close` | Close the active tab | known | **Adopt**, converges with Linux -> §A.1.2 | Matches design.md section 9.4 seed table; also happens to match the Linux/browser convention -- see Appendix A |
| Ctrl+Shift+T | panel | `tab.reopen_closed` | Reopen the most recently closed tab | inferred | Adopt | Plausible by analogy with browsers; exact default chord not hand-verified |
| Ctrl+Tab | panel | `tab.next` | Switch to the next tab in the active panel | known | Adopt |  |
| Ctrl+Shift+Tab | panel | `tab.prev` | Switch to the previous tab in the active panel | known | Adopt |  |
| Ctrl+1..Ctrl+9 | panel | `tab.switch_to_n` | Switch directly to tab N | uncertain | Adopt | May actually collide with the Ctrl+1..Ctrl+9 view-mode bindings below in real TC; the two need reconciling by hand |

##### A.6.6 View modes and sorting

| Key | Context | TC command | TC behaviour | Confidence | Duet decision | Notes |
|---|---|---|---|---|---|---|
| Ctrl+1 | panel | `view.mode_brief` | Switch active panel to Brief view (filenames only, multi-column) | known | Adopt |  |
| Ctrl+2 | panel | `view.mode_full` | Switch active panel to Full view (name, size, date, attributes columns) | known | Adopt |  |
| Ctrl+3 | panel | `view.mode_wide` | Switch active panel to Wide view (filenames only, single column, larger) | known | Adopt |  |
| Ctrl+4..Ctrl+9 | panel | `view.mode_custom_n` | Switch to a user-customisable column view (additional slots) | inferred | Adopt | Existence of customisable view slots is well known; exact key range not hand-verified, may collide with tab-switch-by-number |
| Ctrl+F3 | panel | `sort.by_name` | Sort the active panel by name | uncertain | **Adopt**, friction flagged -> §A.3 | Kept by owner decision (G3 item 5) despite KDE/Xfce desktop-switch collisions (A.3); mapping and repeat-reverses not hand-verified on TC 11. |
| Ctrl+F4 | panel | `sort.by_extension` | Sort the active panel by extension | uncertain | **Adopt**, friction flagged -> §A.3 | See note on Ctrl+F3 |
| Ctrl+F5 | panel | `sort.by_date` | Sort the active panel by date/time | uncertain | Adopt | See note on Ctrl+F3 |
| Ctrl+F6 | panel | `sort.by_size` | Sort the active panel by size | uncertain | Adopt | See note on Ctrl+F3 |
| Ctrl+F7 | panel | `sort.unsorted` | Disable sorting (directory / unsorted order) | uncertain | Adopt | See note on Ctrl+F3 |
| Ctrl+F8 | panel | `panel.toggle_hidden` | Toggle display of hidden and system files/directories | uncertain | Adopt | Best-recollection guess; may instead be Show-menu-only with no default accelerator. Duet also adds Ctrl+H as a Linux-convention alias regardless -- see Appendix A |
| Ctrl+F1 | global | `toolbar.toggle_large_icons` | Toggle the button bar's large-icon display mode | uncertain | Adopt | Loosely recalled; not hand-verified |
| Ctrl+F2 | global | `toolbar.toggle_small_icons` | Toggle the button bar's small-icon display mode | uncertain | Adopt | Loosely recalled; not hand-verified |

##### A.6.7 Tools (search, compare, sync, archives)

| Key | Context | TC command | TC behaviour | Confidence | Duet decision | Notes |
|---|---|---|---|---|---|---|
| Alt+F7 | panel | `tool.search` | Open the Find Files dialog (name/content search, feeds results back as a synthetic panel listing) | known | Adopt | Matches design.md section 9.4 seed table |
| Ctrl+M | panel | `tool.multi_rename` | Open the Multi-Rename Tool for the selection | known | Adopt | Matches design.md section 9.4 seed table |
| Alt+F8 | panel | `cmdline.history` | Show the command line's recall history as a dropdown | inferred | Adopt |  |
| (none) | panel | `tool.compare_by_content` | Compare two selected files byte-by-byte (opens a diff/compare view) | known | Adopt | No default keyboard accelerator in stock TC -- toolbar/menu only |
| (none) | panel | `tool.synchronize_dirs` | Open Synchronize Directories (two-pane diff/sync tool) | known | Adopt | No default keyboard accelerator in stock TC -- toolbar/menu only |
| (none) | panel | `tool.compare_dirs` | Compare the two panels' directory contents, highlighting files that differ or are missing on one side | known | Adopt | No default keyboard accelerator in stock TC |
| (none) | panel | `tools.open_terminal` | Open a system command-prompt/terminal window at the active panel's current directory | known | Adopt | No default keyboard accelerator in stock TC; highly relevant to Duet's embedded terminal (P3 persona) |
| (none) | global | `config.options` | Open the Options/Preferences dialog | known | Adopt | No default keyboard accelerator in stock TC |
| Ctrl+N | panel | `ftp.new_connection` | Open the 'New FTP/SFTP connection' dialog | uncertain | Adopt | Recalled loosely from the Net menu; default accelerator not confidently verified |

##### A.6.8 Global / menu-equivalent / text-field shortcuts

| Key | Context | TC command | TC behaviour | Confidence | Duet decision | Notes |
|---|---|---|---|---|---|---|
| F1 | global | `help.show` | Open context-sensitive help | known | Adopt |  |
| F10 | global | `menu.activate` | Activate/focus the main menu bar (standard Win32 system accelerator -- same mechanism as pressing Alt; not TC application code) | known | **Adopt**, caveat noted -> §A.1.3 | See design.md Appendix A -- explicit conflict discussion vs Linux terminal-emulator F10 usage and the mc-lineage 'F10=Quit' convention |
| F9 | panel | `menu.source_panel` | Activate the menu above the source panel (left or right) | known | **Replace** -> `tool.search` (§A.4) | TC help, "Keyboard layout": activate menu above source window. Duet has no menu bar; F9 is Find Files instead, since GNOME grabs Alt+F7 |
| Alt+F4 | global | `app.quit` | Quit Total Commander | known | Adopt |  |
| Alt | global | `menu.activate` | Activate/focus the main menu bar (alternate to F10) | known | Adopt |  |
| Shift+F10 | global | `menu.context` | Open the context menu for the item under cursor (Windows-standard 'Application key' equivalent, not TC-specific) | known | Adopt | In a file panel: the row menu (the right-click one) for the cursor row or the selection, shown below the cursor row; on `..` the folder's menu; in the Tree view a notice ("No menu in Tree view."). The Menu key does the same (§A.4). Added after the G3 UAT, round 2 |
| Esc | global | `dlg.cancel` | Cancel the current dialog / clear the command line / close an overlay | known | Adopt |  |
| Enter | global | `dlg.confirm` | Confirm the dialog's default action | known | Adopt |  |
| Alt+F | global | `menu.open_files_menu` | Open the 'Files' top-level menu (standard Win32 mnemonic underline) | known | Adopt | Not TC-specific; other top-level menu mnemonics follow the same convention but individual letters were not all verified |
| Ctrl+C | panel | `clipboard.copy_files` | Copy selected files/dirs to the OS clipboard as a file list (paste elsewhere with Ctrl+V, including into other file managers) | inferred | **Adopt**, context-scoped -> §A.1.1 | TC added OS-clipboard file copy/paste in a fairly recent version; exact version/behaviour not hand-verified. One of the three required conflict resolutions -- see design.md Appendix A |
| Ctrl+V | panel | `clipboard.paste_files` | Paste files from the OS clipboard into the active panel's directory (copy, or move if the source was cut) | inferred | **Adopt**, context-scoped -> §A.1.1 | See Ctrl+C note |
| Ctrl+X | panel | `clipboard.cut_files` | Mark selected files for a clipboard 'cut' (move-on-paste rather than copy-on-paste) | inferred | **Adopt**, context-scoped -> §A.1.1 | Least certain of the three -- TC's cut/paste-as-move semantics for files were not confidently recalled in full detail |
| Ctrl+C | cmdline | `text.copy` | Standard text-copy inside the command line / rename field / any editable text control | known | **Adopt**, context-scoped -> §A.1.1 | Ordinary OS text-edit accelerator, not TC-specific |
| Ctrl+V | cmdline | `text.paste` | Standard text-paste inside the command line / rename field / any editable text control | known | **Adopt**, context-scoped -> §A.1.1 |  |
| Ctrl+X | cmdline | `text.cut` | Standard text-cut inside the command line / rename field / any editable text control | known | **Adopt**, context-scoped -> §A.1.1 |  |
| Ctrl+A | cmdline | `text.select_all` | Select all text within an editable text field (path bar, rename field, search box) -- standard OS text-edit accelerator, distinct from the panel-level Ctrl+A (Change Attributes) | known | **Adopt**, context-scoped -> §A.1.1 / A.2 | Directly resolves the Ctrl+A ambiguity via context-scoping -- ties to design.md Appendix A discussion |
| Up | cmdline | `cmdline.history_prev` | Recall the previous command-line entry from history | known | Adopt |  |
| Down | cmdline | `cmdline.history_next` | Recall the next command-line entry from history | known | Adopt |  |
| Esc | cmdline | `cmdline.clear` | Clear the command line text | known | Adopt |  |
| Ctrl+Ins | cmdline | `text.copy` | Alternate Windows/X11 text-copy accelerator inside an editable text field | known | **Adopt**, context-scoped -> §A.1.1 | Classic alternate clipboard triad (Ctrl+Ins/Shift+Ins/Shift+Del); universal text-edit convention, not TC-specific |
| Shift+Ins | cmdline | `text.paste` | Alternate text-paste accelerator inside an editable text field | known | **Adopt**, context-scoped -> §A.1.1 |  |
| Shift+Delete | cmdline | `text.cut` | Alternate text-cut accelerator inside an editable text field -- distinct from the panel-level Shift+Delete (permanent file delete) purely by context | known | **Adopt**, context-scoped -> §A.1.1 | Good illustration of why context-scoping (design.md section 9.4) matters: same chord, different meaning by focus |
| Home | cmdline | `text.cursor_line_start` | Move text cursor to the start of the command-line text -- distinct from the panel-level Home (cursor to first entry) | known | Adopt |  |
| End | cmdline | `text.cursor_line_end` | Move text cursor to the end of the command-line text -- distinct from the panel-level End (cursor to last entry) | known | Adopt |  |
| Ctrl+Left | cmdline | `text.word_left` | Move text cursor one word left -- distinct from the panel-level Ctrl+Left (pull path from other panel) | known | Adopt |  |
| Ctrl+Right | cmdline | `text.word_right` | Move text cursor one word right -- distinct from the panel-level Ctrl+Right (push path to other panel) | known | Adopt |  |
| Alt+Down | cmdline | `cmdline.open_history_dropdown` | Open the command line's history as a dropdown (standard Windows combo-box convention) | uncertain | Adopt | Presence of this exact chord in TC's command line not confidently verified |

##### A.6.9 Viewer (Lister) context

| Key | Context | TC command | TC behaviour | Confidence | Duet decision | Notes |
|---|---|---|---|---|---|---|
| F3 | viewer | `viewer.close` | Close the internal viewer (Lister) and return focus to the panel | inferred | Adopt | Also plausible that F3 opens the NEXT file for viewing rather than closing; TC's Lister historically overloads F3 -- needs hands-on disambiguation |
| Esc | viewer | `viewer.close` | Close the internal viewer | known | Adopt |  |
| Ctrl+F | viewer | `viewer.find` | Find text within the viewed file | known | Adopt | Standard text-viewer convention TC follows |
| Ctrl+G | viewer | `viewer.goto_offset` | Go to a specific byte offset (hex mode) or line (text mode) | inferred | Adopt |  |
| Space | viewer | `viewer.page_down` | Scroll one page down (or forward, in binary/hex mode) | known | Adopt |  |
| Backspace | viewer | `viewer.page_up` | Scroll one page up | inferred | Adopt |  |
| Ctrl+PgDn | viewer | `viewer.next_file` | Load the next file in the panel into the viewer without closing it | inferred | Adopt | Well-loved TC feature (browse files without leaving the viewer); exact chord recalled with only moderate confidence |
| Ctrl+PgUp | viewer | `viewer.prev_file` | Load the previous file in the panel into the viewer | inferred | Adopt |  |
| W | viewer | `viewer.toggle_wrap` | Toggle line wrap in text mode | uncertain | Adopt | Classic Lister behaviour from the DOS era; not confirmed present with this exact key in TC 11's Lister |
| Ctrl+1 | viewer | `viewer.mode_text` | Switch viewer to Text mode | uncertain | Adopt |  |
| Ctrl+2 | viewer | `viewer.mode_hex` | Switch viewer to Hex mode | uncertain | Adopt |  |
| Ctrl+3 | viewer | `viewer.mode_binary` | Switch viewer to Binary/ASCII-table mode | uncertain | Adopt |  |

##### A.6.10 Editor context

| Key | Context | TC command | TC behaviour | Confidence | Duet decision | Notes |
|---|---|---|---|---|---|---|
| Ctrl+S | editor | `editor.save` | Save the file being edited | known | Adopt | Standard text-editor convention |
| Ctrl+Z | editor | `editor.undo` | Undo last edit | known | Adopt |  |
| Ctrl+Y | editor | `editor.redo` | Redo | inferred | Adopt |  |
| Ctrl+F | editor | `editor.find` | Find text | known | Adopt |  |
| Ctrl+H | editor | `editor.replace` | Find and replace | inferred | Adopt | Standard convention; TC's internal editor is minimal and may or may not implement this |
| Ctrl+G | editor | `editor.goto_line` | Go to a specific line number | inferred | Adopt |  |
| Esc | editor | `editor.close_prompt` | Close the editor (prompts to save if modified) | known | Adopt |  |

##### A.6.11 Dialog context

| Key | Context | TC command | TC behaviour | Confidence | Duet decision | Notes |
|---|---|---|---|---|---|---|
| Alt+Y | dialog | `dlg.overwrite_yes` | In the file-exists conflict dialog: overwrite this file | inferred | Adopt |  |
| Alt+A | dialog | `dlg.overwrite_all` | Overwrite all remaining conflicts without asking again | inferred | Adopt |  |
| Alt+N | dialog | `dlg.overwrite_no` | Skip this file | inferred | Adopt |  |
| Esc | dialog | `dlg.overwrite_no` | Skip this file / cancel the conflict prompt | known | Adopt |  |
| Alt+S | dialog | `dlg.overwrite_skip_all` | Skip all remaining conflicts | inferred | Adopt |  |
| Alt+R | dialog | `dlg.rename` | Rename the incoming file instead of overwriting | inferred | Adopt |  |
| Tab | dialog | `dlg.next_field` | Move focus to the next field/button in a dialog | known | Adopt |  |
| Shift+Tab | dialog | `dlg.prev_field` | Move focus to the previous field/button in a dialog | known | Adopt |  |

## Appendix B — Glossary

| Term | Meaning |
|---|---|
| OFM | Orthodox File Manager — the two-panel, keyboard-driven, command-line-integrated lineage from Norton Commander |
| Source / target panel | The active panel is the source of operations; the inactive one is the default destination |
| VFS | Virtual filesystem — a backend addressable through the same interface as local disk |
| WCX / WFX / WDX / WLX | Total Commander's packer / filesystem / content / lister plugin classes |
| Reflink | Copy-on-write clone of file extents (`FICLONE`), instant and space-free on btrfs/xfs |
| Journal | The append-only record of an operation's intended and completed steps, enabling crash recovery |

## Appendix C — ADR index

| ADR | Title | Status |
|---|---|---|
| ADR-001 | GPUI + gpui-component for the shell | **Accepted, unconditionally (G0 passed 2026-08-10)** |
| ADR-002 | UI-framework-agnostic core | Accepted |
| ADR-003 | Pin GPUI, isolate churn behind a compat shim | Accepted |
| ADR-004 | WASM component plugins over native `.so` | **Accepted, finalized (G2, 2026-08-11) — S-7 confirmed 60–130x call-overhead margin** |
| ADR-005 | Own the trash/clipboard/mount integration rather than depend on GIO | **Accepted, finalized (G2, 2026-08-11) — forced anyway by S-2's clipboard finding** |
| ADR-006 | `opendal` vs. hand-rolled remote backends | **Decided (G2, 2026-08-11) — hybrid: opendal for S3/WebDAV/FTP, hand-rolled for SFTP/SMB** |
| ADR-007 | Vendor-and-patch `gpui`/`blade-graphics` for the Wayland out-of-date swapchain freeze | **Accepted (2026-09-04) — two small `DUET PATCH` hunks under `vendor/`, re-applied or retired at every ADR-003 bump** |
| ADR-008 | Archive formats in `crates/duet-archive` over one framework (sanitiser, limits, index, read-only `ArchiveFs`) | **Accepted (2026-12-23, T-6.1.2)** |
