// SPDX-License-Identifier: MIT
//! Steps naming entries inside an archive, run against the local backend.
//!
//! The inner path of `zip:file:///a.zip!/home/u/x` spells a real local
//! file. A journal (or a plan) naming such paths must never make a job, a
//! resume or a discard touch that file. Here every inner path is the path
//! of a decoy that exists: for each step kind, on either side, under every
//! conflict policy that may write. Nothing in the decoy tree may change,
//! and the journal must not come back at the next start.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use duet_ops::{
    CancelToken, ConflictPolicy, JobId, JobKind, Journal, JournalRecord, Plan, PlanOptions,
    PlannerError, RemoveMode, ResumeError, Step, StepFailure, StepOutcome, VerifyAlgorithm,
    plan_copy, plan_move, prepare_resume,
};
use duet_types::{ErrorKind, MetaPatch, MountId, Scheme, Timestamp, UnixPathBuf, VPath};
use duet_vfs::LocalFs;

use crate::harness::{
    Backend, JOB, World, assert_nothing_left_to_recover, block_on, discard, resume, run_job, vp,
    write_file,
};

/// `p`, but inside an archive.
fn inside(p: &Path) -> VPath {
    VPath::new(
        MountId::Nested {
            scheme: Scheme::new("zip").unwrap(),
            parent: Arc::new("file:///a.zip".parse().unwrap()),
        },
        UnixPathBuf::new(p.to_str().unwrap()).unwrap(),
    )
}

/// Every entry below `dir` with what a stray call could have changed.
type Snapshot = Vec<(PathBuf, u64, u32, (i64, i64), Vec<u8>)>;

fn snapshot(dir: &Path) -> Snapshot {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            let m = std::fs::symlink_metadata(&path).unwrap();
            let text = if m.is_dir() {
                stack.push(path.clone());
                Vec::new()
            } else {
                std::fs::read(&path).unwrap()
            };
            let mtime = (m.mtime(), m.mtime_nsec());
            out.push((path, m.ino(), m.mode(), mtime, text));
        }
    }
    out.sort();
    out
}

const PARTIAL: &str = ".duet-partial-7-file";

/// `decoy/`: what the inner paths spell. `mine/`: the local side.
struct Decoys {
    world: World,
}

impl Decoys {
    fn new() -> Decoys {
        let world = World::new();
        for (name, text) in [
            ("decoy/file", "decoy"),
            // Named like a scratch file a discard would remove.
            ("decoy/.duet-partial-7-file", "decoy partial"),
            ("decoy/.duet-partial-8-file", "decoy sibling"),
            ("decoy/dir/x", "decoy x"),
            ("mine/file", "mine"),
            ("mine/other", "another of mine"),
        ] {
            write_file(&world.root.join(name), text.as_bytes());
        }
        std::fs::create_dir(world.root.join("decoy/empty")).unwrap();
        Decoys { world }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.world.root.join(name)
    }

    fn snapshot(&self) -> Snapshot {
        snapshot(&self.world.root)
    }

    /// Every step kind with a foreign path wherever it takes a path.
    fn steps(&self, policy: ConflictPolicy) -> Vec<Step> {
        let file = inside(&self.at("decoy/file"));
        let absent = inside(&self.at("decoy/new"));
        let mine = vp(&self.at("mine/file"));
        let fresh = vp(&self.at("mine/new"));
        let conflict = Some(policy);
        let depends_on = None;
        let mut steps = vec![
            Step::CreateDir {
                dest: absent.clone(),
                mode: Some(0o700),
            },
            Step::CreateDir {
                dest: inside(&self.at("decoy/dir")),
                mode: Some(0o700),
            },
            Step::SetMeta {
                target: file.clone(),
                patch: MetaPatch::default()
                    .with_mode(0o600)
                    .with_modified(Timestamp::EPOCH),
                depends_on,
            },
            Step::Symlink {
                target: "x".into(),
                link_path: absent.clone(),
                depends_on,
            },
            Step::Verify {
                source: file.clone(),
                dest: mine.clone(),
                algorithm: VerifyAlgorithm::Blake3,
                depends_on,
            },
            Step::WriteTrashInfo {
                info_path: absent.clone(),
                content: "[Trash Info]\n".into(),
            },
        ];
        for (name, mode) in [
            ("decoy/file", RemoveMode::File),
            ("decoy/empty", RemoveMode::EmptyDir),
            ("decoy/dir", RemoveMode::Recursive),
        ] {
            steps.push(Step::Remove {
                target: inside(&self.at(name)),
                mode,
                depends_on,
            });
        }
        // Out of the archive and into it, onto a file and onto nothing.
        for (source, dest) in [
            (&file, &mine),
            (&file, &fresh),
            (&mine, &file),
            (&mine, &absent),
            (&file, &absent),
        ] {
            let (source, dest) = (source.clone(), dest.clone());
            steps.extend([
                Step::CopyFile {
                    source: source.clone(),
                    dest: dest.clone(),
                    size: 5,
                    conflict,
                },
                Step::Reflink {
                    source: source.clone(),
                    dest: dest.clone(),
                    size: 5,
                    conflict,
                },
                Step::Rename {
                    source: source.clone(),
                    dest: dest.clone(),
                    conflict,
                    depends_on,
                },
                Step::Link {
                    source,
                    dest,
                    original: None,
                    depends_on,
                },
            ]);
        }
        steps
    }

    /// The journal of a job killed with `step`'s intent on disk.
    fn interrupted(&self, step: &Step) {
        let mut journal = Journal::open(JobId(JOB), &self.world.state).unwrap();
        let partial_name = matches!(step, Step::CopyFile { .. } | Step::Reflink { .. })
            .then(|| PARTIAL.to_string());
        journal
            .append_batch(&[
                JournalRecord::JobStarted {
                    job_id: JobId(JOB),
                    started_at: Timestamp::EPOCH,
                    plan: Plan::new(vec![step.clone()], PlanOptions::default()),
                    kind: JobKind::Copy,
                },
                JournalRecord::Intent {
                    step_index: 0,
                    step: step.clone(),
                    partial_name,
                },
            ])
            .unwrap();
    }
}

const POLICIES: [ConflictPolicy; 3] = [
    ConflictPolicy::Overwrite,
    ConflictPolicy::OverwriteIfDifferentSize,
    ConflictPolicy::AutoRename,
];

/// Both ways a copy is made: the kernel's, and the executor's own.
const BACKENDS: [Backend; 2] = [Backend::Local, Backend::Buffered];

#[test]
fn no_step_on_a_path_inside_an_archive_touches_the_local_file_it_spells() {
    let d = Decoys::new();
    let before = d.snapshot();
    let mut job = 100;
    for backend in BACKENDS {
        for policy in POLICIES {
            for step in d.steps(policy) {
                job += 1;
                let options = PlanOptions {
                    default_conflict: policy,
                    ..PlanOptions::default()
                };
                let report = run_job(
                    backend.fs(),
                    &d.world.state,
                    job,
                    JobKind::Copy,
                    Plan::new(vec![step.clone()], options),
                    1,
                );
                assert_eq!(report.errors.len(), 1, "{step:?}: {report:?}");
                assert_eq!(d.snapshot(), before, "{backend:?} {step:?}");
            }
        }
    }
    assert_nothing_left_to_recover(&d.world);
}

#[test]
fn an_interrupted_step_inside_an_archive_can_be_discarded_and_touches_nothing() {
    let count = Decoys::new().steps(ConflictPolicy::Overwrite).len();
    for n in 0..count {
        let d = Decoys::new();
        let step = d.steps(ConflictPolicy::Overwrite).swap_remove(n);
        let before = d.snapshot();
        d.interrupted(&step);
        let report = d.world.scan(JOB).expect("the job was interrupted");
        discard(&d.world, Backend::Local, &report);
        assert_nothing_left_to_recover(&d.world);
        assert_eq!(d.snapshot(), before, "{step:?}");
    }
}

/// A resume fails the step (the local backend cannot do it) and says so;
/// that, too, is the end of the journal. One that would read out of an archive, of
/// which there is none here, is refused before that: the job can be discarded.
#[test]
fn an_interrupted_step_inside_an_archive_can_be_resumed_and_touches_nothing() {
    let count = Decoys::new().steps(ConflictPolicy::Overwrite).len();
    let mut refusals = 0;
    for n in 0..count {
        let d = Decoys::new();
        let step = d.steps(ConflictPolicy::Overwrite).swap_remove(n);
        let before = d.snapshot();
        d.interrupted(&step);
        let report = d.world.scan(JOB).expect("the job was interrupted");
        if let Step::CopyFile { source, .. }
        | Step::Reflink { source, .. }
        | Step::Verify { source, .. } = &step
            && source.is_nested()
        {
            let refused = block_on(prepare_resume(&LocalFs, &report, &d.world.state));
            let gone = matches!(refused, Err(ResumeError::Archive { gone: true, .. }));
            assert!(gone, "{step:?}");
            assert_eq!(d.snapshot(), before, "{step:?}");
            let report = d.world.scan(JOB).expect("it is still an interrupted one");
            discard(&d.world, Backend::Local, &report);
            assert_nothing_left_to_recover(&d.world);
            assert_eq!(d.snapshot(), before, "{step:?}");
            refusals += 1;
            continue;
        }
        let resumed = resume(&d.world, Backend::Local, &report);
        assert_eq!(resumed.decision.already_applied, [0u32; 0], "{step:?}");
        let run = resumed.report.expect("the step was tried again");
        assert_eq!(run.errors.len(), 1, "{step:?}: {run:?}");
        assert_nothing_left_to_recover(&d.world);
        assert_eq!(d.snapshot(), before, "{step:?}");
    }
    assert!(refusals > 0 && refusals < count, "{refusals} of {count}");
}

/// The archive is there and the one that was planned, but nothing can read it:
/// not "another archive", and nothing is touched.
#[test]
fn a_resume_that_cannot_read_the_archive_says_so_and_touches_nothing() {
    let d = Decoys::new();
    let archive = vp(&d.at("mine/other"));
    let step = Step::CopyFile {
        source: VPath::new(
            MountId::Nested {
                scheme: Scheme::new("zip").unwrap(),
                parent: Arc::new(archive.clone()),
            },
            UnixPathBuf::new(d.at("decoy/file").to_str().unwrap()).unwrap(),
        ),
        dest: vp(&d.at("mine/new")),
        size: 5,
        conflict: None,
    };
    d.interrupted(&step);
    let before = d.snapshot();
    let mut report = d.world.scan(JOB).expect("the job was interrupted");
    let stamp = block_on(duet_vfs::mount::container_stamp(&LocalFs, &archive)).unwrap();
    report.plan.containers = vec![stamp];
    match block_on(prepare_resume(&LocalFs, &report, &d.world.state)) {
        Err(ResumeError::Unopened { archive: which, .. }) => assert_eq!(which, archive),
        other => panic!("{other:?}"),
    }
    assert_eq!(d.snapshot(), before);
    // Another one now.
    std::fs::write(d.at("mine/other"), "longer than it was before").unwrap();
    let refused = block_on(prepare_resume(&LocalFs, &report, &d.world.state));
    let another = matches!(refused, Err(ResumeError::Archive { gone: false, .. }));
    assert!(another, "{refused:?}");
}

/// What the discard skips is only what the local backend cannot have
/// written: a local scratch file is still removed, and one that cannot be
/// still keeps the journal.
#[test]
fn a_local_partial_beside_a_foreign_one_is_still_removed() {
    let d = Decoys::new();
    let copy = |dest: VPath| Step::CopyFile {
        source: vp(&d.at("mine/other")),
        dest,
        size: 5,
        conflict: None,
    };
    let steps = vec![
        copy(inside(&d.at("decoy/file"))),
        copy(vp(&d.at("mine/file"))),
    ];
    let partial = d.at("mine").join(PARTIAL);
    write_file(&partial, b"half");
    let mut records = vec![JournalRecord::JobStarted {
        job_id: JobId(JOB),
        started_at: Timestamp::EPOCH,
        plan: Plan::new(steps.clone(), PlanOptions::default()),
        kind: JobKind::Copy,
    }];
    for (i, step) in steps.into_iter().enumerate() {
        records.push(JournalRecord::Intent {
            step_index: i as u32,
            step,
            partial_name: Some(PARTIAL.to_string()),
        });
    }
    Journal::open(JobId(JOB), &d.world.state)
        .unwrap()
        .append_batch(&records)
        .unwrap();
    let report = d.world.scan(JOB).unwrap();

    // Something that is not a file sits there: the removal fails, and so
    // does the resume or discard, as before.
    std::fs::remove_file(&partial).unwrap();
    std::fs::create_dir(&partial).unwrap();
    assert!(block_on(prepare_resume(&LocalFs, &report, &d.world.state)).is_err());
    std::fs::remove_dir(&partial).unwrap();
    write_file(&partial, b"half");

    discard(&d.world, Backend::Local, &report);
    assert!(!partial.exists());
    assert!(d.at("decoy").join(PARTIAL).exists());
    assert_nothing_left_to_recover(&d.world);
}

/// Nothing is planned into an archive yet, so no such journal is written.
#[test]
fn copying_or_moving_into_an_archive_is_refused_at_planning() {
    let d = Decoys::new();
    let sources = [vp(&d.at("mine/file"))];
    for dest in [inside(&d.at("decoy/dir")), inside(Path::new("/"))] {
        let (options, cancel) = (PlanOptions::default(), CancelToken::new());
        let copy = block_on(plan_copy(&LocalFs, &sources, &dest, options, &cancel));
        let moved = block_on(plan_move(&LocalFs, &sources, &dest, options, &cancel));
        for planned in [copy, moved] {
            match planned {
                Err(PlannerError::Vfs(e)) => {
                    assert_eq!(e.kind(), ErrorKind::Fatal);
                    assert_eq!(e.path(), Some(&dest));
                    assert!(e.to_string().contains("not a local path"), "{e}");
                }
                other => panic!("planned: {other:?}"),
            }
        }
    }
}

/// A move across devices (copy, then remove the source) killed with both
/// copies under way, one of them into an archive. Resumed, the local one is
/// finished; the other is refused, and so its source is not removed.
#[test]
fn resuming_a_move_keeps_the_source_whose_copy_into_an_archive_is_refused() {
    let d = Decoys::new();
    let copy = |source: &str, dest: VPath| Step::CopyFile {
        source: vp(&d.at(source)),
        dest,
        size: std::fs::metadata(d.at(source)).unwrap().len(),
        conflict: Some(ConflictPolicy::Overwrite),
    };
    let remove = |source: &str, copy: u32| Step::Remove {
        target: vp(&d.at(source)),
        mode: RemoveMode::File,
        depends_on: Some(copy),
    };
    let steps = vec![
        copy("mine/file", inside(&d.at("decoy/file"))),
        copy("mine/other", vp(&d.at("mine/moved"))),
        remove("mine/file", 0),
        remove("mine/other", 1),
    ];
    // Killed during the copies; or later, the first having failed and its
    // removal somehow under way.
    for failed in [false, true] {
        write_file(&d.at("mine/other"), b"another of mine");
        let _ = std::fs::remove_file(d.at("mine/moved"));
        write_file(&d.at("mine").join(PARTIAL), b"half");
        let decoys = snapshot(&d.at("decoy"));
        let mut records = vec![JournalRecord::JobStarted {
            job_id: JobId(JOB),
            started_at: Timestamp::EPOCH,
            plan: Plan::new(steps.clone(), PlanOptions::default()),
            kind: JobKind::Move,
        }];
        for i in [0, 1] {
            records.push(JournalRecord::Intent {
                step_index: i,
                step: steps[i as usize].clone(),
                partial_name: Some(PARTIAL.to_string()),
            });
        }
        if failed {
            records.push(JournalRecord::Completion {
                step_index: 0,
                not_tried: false,
                outcome: StepOutcome::Failed(StepFailure {
                    step_index: 0,
                    path: None,
                    kind: ErrorKind::Fatal,
                    message: "not a local path; nothing was done".into(),
                }),
                made: None,
            });
            records.push(JournalRecord::Intent {
                step_index: 2,
                step: steps[2].clone(),
                partial_name: None,
            });
        }
        let _ = std::fs::remove_dir_all(&d.world.state);
        std::fs::create_dir(&d.world.state).unwrap();
        Journal::open(JobId(JOB), &d.world.state)
            .unwrap()
            .append_batch(&records)
            .unwrap();

        let report = d.world.scan(JOB).expect("the move was interrupted");
        let run = resume(&d.world, Backend::Local, &report).report.unwrap();
        assert_eq!(run.errors.len(), 1, "only the refused copy: {run:?}");
        assert_eq!(std::fs::read(d.at("mine/file")).unwrap(), b"mine");
        assert_eq!(
            std::fs::read(d.at("mine/moved")).unwrap(),
            b"another of mine"
        );
        assert!(!d.at("mine/other").exists(), "the other was moved");
        assert!(!d.at("mine").join(PARTIAL).exists());
        assert_eq!(snapshot(&d.at("decoy")), decoys);
        assert_nothing_left_to_recover(&d.world);
    }
}
