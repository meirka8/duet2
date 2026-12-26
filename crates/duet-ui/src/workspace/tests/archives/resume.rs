// SPDX-License-Identifier: MIT
//! Interrupted copies out of archives in the list at the start (T-6.1.10): gone
//! on with, given up, or discarded.

use duet_ops::{CancelToken, Interrupted, NotTaken, Plan, PlanOptions, Step, plan_copy};
use duet_types::MountId;

use super::password::{give, is_asked, refused, sevenz, wait_asked, weak_zip};
use super::while_planning::{jobs, let_go};
use super::*;
use crate::archives::{Destination, ToUnlock, container_path};
use crate::dialog_job::planning_gate;

const JOB: JobId = JobId(7);
const PARTIAL: &str = ".duet-partial-7-a.txt";

/// The archive and where its files were being copied to when Duet was killed.
struct Killed {
    _dir: tempfile::TempDir,
    archive: PathBuf,
    into: PathBuf,
}

impl Killed {
    /// `a.txt` had been begun, and nothing else.
    fn with(name: &str, bytes: Vec<u8>) -> Self {
        let (dir, root) = folder(&[(name, bytes)]);
        let into = root.join("into");
        std::fs::create_dir(&into).unwrap();
        std::fs::write(into.join(PARTIAL), "half").unwrap();
        Killed {
            _dir: dir,
            archive: root.join(name),
            into,
        }
    }

    /// The plan of all that is in the archive, made as the last run made it, with
    /// these passwords.
    fn plan(&self, scheme: &str, passwords: &[&str]) -> Plan {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let limits = duet_archive::ArchiveLimits::DEFAULT;
        let config = duet_vfs::MountTableConfig {
            spill_root: None,
            ..duet_vfs::MountTableConfig::default()
        };
        let archives = Archives::new(config, limits, runtime.handle().clone());
        let file = container_path(&self.archive).unwrap();
        let mount = MountId::Nested {
            scheme: duet_types::Scheme::new(scheme).unwrap(),
            parent: Arc::new(file.clone()),
        };
        runtime.block_on(async {
            for password in passwords {
                let to = ToUnlock::Open(Destination::Container(file.clone()));
                let typed = duet_vfs::mount::Secret::from_slice(password.as_bytes());
                let ticket = crate::archives::OpenTicket::default();
                let opened = archives.unlock(&to, &mount, typed, &ticket);
                drop(opened.await.unwrap());
            }
            let ticket = crate::archives::OpenTicket::default();
            let pinned = archives.pin(&mount, &ticket).await.unwrap();
            let root = crate::archives::root_of(mount.clone());
            let lease = &pinned.pins()[0];
            let entries = crate::archives::list(lease, &root).await.unwrap();
            let sources = entries.iter().map(|e| root.join(&e.name).unwrap());
            let sources: Vec<VPath> = sources.collect();
            let into = crate::file_table::local_vpath(&self.into).unwrap();
            let (options, cancel) = (PlanOptions::default(), CancelToken::new());
            let plan = plan_copy(&pinned, &sources, &into, options, &cancel).await;
            let stamps = pinned.pins().iter().filter_map(|pin| pin.container());
            plan.unwrap().with_containers(stamps)
        })
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.into.join(name)).ok()
    }
}

/// Duet starts with that job in the list.
fn started(
    cx: &mut TestAppContext,
    killed: &Killed,
    plan: Plan,
    f: impl FnOnce(Entity<Workspace>, &mut VisualTestContext, Entity<RecoveryDialogState>),
) {
    assert_eq!(plan.password_protected(), 0, "all of it was to be copied");
    let begun = plan.steps.iter().position(|step| {
        matches!(step, Step::CopyFile { dest, .. } if dest.inner().file_name() == Some("a.txt"))
    });
    assert!(killed.read(PARTIAL).is_some());
    with_configured_workspace_and_recovery_seed(
        cx,
        move |state_dir| {
            let begun = begun.unwrap() as u32;
            write_dangling_journal(state_dir, JOB, JobKind::Copy, &plan, begun, Some(PARTIAL));
        },
        |workspace, vcx, _| {
            let list = recovery_dialog_state(&workspace, vcx);
            workspace.update_in(vcx, |ws, window, cx| ws.focus_at_start(window, cx));
            questions_take_keys(vcx);
            f(workspace, vcx, list);
        },
    );
}

fn is_listed(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> bool {
    workspace.read_with(vcx, |ws, _| ws.recovery_dialog.is_some())
}

/// Until nothing is being prepared any more; the job is still in the list, and
/// nobody has it.
#[track_caller]
fn stays(vcx: &mut VisualTestContext, list: &Entity<RecoveryDialogState>) {
    wait_until(vcx, |vcx| list.read_with(vcx, |list, _| !list.busy()));
    list.read_with(vcx, |list, _| assert_eq!(list.reports().len(), 1));
    is_given_back(vcx);
}

#[track_caller]
fn is_given_back(vcx: &mut VisualTestContext) {
    let state_dir = duet_config::paths::duet_state_dir().unwrap();
    wait_until_no_draw(vcx, |_| match Interrupted::take(JOB, &state_dir) {
        Ok(_) => true,
        Err(NotTaken::InUse) => false,
        Err(e) => panic!("{e}"),
    });
}

/// Until the job has gone on and is over, and its first record is closed.
#[track_caller]
fn finished(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) {
    let queue = workspace.read_with(vcx, |ws, _| ws.queue.clone());
    wait_until(vcx, |vcx| {
        !is_listed(workspace, vcx) && !queue.snapshot().is_empty()
    });
    wait_until_no_draw(vcx, |_| {
        let ended = |job: &duet_ops::Job| matches!(job.state, JobState::Terminal { .. });
        queue.snapshot().iter().all(ended)
    });
    let JobState::Terminal { report, .. } = &queue.snapshot()[0].state else {
        unreachable!();
    };
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(is_closed());
    wait_all_closed(workspace, vcx);
}

fn is_closed() -> bool {
    let state_dir = duet_config::paths::duet_state_dir().unwrap();
    matches!(Interrupted::take(JOB, &state_dir), Err(NotTaken::Closed))
}

fn said(workspace: &Entity<Workspace>, vcx: &mut VisualTestContext) -> String {
    fast_keys::told(workspace, vcx).join("\n")
}

#[track_caller]
fn wait_locked(vcx: &mut VisualTestContext, list: &Entity<RecoveryDialogState>) -> String {
    wait_until(vcx, |vcx| {
        list.read_with(vcx, |list, _| list.says().is_some())
    });
    list.read_with(vcx, |list, _| list.says().unwrap())
}

#[gpui::test]
fn enter_goes_on_with_a_copy_out_of_an_archive(cx: &mut TestAppContext) {
    let killed = Killed::with("a.zip", zip(&[("a.txt", b"one"), ("d/b.txt", b"two")]));
    let plan = killed.plan("zip", &[]);
    started(cx, &killed, plan, |workspace, vcx, _| {
        vcx.simulate_keystrokes("enter");
        finished(&workspace, vcx);
        assert_eq!(killed.read("a.txt").as_deref(), Some("one"));
        assert_eq!(killed.read("d/b.txt").as_deref(), Some("two"));
        assert_eq!(killed.read(PARTIAL), None);
        assert_eq!(said(&workspace, vcx), "");
    });
}

/// Another archive has its name, or none: that is said, and nothing is touched.
/// The job goes on once the right one is back.
#[gpui::test]
fn a_copy_goes_on_only_out_of_the_same_archive(cx: &mut TestAppContext) {
    let killed = Killed::with("a.zip", zip(&[("a.txt", b"one")]));
    let plan = killed.plan("zip", &[]);
    started(cx, &killed, plan, |workspace, vcx, list| {
        let away = killed.archive.with_file_name("away");
        std::fs::rename(&killed.archive, &away).unwrap();
        for (now, why) in [(None, "isn't there"), (Some(b"other"), "has changed")] {
            if let Some(text) = now {
                std::fs::write(&killed.archive, zip(&[("a.txt", text)])).unwrap();
            }
            vcx.simulate_keystrokes("enter");
            stays(vcx, &list);
            let said = said(&workspace, vcx);
            assert!(said.contains(why), "{said}");
            assert!(said.contains(killed.archive.to_str().unwrap()), "{said}");
            assert!(killed.read(PARTIAL).is_some());
            questions_take_keys(vcx);
        }
        std::fs::rename(&away, &killed.archive).unwrap();
        vcx.simulate_keystrokes("enter");
        finished(&workspace, vcx);
        assert_eq!(killed.read("a.txt").as_deref(), Some("one"));
    });
}

#[gpui::test]
fn a_copy_is_discarded_without_its_archive(cx: &mut TestAppContext) {
    let killed = Killed::with("a.zip", zip(&[("a.txt", b"one")]));
    let plan = killed.plan("zip", &[]);
    started(cx, &killed, plan, |workspace, vcx, _| {
        std::fs::remove_file(&killed.archive).unwrap();
        vcx.simulate_keystrokes("d");
        wait_until(vcx, |vcx| !is_listed(&workspace, vcx));
        assert!(is_closed());
        assert_eq!(std::fs::read_dir(&killed.into).unwrap().count(), 0);
        assert_eq!(jobs(&workspace, vcx), 0);
    });
}

/// Duet forgot the password with the last run: it says how many files need one.
/// The second half of the Enter is no answer to that; Alt+P gives it, and given up
/// the choice is still there.
#[gpui::test]
fn the_password_for_files_is_asked_for_on_the_way(cx: &mut TestAppContext) {
    let files: &[(&str, &[u8], &str, Option<&str>)] = &[
        ("a.txt", b"one", "secret", None),
        ("b.txt", b"two", "secret", None),
        ("c.txt", b"three", "", None),
    ];
    let killed = Killed::with("a.zip", weak_zip(files));
    let mut plan = killed.plan("zip", &[]);
    assert_eq!(plan.password_protected(), 2);
    // As if the password had been known.
    for step in &mut plan.steps {
        if let Step::Skip { path, .. } = step {
            let dest = killed.into.join(path.inner().file_name().unwrap());
            *step = Step::CopyFile {
                source: path.clone(),
                dest: crate::file_table::local_vpath(&dest).unwrap(),
                size: 3,
                conflict: None,
            };
        }
    }
    plan.totals = Plan::compute_totals(&plan.steps);
    started(cx, &killed, plan, |workspace, vcx, list| {
        vcx.simulate_keystrokes("enter");
        assert_eq!(
            wait_locked(vcx, &list),
            "2 files of this job are password-protected and won\u{2019}t be copied. Press Enter \
             to resume without them, Alt+P to enter the password, Esc to go back."
        );
        vcx.simulate_keystrokes("enter");
        run_until_idle(vcx);
        assert_eq!(jobs(&workspace, vcx), 0);
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("alt-p");
        assert!(wait_asked(&workspace, vcx).ends_with("a.zip/a.txt"));
        vcx.simulate_keystrokes("escape");
        wait_until(vcx, |vcx| !is_asked(&workspace, vcx));
        wait_locked(vcx, &list);
        // Esc goes back to the list, where the job still is.
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("escape");
        stays(vcx, &list);
        assert!(is_listed(&workspace, vcx));

        questions_take_keys(vcx);
        vcx.simulate_keystrokes("enter");
        wait_locked(vcx, &list);
        questions_take_keys(vcx);
        vcx.simulate_keystrokes("alt-p");
        wait_asked(&workspace, vcx);
        give(vcx, "secret");
        finished(&workspace, vcx);
        for (name, text) in [("a.txt", "one"), ("b.txt", "two"), ("c.txt", "three")] {
            assert_eq!(killed.read(name).as_deref(), Some(text), "{name}");
        }
    });
}

/// Enter goes on without them; where there is nothing else to copy it asks for
/// the password, as the job would be over and the files forgotten.
#[gpui::test]
fn enter_goes_on_without_the_files_that_need_a_password(cx: &mut TestAppContext) {
    for others in [true, false] {
        let mut files: Vec<(&str, &[u8], &str, Option<&str>)> =
            vec![("a.txt", b"one", "secret", None)];
        if others {
            files.push(("c.txt", b"three", "", None));
        }
        let killed = Killed::with("a.zip", weak_zip(&files));
        let mut plan = killed.plan("zip", &[]);
        for step in &mut plan.steps {
            if let Step::Skip { path, .. } = step {
                *step = Step::CopyFile {
                    source: path.clone(),
                    dest: crate::file_table::local_vpath(&killed.into.join("a.txt")).unwrap(),
                    size: 3,
                    conflict: None,
                };
            }
        }
        started(cx, &killed, plan, |workspace, vcx, list| {
            vcx.simulate_keystrokes("enter");
            let says = wait_locked(vcx, &list);
            questions_take_keys(vcx);
            vcx.simulate_keystrokes("enter");
            if others {
                finished(&workspace, vcx);
                assert_eq!(killed.read("c.txt").as_deref(), Some("three"));
            } else {
                assert!(says.contains("Press Enter to enter the password"), "{says}");
                wait_asked(&workspace, vcx);
                assert_eq!(jobs(&workspace, vcx), 0);
                vcx.simulate_keystrokes("escape");
                assert_eq!(wait_locked(vcx, &list), says);
                questions_take_keys(vcx);
                vcx.simulate_keystrokes("escape");
                stays(vcx, &list);
            }
            assert_eq!(killed.read("a.txt"), None);
        });
    }
}

/// Not even the list of its files can be read: asked at once. Given up, the job is
/// nobody's, and can be discarded.
#[gpui::test]
fn the_password_for_an_archive_is_asked_for_at_once(cx: &mut TestAppContext) {
    for resumed in [true, false] {
        let killed = Killed::with("a.7z", sevenz("secret", &[("a.txt", b"one")]));
        let plan = killed.plan("sevenz", &["secret"]);
        started(cx, &killed, plan, |workspace, vcx, list| {
            vcx.simulate_keystrokes("enter");
            assert!(wait_asked(&workspace, vcx).ends_with("a.7z"));
            vcx.simulate_keystrokes("escape");
            stays(vcx, &list);
            assert_eq!(said(&workspace, vcx), "");
            questions_take_keys(vcx);
            if resumed {
                vcx.simulate_keystrokes("enter");
                wait_asked(&workspace, vcx);
                assert_eq!(refused(&workspace, vcx, "wrong"), "Wrong password.");
                give(vcx, "secret");
                finished(&workspace, vcx);
                assert_eq!(killed.read("a.txt").as_deref(), Some("one"));
            } else {
                vcx.simulate_keystrokes("d");
                wait_until(vcx, |vcx| !is_listed(&workspace, vcx));
                assert!(is_closed());
            }
        });
    }
}

/// Esc while the job is prepared leaves the list open and the job in it; a click
/// beside closes the list. Nothing is copied either way.
#[gpui::test]
fn esc_gives_up_a_resume_that_takes_long(cx: &mut TestAppContext) {
    let killed = Killed::with("a.zip", zip(&[("a.txt", b"one")]));
    let plan = killed.plan("zip", &[]);
    started(cx, &killed, plan, |workspace, vcx, list| {
        for by_click in [false, true] {
            let held = planning_gate::hold(planning_gate::Where::Waiting);
            vcx.simulate_keystrokes("enter");
            wait_until(vcx, |_| held.waiting() > 0);
            if by_click {
                vcx.simulate_click(gpui::point(px(5.), px(400.)), gpui::Modifiers::default());
            } else {
                vcx.simulate_keystrokes("escape");
            }
            assert_eq!(is_listed(&workspace, vcx), !by_click);
            let_go(vcx, held);
            is_given_back(vcx);
            if !by_click {
                stays(vcx, &list);
            }
            run_until_idle(vcx);
            assert_eq!(jobs(&workspace, vcx), 0);
            assert_eq!(killed.read("a.txt"), None);
            assert_eq!(said(&workspace, vcx), "");
            questions_take_keys(vcx);
        }
        wait_all_closed(&workspace, vcx);
    });
}

/// The list was closed before the discard failed: a notice says so.
#[gpui::test]
fn a_discard_that_fails_later_is_told_of(cx: &mut TestAppContext) {
    let killed = Killed::with("a.zip", zip(&[("a.txt", b"one")]));
    let plan = killed.plan("zip", &[]);
    started(cx, &killed, plan, |workspace, vcx, _| {
        // It cannot be removed as a file.
        std::fs::remove_file(killed.into.join(PARTIAL)).unwrap();
        std::fs::create_dir(killed.into.join(PARTIAL)).unwrap();
        let held = planning_gate::hold(planning_gate::Where::Waiting);
        vcx.simulate_keystrokes("d");
        wait_until(vcx, |_| held.waiting() > 0);
        vcx.simulate_keystrokes("escape");
        assert!(!is_listed(&workspace, vcx));
        let_go(vcx, held);
        let mut told = String::new();
        wait_until(vcx, |vcx| {
            told.push_str(&said(&workspace, vcx));
            !told.is_empty()
        });
        assert!(told.contains("wasn't discarded"), "{told}");
        assert!(!is_closed());
    });
}
