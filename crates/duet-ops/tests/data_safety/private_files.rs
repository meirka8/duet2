// SPDX-License-Identifier: MIT
//! What only its owner may read is not readable by others while it is copied, nor
//! afterwards if the job is killed: a copy gets its mode after the last one is made.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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
use crate::unmount::{Device, DeviceFs, MOUNT_MARKER, run_controlled};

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
            "vfs.set_meta.list_set",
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
    assert_eq!(
        noted(&report),
        [(
            to.join("team"),
            "Copied, but it could not be given to its group (number 0). Only you can open the \
             copy."
        )]
    );
}

/// What the report says of copies that let in fewer people than their source, which
/// are neither skipped nor failed: a re-run has nothing to do.
fn noted(report: &JobReport) -> Vec<(PathBuf, &str)> {
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    let noted = report.noted.iter();
    noted
        .map(|e| (PathBuf::from(e.path.inner().as_str()), &*e.reason))
        .collect()
}

/// In a container most groups have no number of their own, and the kernel says
/// `EINVAL`, not `EPERM`, to giving a file to one (as an NFSv4 server can): refused
/// all the same.
#[test]
fn data_safety_a_group_nobody_knows_here_is_refused() {
    crate::enospc::in_namespace("a_group_nobody_knows_here_is_refused");
}

pub fn unknown_group(drive: &Path) {
    let (from, to) = (drive.join("from"), drive.join("to"));
    std::fs::create_dir(&to).unwrap();
    write_file(&from.join("in"), b"some");
    // (User 1 is nobody here either.)
    let list = list([6, 4, 0, 4, 0]);
    let error = std::process::Command::new("chgrp")
        .arg("998")
        .arg(from.join("in"))
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&error.stderr).into_owned();
    assert!(error.contains("Invalid argument"), "{error}");
    set_mtime(&from.join("in"), 1_600_000_000);
    set_mode(&from.join("in"), 0o640);
    set_mode(&from, 0o750);
    let state = drive.join("state");
    std::fs::create_dir(&state).unwrap();
    for (job, has_list) in [(JOB, false), (JOB + 1, true)] {
        let to = to.join(job.to_string());
        std::fs::create_dir(&to).unwrap();
        let mut plan = planned(JobKind::Copy, &[&from], &to, PlanOptions::default());
        for step in &mut plan.steps {
            if let Step::SetMeta { patch, .. } = step {
                patch.gid = Some(998);
                if has_list {
                    patch.set_xattrs.insert(LIST.into(), list.clone());
                    patch.remove_xattrs.clear();
                }
            }
        }
        let report = run_job(Backend::Local.fs(), &state, job, JobKind::Copy, plan, 2);
        let copy = to.join("from/in");
        let modes = [mode_of(&to.join("from")), mode_of(&copy)];
        assert_eq!(modes, [0o700, 0o600], "{has_list}");
        let time = std::fs::metadata(&copy).unwrap().modified().unwrap();
        let expected = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        assert_eq!(time, expected, "{has_list}");
        let noted = noted(&report);
        assert_eq!(noted.len(), 2, "{noted:?}");
        let what = match has_list {
            true => "its access list could not be kept",
            false => "its group (number 998)",
        };
        for (_, reason) in noted {
            assert!(reason.contains(what), "{reason}");
            assert!(reason.ends_with("Only you can open the copy."), "{reason}");
        }
    }
}

/// `count` files that others than their owner may read, and a plan to copy them.
fn shared_files(
    fs: &DeviceFs,
    world: &World,
    kind: JobKind,
    from: &Path,
    count: usize,
) -> (Vec<String>, Plan) {
    let to = world.root.join("to");
    std::fs::create_dir(&to).unwrap();
    let names: Vec<_> = (0..count).map(|i| format!("{i:03}")).collect();
    for name in &names {
        write_file(&from.join(name), &pattern(1, 300));
        set_mode(&from.join(name), 0o640);
    }
    let all: Vec<_> = names.iter().map(|name| vp(&from.join(name))).collect();
    let (options, token) = (PlanOptions::default(), CancelToken::new());
    let plan = match kind {
        JobKind::Move => block_on(plan_move(fs, &all, &vp(&to), options, &token)),
        _ => block_on(plan_copy(fs, &all, &vp(&to), options, &token)),
    };
    (names, plan.unwrap())
}

/// The drive with the sources goes away: what is copied by then is there, and stays
/// closed to nobody who is to have it.
#[test]
fn data_safety_copies_whose_source_is_gone_are_not_left_closed() {
    for (kind, is_cancelled) in [
        (JobKind::Copy, false),
        (JobKind::Copy, true),
        (JobKind::Move, false),
        (JobKind::Move, true),
    ] {
        let what = format!("{kind:?} {is_cancelled}");
        let world = World::new();
        let from = world.root.join(MOUNT_MARKER);
        let fs = Arc::new(DeviceFs::new(Device::UnmountAfterPublishes(5)));
        let (names, plan) = shared_files(&fs, &world, kind, &from, 20);
        let control = ExecutionControl::new();
        let mut copied = 0;
        let cancel = control.clone();
        let report = run_controlled(fs, &world, kind, plan, control, move |event| {
            if matches!(event, JobEvent::StepCompleted { .. }) {
                copied += 1;
                if copied == 5 && is_cancelled {
                    cancel.cancel();
                }
            }
        });
        let there = copies(&world.root.join("to"));
        let there: Vec<_> = there.iter().filter(|f| !f.0.starts_with('.')).collect();
        assert!(there.len() >= 5, "{what}: {there:?}");
        // (One that was under way when the job was cancelled can be there already, and
        // is offered for a resume.)
        let left = world.scan(JOB);
        let is_left = |name: &str| {
            let left = left.iter();
            let mut steps = left.flat_map(|l| {
                l.incomplete_steps
                    .iter()
                    .map(|&i| &l.plan.steps[i as usize])
            });
            is_cancelled && steps.any(|step| {
                matches!(step, Step::CopyFile { dest, .. } if dest.inner().file_name() == Some(name))
            })
        };
        for (name, mode) in there {
            assert!(*mode == 0o640 || is_left(name), "{what}: {name} {mode:o}");
        }
        for name in &names {
            assert!(from.join(name).exists(), "{what}: {name}");
        }
        assert!(is_cancelled || !report.errors.is_empty(), "{what}");
    }
}

/// Setting the modes of a cancelled job ends when it is cancelled again, and after a
/// while, though a call does not return. What is left closed is in the report, a
/// re-run opens it, and the job is over: it is not offered again.
#[test]
fn data_safety_what_a_cancelled_job_still_does_has_an_end() {
    for is_cancelled_again in [true, false] {
        let world = World::new();
        let from = world.root.join("from");
        let mut fs = DeviceFs::new(Device::Mounted);
        let (names, plan) = shared_files(&fs, &world, JobKind::Copy, &from, 100);
        let control = ExecutionControl::new();
        let (cancel, calls) = (control.clone(), AtomicUsize::new(0));
        // (Before what lets the call return: a runtime that goes waits for it.)
        let runtime = crate::harness::build_runtime();
        let (answers, answer) = std::sync::mpsc::channel::<()>();
        let answer = std::sync::Mutex::new(answer);
        let at_call = move |op: &str, _: &Path| {
            match calls.fetch_add(usize::from(op == "set_meta"), Ordering::SeqCst) {
                _ if op != "set_meta" => {}
                // When all is copied.
                0 => cancel.cancel(),
                // One that is set after that.
                3 => {
                    if is_cancelled_again {
                        cancel.cancel();
                    }
                    let _ = answer.lock().unwrap().recv();
                }
                _ => {}
            }
            None
        };
        fs.at_call = Some(Arc::new(at_call));
        let journal = Journal::open(JobId(JOB), &world.state).unwrap();
        let (events, _seen) = tokio::sync::mpsc::unbounded_channel();
        let (id, kind, all) = (JobId(JOB), JobKind::Copy, plan.clone());
        let job = execute(
            Arc::new(fs),
            id,
            kind,
            all,
            journal,
            1,
            events,
            control,
            None,
        );
        let report = runtime.block_on(job);
        let to = world.root.join("to");
        let closed = names.iter().filter(|n| mode_of(&to.join(n)) != 0o640);
        let closed: Vec<_> = closed.collect();
        assert!((1..=97).contains(&closed.len()), "{}", closed.len());
        for name in &closed {
            assert_eq!(mode_of(&to.join(name)), 0o600, "{name}");
        }
        let why = match is_cancelled_again {
            true => "the job was cancelled while it set the permissions",
            false => "setting the permissions took over 5 s",
        };
        for error in &report.errors {
            assert!(error.message.contains(why), "{}", error.message);
        }
        // (One that was under way can be done, but is not known to be.)
        let is_named = |name: &str| {
            let at = vp(&to.join(name));
            report.errors.iter().any(|e| e.path.as_ref() == Some(&at))
        };
        assert!(closed.iter().all(|name| is_named(name)), "{report:?}");
        assert!(world.scan(JOB).is_none_or(|left| !left.needs_attention()));
        drop(answers);
        drop(runtime);
        let again = duet_ops::plan_from_report(&plan, &report);
        let again = run_job(Backend::Local.fs(), &world.state, JOB + 1, kind, again, 2);
        assert!(again.errors.is_empty(), "{:?}", again.errors);
        for name in &names {
            assert_eq!(mode_of(&to.join(name)), 0o640, "{name}");
        }
    }
}

/// A folder that files are added to is the user's: its mode, access list and time stay
/// as they are, also if the job is killed and resumed.
#[test]
fn data_safety_a_folder_that_was_there_keeps_its_mode_and_list() {
    for kind in [JobKind::Copy, JobKind::Move] {
        for point in ["", "copy.before_publish", "the mode"] {
            let what = format!("{kind:?} {point}");
            let world = World::with_second_device();
            let (d, to) = (world.root.join("d"), world.far().join("to"));
            write_file(&d.join("sub/in"), b"some");
            write_file(&d.join("new/in"), b"some");
            for folder in [d.join("sub"), d.join("new"), d.clone()] {
                set_mode(&folder, 0o755);
            }
            set_mode(&d.join("sub/in"), 0o640);
            let there = [to.join("d/sub"), to.join("d")];
            std::fs::create_dir_all(&there[0]).unwrap();
            for folder in &there {
                set_mode(folder, 0o750);
                if !set_list(folder, LIST, list([7, 5, 0, 5, 0])) {
                    return;
                }
            }
            let of = |p: &Path| block_on(LocalFs.stat(&vp(p), false)).unwrap().acl;
            let plan = planned(kind, &[&d], &to, PlanOptions::default());
            let at = match point {
                "the mode" => {
                    let file = vp(&to.join("d/sub/in"));
                    let of_file = |step: &Step| matches!(step, Step::SetMeta { target, .. } if *target == file);
                    let step = plan.steps.iter().position(of_file).unwrap();
                    format!("step.before_effect@{step}")
                }
                point => point.to_string(),
            };
            let scenario = Scenario::planned(kind, plan.clone());
            match point {
                "" => {
                    let fs = Backend::Local.fs();
                    let report = run_job(fs, &world.state, JOB, kind, plan, 2);
                    assert!(report.errors.is_empty(), "{what}: {:?}", report.errors);
                }
                _ => {
                    crash_at(&world, &scenario.spec(&world, Backend::Local), &at);
                    resume(&world, Backend::Local, &world.scan(JOB).unwrap());
                }
            }
            for folder in &there {
                assert_eq!(mode_of(folder), 0o750, "{what}");
                assert_eq!(of(folder), Some(list([7, 5, 0, 5, 0])), "{what}");
            }
            // What is new there is as its source.
            assert_eq!(mode_of(&to.join("d/new")), 0o755, "{what}");
            assert_eq!(mode_of(&to.join("d/sub/in")), 0o640, "{what}");
        }
    }
}

/// A cancelled copy of a folder that may not be written to can be made again into it.
#[test]
fn data_safety_a_cancelled_copy_of_a_read_only_folder_can_be_repeated() {
    let world = World::new();
    let (d, to) = (world.root.join("d"), world.root.join("to"));
    for name in ["a", "b"] {
        write_file(&d.join(name), b"some");
    }
    set_mode(&d, 0o550);
    std::fs::create_dir(&to).unwrap();
    let copy = || planned(JobKind::Copy, &[&d], &to, PlanOptions::default());
    let is_first_folder =
        |event: &JobEvent| matches!(event, JobEvent::StepCompleted { step_index: 0, .. });
    run_and_cancel(&world, JobKind::Copy, copy(), is_first_folder);
    if to.join("d").exists() {
        assert_eq!(mode_of(&to.join("d")) & 0o200, 0o200);
    }
    let report = run_job(
        Backend::Local.fs(),
        &world.state,
        JOB + 1,
        JobKind::Copy,
        copy(),
        2,
    );
    set_mode(&d, 0o750);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(to.join("d/a").exists() && to.join("d/b").exists());
}

/// Where it is not known whether the source has an access list the copy is its
/// owner's, and the report says so.
#[test]
fn data_safety_a_copy_is_closed_if_the_list_cannot_be_read() {
    let world = World::new();
    let (from, to) = (world.root.join("a"), world.root.join("to"));
    write_file(&from, b"some");
    set_mode(&from, 0o644);
    std::fs::create_dir(&to).unwrap();
    let mut plan = planned(JobKind::Copy, &[&from], &to, PlanOptions::default());
    for step in &mut plan.steps {
        if let Step::SetMeta { patch, .. } = step {
            patch.set_xattrs.insert(LIST.into(), Vec::new());
            patch.remove_xattrs.clear();
        }
    }
    let fs = Backend::Local.fs();
    let report = run_job(fs, &world.state, JOB, JobKind::Copy, plan, 2);
    assert_eq!(mode_of(&to.join("a")), 0o600);
    assert_eq!(
        noted(&report),
        [(
            to.join("a"),
            "Copied, but its access list could not be kept. Only you can open the copy."
        )]
    );
}
