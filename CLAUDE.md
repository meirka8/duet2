# Duet — instructions for Claude Code sessions

The project playbook (subagent roster, git and PR policy, architectural
boundaries) lives in `AGENTS.md` and applies in full:

@AGENTS.md

The points below are the ones that have been missed in practice and are
therefore restated here, where every session reads them.

## Working pattern that this repository relies on

- Small feature branches off `main`, one PR each. Do not stack PRs: a
  stacked PR merges into its base branch, not `main`. Never delete a
  remote branch, merged or not; they are kept as a record.
- The project owner UATs and merges every PR. Never merge; verify a
  merge with `gh pr view <n> --json state,mergedAt,mergeCommit` before
  syncing `main`.
- Before pushing, the whole gate must be green locally: `cargo build`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo fmt --all --check`, `cargo nextest run --workspace`,
  `scripts/check-gpui-isolation.sh`,
  `scripts/check-gpui-component-facade.sh`, and a short smoke run of
  the binary when the UI changed. Watch CI on the PR and report it.
- Every WBS row touched gets its Status cell updated in
  `documentation/task.md`; deviations from an AC are written there and,
  when user-visible, in `documentation/known_issues.md`.
- The UI thread does no I/O (`duet_vfs::local::mark_ui_thread()` is
  armed in `duet_ui::run`); anything that reads the filesystem runs on
  the core Tokio runtime and comes back through a channel.
- `gpui_component::` may only be named inside `crates/duet-widgets`
  (R-G7); other crates must not depend on `gpui` outside `duet-ui` and
  `duet-widgets` (ADR-002). The lint scripts enforce both.

## Agent team

Claude Code subagents live in `.claude/agents/`. For Claude Code sessions
they replace the roster and delegation playbook in `AGENTS.md` §1 and §4
(the `.agents/agents/` files are for other tools). The main session
orchestrates them (subagents cannot start each other) and is the only
one that commits, pushes or opens PRs.

| Agent | Role | Writes |
| --- | --- | --- |
| `architect` | Turns a WBS row or a phase into PR-sized steps: crates, tests, docs, risks, who builds each | nothing |
| `ui-engineer` | `duet-ui`, `duet-widgets`: panels, table, dialogs, keymap, viewer/editor surfaces, themes, i18n/a11y plumbing | Rust |
| `vfs-engineer` | `duet-vfs` and the crates under it: mount table, archives, remotes, credentials, drives, metadata, search (phases 6, 7) | Rust |
| `ops-engineer` | `duet-ops`, `duet-commands`, `duet-privileged`: planner, executor, journal, recovery, new step kinds, pack/unpack/sync/rename jobs | Rust |
| `plugin-engineer` | `duet-plugin`, `plugins-sdk`: Wasmtime host, WIT, capabilities, plugin classes (phase 8) | Rust, WIT |
| `rust-reviewer` | Reviews every Rust change against the gate, the AC and the architectural rules | nothing |
| `safety-auditor` | Adversarial data-safety and security review of anything that writes, extracts, parses untrusted input, stores secrets or touches the sandbox | scratch only |
| `ux-reviewer` | TC 11 parity, friction, contrast, keyboard completeness, wording on user-visible changes | nothing |
| `qa-engineer` | Smoke runs with isolated XDG dirs, bug reproduction, phase 10 hardening: fuzzing, conformance, matrices, perf, acceptance pass | tests, fuzz, benches |
| `docs-keeper` | task.md Status cells, known_issues.md, `docs/`, Appendix A, gate reports | Markdown, keymap CSV |
| `release-engineer` | CI, cargo-deny, toolchain and GPUI bumps, perf gate, phase 11 packaging and releases | config |

The flow for a WBS row: `architect` plans → the owner settles its open
questions → an engineer builds each step (independent steps in parallel,
each in its own worktree) → `rust-reviewer`, plus `safety-auditor` when
files are written or extracted, untrusted input is parsed, secrets are
stored or the plugin sandbox changes, plus `ux-reviewer` when something
user-visible changed → `qa-engineer` → fixes → `docs-keeper` → commit, PR,
CI. Small fixes skip the architect; nothing skips the review.
