// SPDX-License-Identifier: MIT
//! `Plan` — a materialised, ordered list of [`Step`]s (design.md §9.3).
//!
//! "A job is a `Plan`: a materialised, ordered list of `Step`s produced by
//! walking the source set. Planning is itself async and cancellable and
//! produces the totals (files, bytes) that make honest progress possible."
//! The actual async/cancellable walk is T-5.1.1's job; this task's scope is
//! the `Plan` *data shape* the walk produces — required to be serializable
//! (T-2.3.1's AC: "a hand-written plan for 'copy a 3-file directory'
//! serialises and deserialises") since it is also exactly what a journal's
//! `JournalRecord::JobStarted` record and a resume-after-crash reader
//! persist and reload (see [`crate::journal`]).

use serde::{Deserialize, Serialize};

use crate::anchor::DeviceAnchor;
use crate::conflict::ConflictPolicy;
use crate::step::Step;

/// Options in effect when a [`Plan`] was produced, carried alongside the
/// step list so a serialized plan is self-describing — a recovery reader
/// replaying a journal doesn't need a live `Job`/queue to reinterpret what
/// "the default" meant at plan time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlanOptions {
    /// The policy for any conflict nothing else has answered. The executor
    /// asks a live resolver, when the job has one, *before* falling back
    /// to this, so it applies to every conflict only in a job enqueued
    /// without a resolver (see the crate doc's `conflict` entry).
    pub default_conflict: ConflictPolicy,
    /// FR-OPS-08: run post-copy verification (BLAKE3) as part of this job.
    pub verify: bool,
    /// When a copied file is made durable before it is published under its
    /// final name (FR-OPS-07; `docs/crash-safety.md`). Absent from journals
    /// written before the field existed, which therefore resume with the
    /// default.
    #[serde(default)]
    pub durability: Durability,
}

impl Default for PlanOptions {
    /// The conservative default: never clobber silently, no extra
    /// verification pass unless the caller opts in, every copy durable
    /// before it is published.
    fn default() -> Self {
        PlanOptions {
            default_conflict: ConflictPolicy::Skip,
            verify: false,
            durability: Durability::default(),
        }
    }
}

/// How a copied file is made durable before the step that wrote it is
/// reported done (FR-OPS-07: never a silently truncated destination, power
/// loss included). Applies to plain copies: a plan that removes sources on
/// the strength of its copies (a cross-device move) always runs as
/// [`Durability::PerFile`], whatever this says.
///
/// The setting `operations.copy_durability` (`docs/config-schema.md`)
/// selects it; its values are this type's [`std::str::FromStr`] spellings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Durability {
    /// `cp` semantics: published by rename with no flush. After a power cut
    /// a file can exist under its final name with less than its content
    /// while the journal says it was copied. Kept for a user who chooses
    /// speed over that guarantee, explicitly.
    None,
    /// Group commit (the default). Staged copies are collected into a
    /// window -- up to 4096 files, 64 MiB or 400 ms, or until every copy in
    /// flight is waiting -- and made durable with one whole-filesystem
    /// flush (`syncfs`); then each is renamed into place, and the renames
    /// are made durable by the next flush before the step reports success.
    /// A backend without a trustworthy whole-filesystem flush gets one
    /// `fsync` per file and per directory entry, issued together for the
    /// window. Same guarantee as `PerFile`, at roughly the cost of one
    /// flush per window (`docs/perf-baseline.md`).
    #[default]
    Batched,
    /// One `fsync` of each file before its rename and one of its directory
    /// after, inline in the step. What a cross-device move uses.
    PerFile,
}

impl Durability {
    /// The spelling `operations.copy_durability` uses.
    pub fn as_setting(self) -> &'static str {
        match self {
            Durability::None => "none",
            Durability::Batched => "batched",
            Durability::PerFile => "per_file",
        }
    }
}

impl std::str::FromStr for Durability {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(Durability::None),
            "batched" => Ok(Durability::Batched),
            "per_file" => Ok(Durability::PerFile),
            other => Err(format!(
                "copy_durability must be \"batched\", \"per_file\" or \"none\", not {other:?}"
            )),
        }
    }
}

/// Totals a `Plan` reports up front, so `duet-ops`'s progress reporting is
/// honest (FR-OPS-03) rather than inferred from steps executed so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PlanTotals {
    /// Count of `CreateDir` steps.
    pub dirs: u64,
    /// Count of steps that produce a file-shaped destination entry
    /// (`CopyFile`, `Reflink`, `Link`) — what "N files remaining" (FR-OPS-03)
    /// counts against.
    pub files: u64,
    /// Sum of `Step::planned_bytes()` across the whole plan.
    pub bytes: u64,
    /// Count of `Link` steps specifically — T-5.1.7's hardlink-graph dedup
    /// "reports" itself through this field (a subset of `files`, which
    /// already counts every `Link` step too): how many of this job's files
    /// were preserved as a hardlink to an already-copied inode instead of
    /// a second physical copy.
    pub hardlinks_preserved: u64,
}

/// A materialised, ordered list of [`Step`]s, with the totals that make
/// honest two-level progress (FR-OPS-03) possible from the moment a job
/// starts running, before a single byte has moved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub steps: Vec<Step>,
    pub totals: PlanTotals,
    pub options: PlanOptions,
    /// The folders the job works in and the device each was on when it
    /// was planned: the executor stops the job when one of them is no
    /// longer there (an unmounted drive; see [`DeviceAnchor`]). Empty for a
    /// plan with nothing to guard, and in journals written before the field
    /// existed.
    #[serde(default)]
    pub anchors: Vec<DeviceAnchor>,
}

impl Plan {
    /// Builds a `Plan` from an already-produced step list, computing
    /// `totals` from the steps themselves so callers (including this
    /// crate's own tests) never have to keep a hand-maintained total in
    /// sync with the step list by hand.
    pub fn new(steps: Vec<Step>, options: PlanOptions) -> Self {
        let totals = Self::compute_totals(&steps);
        Plan {
            steps,
            totals,
            options,
            anchors: Vec::new(),
        }
    }

    /// The same plan, guarded by `anchors` (see [`Plan::anchors`]).
    pub fn with_anchors(mut self, anchors: Vec<DeviceAnchor>) -> Self {
        self.anchors = anchors;
        self
    }

    /// Computes [`PlanTotals`] from a step list. Exposed separately from
    /// [`Plan::new`] so a planner that streams steps incrementally (T-5.1.1:
    /// "planning is itself async and cancellable") can recompute totals as
    /// it goes without constructing a throwaway `Plan` each time.
    pub fn compute_totals(steps: &[Step]) -> PlanTotals {
        use crate::step::StepKind;
        let mut totals = PlanTotals::default();
        for step in steps {
            match step.kind() {
                StepKind::CreateDir => totals.dirs += 1,
                StepKind::CopyFile | StepKind::Reflink => totals.files += 1,
                StepKind::Link => {
                    totals.files += 1;
                    totals.hardlinks_preserved += 1;
                }
                // A `Symlink` step does produce a new file-shaped
                // destination entry, so it counts toward `files` exactly
                // as `Link` does -- but never toward
                // `hardlinks_preserved`, which specifically counts
                // T-5.1.7's inode-dedup wins and has nothing to do with
                // symbolic links.
                StepKind::Symlink => totals.files += 1,
                StepKind::Rename
                | StepKind::SetMeta
                | StepKind::Remove
                | StepKind::Verify
                | StepKind::WriteTrashInfo
                // Nothing is carried over, so nothing is promised.
                | StepKind::Skip => {}
            }
            totals.bytes += step.planned_bytes();
        }
        totals
    }
}

#[cfg(test)]
mod tests {
    use duet_types::{MountId, UnixPathBuf, VPath};

    use super::*;
    use crate::step::Step;

    fn vpath(p: &str) -> VPath {
        VPath::new(MountId::local(), UnixPathBuf::new(p).unwrap())
    }

    /// Hand-writes the plan for "copy a 3-file directory" (`src/` containing
    /// `a.txt`, `b.txt`, `c.txt`, copied into a freshly created `dst/`) and
    /// round-trips it through JSON. This is T-2.3.1's AC verbatim: "a
    /// hand-written plan for 'copy a 3-file directory' serialises and
    /// deserialises" — not merely asserting the derive macros exist, but
    /// actually serializing, actually deserializing, and comparing the
    /// result to the original.
    fn copy_three_file_directory_plan() -> Plan {
        let steps = vec![
            Step::CreateDir {
                dest: vpath("/dst"),
                mode: Some(0o755),
            },
            Step::CopyFile {
                source: vpath("/src/a.txt"),
                dest: vpath("/dst/a.txt"),
                size: 100,
                conflict: None,
            },
            Step::CopyFile {
                source: vpath("/src/b.txt"),
                dest: vpath("/dst/b.txt"),
                size: 250,
                conflict: None,
            },
            Step::CopyFile {
                source: vpath("/src/c.txt"),
                dest: vpath("/dst/c.txt"),
                size: 0,
                conflict: Some(ConflictPolicy::AutoRename),
            },
        ];
        Plan::new(steps, PlanOptions::default())
    }

    #[test]
    fn totals_reflect_hand_written_steps() {
        let plan = copy_three_file_directory_plan();
        assert_eq!(plan.totals.dirs, 1);
        assert_eq!(plan.totals.files, 3);
        assert_eq!(plan.totals.bytes, 350);
    }

    #[test]
    fn three_file_directory_plan_serialises_and_deserialises() {
        let plan = copy_three_file_directory_plan();

        let json = serde_json::to_string(&plan).expect("serialize");
        let round_tripped: Plan = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(round_tripped, plan);
        // Not just structural equality -- confirm the wire form actually
        // carries the step data a recovery reader would need, not e.g. an
        // accidentally-opaque blob.
        assert!(json.contains("a.txt"));
        assert!(json.contains("CopyFile"));
        assert!(json.contains("AutoRename"));
    }

    #[test]
    fn a_plan_journaled_before_durability_existed_loads_as_batched() {
        let json = r#"{"steps":[],"totals":{"dirs":0,"files":0,"bytes":0,"hardlinks_preserved":0},"options":{"default_conflict":"Skip","verify":false}}"#;
        let plan: Plan = serde_json::from_str(json).expect("an old journal's plan still loads");
        assert_eq!(plan.options.durability, Durability::Batched);
    }

    #[test]
    fn durability_setting_spellings_round_trip() {
        for durability in [Durability::None, Durability::Batched, Durability::PerFile] {
            assert_eq!(durability.as_setting().parse(), Ok(durability));
        }
        assert!("fsync".parse::<Durability>().is_err());
    }

    #[test]
    fn empty_plan_serialises_and_deserialises() {
        let plan = Plan::new(Vec::new(), PlanOptions::default());
        let json = serde_json::to_string(&plan).expect("serialize");
        let round_tripped: Plan = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(round_tripped, plan);
        assert_eq!(plan.totals, PlanTotals::default());
    }
}
