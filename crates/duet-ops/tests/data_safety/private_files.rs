// SPDX-License-Identifier: MIT
//! What only its owner may read is not readable by others while it is copied, nor
//! afterwards if the job is killed: a copy gets its mode after the last one is made.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use duet_ops::{CancelToken, JobKind, Plan, PlanOptions, Step, StepKind, plan_copy, plan_move};
use duet_vfs::LocalFs;

use crate::harness::{
    Backend, JOB, World, block_on, crash_at, pattern, resume, set_mtime, vp, write_file,
};
use crate::scenarios::Scenario;

/// The modes of the sources, and which bits a copy may have before it has its own:
/// it is not in the right group either until then.
const MODES: [(u32, u32); 8] = [
    (0o600, 0o600),
    (0o640, 0o600),
    (0o660, 0o600),
    (0o604, 0o600),
    (0o400, 0o600),
    (0o755, 0o644),
    (0o666, 0o644),
    (0o644, 0o644),
];

fn mode_of(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn at_step(point: &str, plan: &Plan, kind: StepKind) -> String {
    let step = plan.steps.iter().position(|step| step.kind() == kind);
    format!("{point}@{}", step.unwrap())
}

/// The names and modes of what was copied, or is being copied, into `to`.
fn copies(to: &Path) -> Vec<(String, u32)> {
    let entries = std::fs::read_dir(to).into_iter().flatten().flatten();
    let mut all: Vec<_> = entries
        .map(|e| (e.file_name().into_string().unwrap(), mode_of(&e.path())))
        .collect();
    all.sort();
    all
}

#[test]
fn data_safety_a_private_file_is_private_from_the_first_byte() {
    for kind in [JobKind::Copy, JobKind::Move] {
        for backend in [Backend::Local, Backend::Buffered] {
            for (mode, may) in MODES {
                for point in ["copy.mid_write", "copy.before_publish", "the mode"] {
                    let what = format!("{kind:?} {backend:?} {mode:o} {point}");
                    // (Of two of the pieces that the kernel copies at once.)
                    let size = match (point, backend) {
                        ("copy.mid_write", Backend::Local) if mode != 0o640 => continue,
                        ("copy.mid_write", Backend::Local) => 70 << 20,
                        ("copy.mid_write", _) => 9 << 20,
                        _ => 3000,
                    };
                    let world = World::with_second_device();
                    let source = world.root.join("a");
                    write_file(&source, &pattern(1, size));
                    set_mtime(&source, 1_600_000_000);
                    set_mode(&source, mode);
                    let to = world.far().join("to");
                    std::fs::create_dir(&to).unwrap();
                    let (from, dest, options) = ([vp(&source)], vp(&to), PlanOptions::default());
                    let cancel = CancelToken::new();
                    let plan = block_on(async {
                        match kind {
                            JobKind::Move => {
                                plan_move(&LocalFs, &from, &dest, options, &cancel).await
                            }
                            _ => plan_copy(&LocalFs, &from, &dest, options, &cancel).await,
                        }
                    })
                    .unwrap();
                    let at = match point {
                        "the mode" => at_step("step.before_effect", &plan, StepKind::SetMeta),
                        point => point.to_string(),
                    };
                    let scenario = Scenario::planned(kind, plan);
                    crash_at(&world, &scenario.spec(&world, backend), &at);

                    let there = copies(&to);
                    assert_eq!(there.len(), 1, "{what}: {there:?}");
                    assert_eq!(there[0].1 & !may, 0, "{what}: {there:?}");
                    // (Not that it is made private for nothing.)
                    assert!(may == 0o600 || there[0].1 & 0o044 != 0, "{what}: {there:?}");

                    let report = world.scan(JOB).unwrap();
                    resume(&world, backend, &report);
                    assert_eq!(copies(&to), [("a".to_string(), mode)], "{what}");
                }
            }
        }
    }
}

/// A second name of a file that is another file by now is copied, by a step that
/// was to make a link.
#[test]
fn data_safety_a_private_file_copied_in_place_of_a_link_is_private_too() {
    for backend in [Backend::Local, Backend::Buffered] {
        let world = World::new();
        let (a, b, to) = (
            world.root.join("a"),
            world.root.join("b"),
            world.root.join("to"),
        );
        write_file(&a, &pattern(1, 3000));
        std::fs::hard_link(&a, &b).unwrap();
        std::fs::create_dir(&to).unwrap();
        let (from, dest, options) = ([vp(&a), vp(&b)], vp(&to), PlanOptions::default());
        let cancel = CancelToken::new();
        let plan = plan_copy(&LocalFs, &from, &dest, options, &cancel);
        let plan = block_on(plan).unwrap();
        assert!(matches!(&plan.steps[1], Step::Link { .. }), "{plan:?}");
        std::fs::remove_file(&b).unwrap();
        write_file(&b, &pattern(2, 3000));
        set_mode(&b, 0o600);

        let at = at_step("copy.before_publish", &plan, StepKind::Link);
        let scenario = Scenario::planned(JobKind::Copy, plan);
        crash_at(&world, &scenario.spec(&world, backend), &at);
        let there = copies(&to);
        let other: Vec<_> = there.iter().filter(|(name, _)| name != "a").collect();
        assert!(matches!(other[..], [(_, 0o600)]), "{backend:?}: {there:?}");
    }
}
