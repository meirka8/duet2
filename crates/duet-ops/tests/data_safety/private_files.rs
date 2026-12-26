// SPDX-License-Identifier: MIT
//! What only its owner may read is not readable by others while it is copied, nor
//! afterwards if the job is killed: a copy gets its mode after the last one is made.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use duet_ops::{
    CancelToken, ConflictPolicy, ExecutionControl, JobEvent, JobId, JobKind, JobReport, Journal,
    Plan, PlanOptions, Step, StepKind, execute, plan_copy, plan_move,
};
use duet_types::MetaPatch;
use duet_vfs::{FileSystem, LocalFs};

use crate::harness::{
    Backend, JOB, World, block_on, crash_at, pattern, resume, run_job, set_mtime, vp, write_file,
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

const LIST: &str = "system.posix_acl_access";
const FOR_NEW: &str = "system.posix_acl_default";

/// An access list as the kernel takes it, with rights for the owner, user 1, the
/// group, the mask and others.
fn list([owner, user, group, mask, others]: [u16; 5]) -> Vec<u8> {
    let nobody = u32::MAX;
    let mut raw = 2u32.to_le_bytes().to_vec();
    for (tag, rights, id) in [
        (0x01u16, owner, nobody),
        (0x02, user, 1),
        (0x04, group, nobody),
        (0x10, mask, nobody),
        (0x20, others, nobody),
    ] {
        raw.extend(tag.to_le_bytes());
        raw.extend(rights.to_le_bytes());
        raw.extend(id.to_le_bytes());
    }
    raw
}

/// `false`, and a word about it, where access lists cannot be stored.
fn set_list(path: &Path, name: &str, raw: Vec<u8>) -> bool {
    let mut patch = MetaPatch::default();
    patch.set_xattrs.insert(name.to_string(), raw.clone());
    block_on(LocalFs.set_meta(&vp(path), &patch)).unwrap();
    let now = block_on(LocalFs.stat(&vp(path), false)).unwrap();
    let is_there = match name {
        LIST => now.acl == Some(raw),
        _ => now.xattrs.is_some_and(|all| all.contains_key(name)),
    };
    let needed = std::env::var_os("DUET_REQUIRE_XATTRS").is_some_and(|v| v == "1");
    assert!(is_there || !needed, "no access lists here");
    if !is_there {
        eprintln!("skipping: no access lists in {}", path.display());
    }
    is_there
}

fn planned(kind: JobKind, from: &[&Path], to: &Path, options: PlanOptions) -> Plan {
    let from: Vec<_> = from.iter().map(|p| vp(p)).collect();
    let cancel = CancelToken::new();
    block_on(async {
        match kind {
            JobKind::Move => plan_move(&LocalFs, &from, &vp(to), options, &cancel).await,
            _ => plan_copy(&LocalFs, &from, &vp(to), options, &cancel).await,
        }
    })
    .unwrap()
}

/// Whoever may not look into a folder may not look into the copy, whenever the job is
/// killed: the files in it can be open to all.
#[test]
fn data_safety_a_private_folder_is_private_from_the_start() {
    let modes = [
        (0o750, false, 0o700),
        (0o705, false, 0o700),
        (0o500, false, 0o700),
        (0o755, false, 0o755),
        (0o555, false, 0o755),
        (0o755, true, 0o700),
    ];
    for kind in [JobKind::Copy, JobKind::Move] {
        for (mode, has_list, may) in modes {
            // (One that cannot be emptied is not moved.)
            if kind == JobKind::Move && mode & 0o200 == 0 {
                continue;
            }
            let points = [
                "copy.before_publish",
                "the mode",
                "vfs.set_meta.phase_done@1",
            ];
            for point in points {
                let what = format!("{kind:?} {mode:o} {has_list} {point}");
                let world = World::with_second_device();
                let (d, to) = (world.root.join("d"), world.far().join("to"));
                write_file(&d.join("sub/in"), b"open to all");
                std::fs::create_dir(&to).unwrap();
                for d in [d.join("sub"), d.clone()] {
                    if has_list && !set_list(&d, LIST, list([7, 0, 5, 5, 5])) {
                        return;
                    }
                    set_mode(&d, mode);
                }
                let plan = planned(kind, &[&d], &to, PlanOptions::default());
                let at = match point {
                    "the mode" => at_step("step.before_effect", &plan, StepKind::SetMeta),
                    point => point.to_string(),
                };
                let scenario = Scenario::planned(kind, plan);
                crash_at(&world, &scenario.spec(&world, Backend::Local), &at);
                let both = [to.join("d"), to.join("d/sub")];
                for made in &both {
                    assert_eq!(mode_of(made) & !may, 0, "{what}");
                    assert_eq!(mode_of(made) & 0o700, 0o700, "{what}");
                }
                resume(&world, Backend::Local, &world.scan(JOB).unwrap());
                for made in &both {
                    assert_eq!(mode_of(made), mode, "{what}");
                    set_mode(made, 0o755);
                }
                for source in [d.clone(), d.join("sub")] {
                    if source.exists() {
                        set_mode(&source, 0o755);
                    }
                }
            }
        }
    }
}

/// A list that keeps out somebody whom the mode lets in, and one the copy got from
/// its folder that lets in somebody whom the source does not.
#[test]
fn data_safety_an_access_list_is_never_wider_than_the_sources() {
    for backend in [Backend::Local, Backend::Buffered] {
        for point in [
            "copy.before_publish",
            "the mode",
            "vfs.set_meta.phase_done@1",
        ] {
            let what = format!("{backend:?} {point}");
            let world = World::new();
            let (a, b) = (world.root.join("a"), world.root.join("b"));
            let to = world.root.join("to");
            write_file(&a, &pattern(1, 3000));
            write_file(&b, &pattern(2, 3000));
            set_mode(&a, 0o644);
            set_mode(&b, 0o640);
            std::fs::create_dir(&to).unwrap();
            if !set_list(&a, LIST, list([6, 0, 4, 4, 4]))
                || !set_list(&to, FOR_NEW, list([7, 5, 5, 5, 0]))
            {
                return;
            }
            let plan = planned(JobKind::Copy, &[&a, &b], &to, PlanOptions::default());
            let at = match point {
                "the mode" => at_step("step.before_effect", &plan, StepKind::SetMeta),
                point => point.to_string(),
            };
            let scenario = Scenario::planned(JobKind::Copy, plan);
            crash_at(&world, &scenario.spec(&world, backend), &at);
            // (With a list, those are the mask: nobody it names has more.)
            for (name, mode) in copies(&to) {
                assert_eq!(mode & 0o077, 0, "{what} {name}");
            }
            resume(&world, backend, &world.scan(JOB).unwrap());
            for (source, mode) in [(&a, 0o644), (&b, 0o640)] {
                let copy = to.join(source.file_name().unwrap());
                let of = |p: &Path| block_on(LocalFs.stat(&vp(p), false)).unwrap().acl;
                assert_eq!(of(&copy), of(source), "{what}");
                assert_eq!(mode_of(&copy), mode, "{what}");
            }
        }
    }
}

/// Runs `plan` in this process and cancels it at the first event that `when` says
/// (or as a conflict does).
fn run_and_cancel(
    world: &World,
    kind: JobKind,
    plan: Plan,
    when: impl Fn(&JobEvent) -> bool + Send + 'static,
) -> JobReport {
    let job = JobId(JOB);
    let journal = Journal::create(job, &world.state).unwrap();
    let control = ExecutionControl::new();
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let cancel = control.clone();
        let watching = tokio::spawn(async move {
            while let Some(event) = seen.recv().await {
                if when(&event) {
                    cancel.cancel();
                }
            }
        });
        let report = execute(
            Backend::Local.fs(),
            job,
            kind,
            plan,
            journal,
            1,
            events,
            control.clone(),
            None,
        )
        .await;
        watching.await.unwrap();
        assert_eq!(control.state(), duet_ops::ControlState::Cancelled);
        report
    })
}

/// What a cancelled job finished is as open as its source, and what was there before
/// is left as it was.
#[test]
fn data_safety_a_cancelled_job_leaves_no_finished_copy_closed() {
    for kind in [JobKind::Copy, JobKind::Move] {
        let world = World::with_second_device();
        let from = |name: &str| world.root.join(name);
        let to = world.far().join("to");
        for (name, mode) in [("a", 0o640), ("b", 0o755), ("c", 0o664), ("e/in", 0o640)] {
            write_file(&from(name), &pattern(1, 3000));
            set_mtime(&from(name), 1_600_000_000);
            set_mode(&from(name), mode);
        }
        write_file(&from("d/in"), b"new");
        // The job ends here.
        write_file(&to.join("d/in"), b"old");
        set_mode(&from("d"), 0o775);
        set_mode(&to.join("d"), 0o700);
        set_mode(&from("e"), 0o2750);
        let all = ["a", "b", "c", "e", "d"].map(from);
        let options = PlanOptions {
            default_conflict: ConflictPolicy::Abort,
            ..PlanOptions::default()
        };
        let plan = planned(kind, &all.each_ref().map(|p| &**p), &to, options);
        let report = run_and_cancel(&world, kind, plan, |_| false);
        assert!(report.errors.is_empty(), "{kind:?}: {:?}", report.errors);
        let now = ["a", "b", "c", "e", "d"].map(|name| mode_of(&to.join(name)));
        assert_eq!(
            now,
            [0o640, 0o755, 0o664, 0o750, 0o700],
            "{kind:?}: {now:?}"
        );
        // (It was copied along with the one that ended the job, and may not be there.)
        for (name, mode) in copies(&to.join("e")) {
            assert_eq!((&*name, mode), ("in", 0o640), "{kind:?}");
        }
        assert_eq!(std::fs::read(to.join("d/in")).unwrap(), b"old");
        // Nothing of that is left open (a copy that was under way can be).
        if let Some(left) = world.scan(JOB) {
            for step in left.incomplete_steps {
                let step = &left.plan.steps[step as usize];
                assert_eq!(step.kind(), StepKind::CopyFile, "{kind:?}");
            }
        }
    }
}

/// A move that is cancelled while it removes the sources: nobody else knows their
/// times any more.
#[test]
fn data_safety_what_a_cancelled_move_removed_has_its_times() {
    let world = World::with_second_device();
    let to = world.far().join("to");
    std::fs::create_dir(&to).unwrap();
    let all: Vec<_> = (0..60)
        .map(|i| world.root.join(format!("{i:02}")))
        .collect();
    for file in &all {
        write_file(file, b"some");
        set_mtime(file, 1_600_000_000);
        set_mode(file, 0o644);
    }
    let from: Vec<&Path> = all.iter().map(|p| &**p).collect();
    let plan = planned(JobKind::Move, &from, &to, PlanOptions::default());
    let removal = plan.steps.iter().position(|s| s.kind() == StepKind::Remove);
    let removal = removal.unwrap() as u32;
    run_and_cancel(
        &world,
        JobKind::Move,
        plan,
        move |event| matches!(event, JobEvent::StepCompleted { step_index, .. } if *step_index == removal),
    );
    let mut removed = 0;
    for source in all.iter().filter(|source| !source.exists()) {
        removed += 1;
        let copy = std::fs::metadata(to.join(source.file_name().unwrap())).unwrap();
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        assert_eq!(copy.modified().unwrap(), time, "{}", source.display());
    }
    assert!(removed > 0);
}

/// Rights of a group the copy cannot be given to are given to nobody, and the report
/// names the copy. (Only root gives files to root's group.)
#[test]
fn data_safety_a_copy_whose_group_is_refused_is_closed_and_reported() {
    let world = World::new();
    let (to, names) = (world.root.join("to"), ["open", "team", "written"]);
    std::fs::create_dir(&to).unwrap();
    for (name, mode) in names.into_iter().zip([0o644, 0o640, 0o664]) {
        write_file(&world.root.join(name), b"some");
        set_mode(&world.root.join(name), mode);
    }
    let from = names.map(|name| world.root.join(name));
    let from = from.each_ref().map(|p| &**p);
    let mut plan = planned(JobKind::Copy, &from, &to, PlanOptions::default());
    for step in &mut plan.steps {
        if let Step::SetMeta { patch, .. } = step {
            patch.gid = Some(0);
        }
    }
    let report = run_job(
        Backend::Local.fs(),
        &world.state,
        JOB,
        JobKind::Copy,
        plan,
        2,
    );
    if std::os::unix::fs::MetadataExt::gid(&std::fs::metadata(to.join("open")).unwrap()) == 0 {
        eprintln!("skipping: this user may give files to root's group");
        return;
    }
    let modes = names.map(|name| mode_of(&to.join(name)));
    assert_eq!(modes, [0o644, 0o600, 0o644], "{modes:?}");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let [entry] = &report.skipped[..] else {
        panic!("{:?}", report.skipped);
    };
    assert_eq!(entry.path, vp(&to.join("team")));
    assert!(entry.reason.contains("group (number 0) could not be kept"));
}
