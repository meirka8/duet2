// SPDX-License-Identifier: MIT
//! "Who is keeping this mount busy?" — a `/proc` scan for an unmount that
//! udisks refused with `DeviceBusy`.
//!
//! For every process, the scan reads the targets of `/proc/<pid>/cwd` and
//! `/proc/<pid>/fd/*` and keeps the ones inside the mount point (a
//! component-wise prefix match, so `/mnt/a` does not match `/mnt/ab`).
//! Other users' processes cannot be inspected without privileges; the
//! report says so instead of pretending the list is complete.
//!
//! The scan is blocking (procfs reads) and is run on the blocking pool.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

use super::display_text;
use super::mountinfo::{MountEntry, read_mountinfo};

/// Most holders reported. A mount held by more processes than this is
/// summarised by [`BusyReport::truncated`].
const MAX_HOLDERS: usize = 64;

/// How a process holds the mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HoldKind {
    /// Its working directory is inside the mount.
    WorkingDirectory,
    /// It has a file or directory inside the mount open.
    OpenFile,
}

/// One process holding a mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusyHolder {
    /// Process id.
    pub pid: u32,
    /// Process name (`/proc/<pid>/comm`, sanitised for display; empty when
    /// it could not be read).
    pub name: String,
    /// What it holds.
    pub kinds: BTreeSet<HoldKind>,
    /// The process is Duet itself (an open panel, a running job).
    pub is_self: bool,
}

/// The outcome of a scan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BusyReport {
    /// Holders, by pid, at most [`MAX_HOLDERS`].
    pub holders: Vec<BusyHolder>,
    /// More holders existed than are listed.
    pub truncated: bool,
    /// Some processes could not be inspected (other users', or a `/proc`
    /// mounted with `hidepid`): the list may be incomplete.
    pub incomplete: bool,
}

/// The whole scan gives up after this long and reports itself incomplete
/// (a host with very many processes or open files).
const SCAN_DEADLINE: Duration = Duration::from_secs(2);

/// Scan `/proc` for processes holding `mount_point`.
///
/// Seen: working directories (of every thread) and open descriptors. Not
/// seen: memory-mapped files, a loop device backed by a file on the mount,
/// a swap file on it, and anything of processes Duet may not inspect.
pub fn scan_mount_holders(mount_point: &Path) -> BusyReport {
    let proc_root = Path::new("/proc");
    let mut report = scan_in(
        proc_root,
        mount_point,
        std::process::id(),
        Instant::now() + SCAN_DEADLINE,
    );
    let hidden = read_mountinfo(Path::new("/proc/self/mountinfo"))
        .map(|table| proc_hides_pids(&table, proc_root))
        .unwrap_or(false);
    report.incomplete |= hidden;
    report
}

/// Whether the procfs mounted at `proc_root` hides other users'
/// processes (`hidepid=1|2|invisible|noaccess|ptraceable`, or
/// `subset=pid` with such a `hidepid`): an unprivileged scan then cannot
/// even list them, so no read fails and nothing else would reveal the gap.
fn proc_hides_pids(table: &[MountEntry], proc_root: &Path) -> bool {
    table
        .iter()
        .rfind(|e| e.fs_type == "proc" && e.mount_point == proc_root)
        .is_some_and(|e| {
            e.super_options
                .split(',')
                .filter_map(|o| o.strip_prefix("hidepid="))
                .any(|v| !matches!(v, "0" | "off"))
        })
}

fn scan_in(proc_root: &Path, mount_point: &Path, self_pid: u32, deadline: Instant) -> BusyReport {
    let mut report = BusyReport::default();
    let Ok(dir) = fs::read_dir(proc_root) else {
        report.incomplete = true;
        return report;
    };
    let mut pids: Vec<u32> = dir
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect();
    pids.sort_unstable();
    for pid in pids {
        if Instant::now() >= deadline {
            report.incomplete = true;
            break;
        }
        let proc_dir = proc_root.join(pid.to_string());
        let mut kinds = BTreeSet::new();
        let mut denied = false;
        match fs::read_link(proc_dir.join("cwd")) {
            Ok(target) if is_inside(&target, mount_point) => {
                kinds.insert(HoldKind::WorkingDirectory);
            }
            Ok(_) => {
                // A thread that called unshare(CLONE_FS) has a cwd of its
                // own; the process-level link shows the main thread's.
                if let Ok(tasks) = fs::read_dir(proc_dir.join("task")) {
                    let thread_inside = tasks.filter_map(Result::ok).any(|t| {
                        fs::read_link(t.path().join("cwd"))
                            .is_ok_and(|target| is_inside(&target, mount_point))
                    });
                    if thread_inside {
                        kinds.insert(HoldKind::WorkingDirectory);
                    }
                }
            }
            Err(e) => denied |= is_denied(&e),
        }
        match fs::read_dir(proc_dir.join("fd")) {
            Ok(fds) => {
                for fd in fds.filter_map(Result::ok) {
                    if let Ok(target) = fs::read_link(fd.path())
                        && is_inside(&target, mount_point)
                    {
                        kinds.insert(HoldKind::OpenFile);
                        break;
                    }
                }
            }
            Err(e) => denied |= is_denied(&e),
        }
        if denied {
            report.incomplete = true;
        }
        if kinds.is_empty() {
            continue;
        }
        if report.holders.len() == MAX_HOLDERS {
            report.truncated = true;
            continue;
        }
        let name = fs::read(proc_dir.join("comm"))
            .map(|b| display_text(String::from_utf8_lossy(&b).trim_end_matches('\n')))
            .unwrap_or_default();
        report.holders.push(BusyHolder {
            pid,
            name,
            kinds,
            is_self: pid == self_pid,
        });
    }
    report
}

fn is_denied(e: &io::Error) -> bool {
    // A process that exits mid-scan gives ENOENT; that is not "hidden".
    e.kind() == io::ErrorKind::PermissionDenied
}

/// Whether a `/proc` link target lies inside `mount_point`. Targets of
/// unlinked files carry a ` (deleted)` suffix; sockets, pipes and anon
/// inodes (`socket:[123]`) are not paths and never match.
fn is_inside(target: &Path, mount_point: &Path) -> bool {
    let bytes = target.as_os_str().as_encoded_bytes();
    let trimmed = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
    if !trimmed.starts_with(b"/") {
        return false;
    }
    Path::new(OsStr::from_bytes(trimmed)).starts_with(mount_point)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn prefix_match_is_component_wise() {
        let mp = Path::new("/mnt/a");
        assert!(is_inside(Path::new("/mnt/a"), mp));
        assert!(is_inside(Path::new("/mnt/a/x/y"), mp));
        assert!(!is_inside(Path::new("/mnt/ab"), mp));
        assert!(is_inside(Path::new("/mnt/a/f (deleted)"), mp));
        assert!(!is_inside(Path::new("socket:[1234]"), mp));
        assert!(!is_inside(Path::new("anon_inode:[eventfd]"), mp));
    }

    /// A child whose working directory is a temp dir and which holds a
    /// file in it open is found, with its name; our own process is not
    /// reported when it holds nothing there.
    #[test]
    fn finds_a_child_holding_a_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("held"), b"x").unwrap();
        // `exec 3<held` opens the file; `read` blocks on stdin until the
        // test closes it, so no sleep is involved.
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("exec 3<held; echo ready; read _")
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        io::BufRead::read_line(
            &mut io::BufReader::new(child.stdout.as_mut().unwrap()),
            &mut line,
        )
        .unwrap();
        assert_eq!(line.trim(), "ready");

        let report = scan_mount_holders(dir.path());
        drop(child.stdin.take());
        child.wait().unwrap();

        let holder = report
            .holders
            .iter()
            .find(|h| h.pid == child.id())
            .expect("child listed as a holder");
        assert_eq!(holder.name, "sh");
        assert!(holder.kinds.contains(&HoldKind::WorkingDirectory));
        assert!(holder.kinds.contains(&HoldKind::OpenFile));
        assert!(!holder.is_self);
        assert!(!report.holders.iter().any(|h| h.is_self));
    }

    #[test]
    fn missing_proc_root_is_incomplete_not_a_panic() {
        let report = scan_in(
            Path::new("/nonexistent-proc"),
            Path::new("/mnt"),
            1,
            Instant::now() + SCAN_DEADLINE,
        );
        assert!(report.incomplete);
        assert!(report.holders.is_empty());
    }

    #[test]
    fn past_deadline_is_incomplete() {
        let report = scan_in(Path::new("/proc"), Path::new("/"), 1, Instant::now());
        assert!(report.incomplete);
        assert!(report.holders.is_empty());
    }

    #[test]
    fn hidepid_is_detected() {
        let table = |opts: &str| {
            crate::mounts::mountinfo::parse_mountinfo(
                format!("25 22 0:22 / /proc rw,nosuid - proc proc {opts}\n").as_bytes(),
            )
        };
        let proc_root = Path::new("/proc");
        assert!(!proc_hides_pids(&table("rw"), proc_root));
        assert!(!proc_hides_pids(&table("rw,hidepid=0"), proc_root));
        assert!(!proc_hides_pids(&table("rw,hidepid=off"), proc_root));
        assert!(proc_hides_pids(&table("rw,hidepid=2"), proc_root));
        assert!(proc_hides_pids(
            &table("rw,hidepid=invisible,gid=10"),
            proc_root
        ));
        assert!(proc_hides_pids(
            &table("rw,subset=pid,hidepid=noaccess"),
            proc_root
        ));
    }

    /// A thread with its own cwd (unshare(CLONE_FS)) is found through
    /// `/proc/<pid>/task/*/cwd`.
    #[test]
    fn thread_cwd_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().to_owned();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            // SAFETY: only `FS` (cwd, root, umask) is unshared; the hazard
            // the function documents is `FILES`, which is not touched.
            unsafe { rustix::thread::unshare_unsafe(rustix::thread::UnshareFlags::FS) }
                .expect("unshare(CLONE_FS)");
            std::env::set_current_dir(&inside).unwrap();
            ready_tx.send(()).unwrap();
            let _ = done_rx.recv();
        });
        ready_rx.recv().unwrap();
        let report = scan_mount_holders(dir.path());
        done_tx.send(()).unwrap();
        thread.join().unwrap();
        let me = report
            .holders
            .iter()
            .find(|h| h.is_self)
            .unwrap_or_else(|| panic!("own thread's cwd not found: {report:#?}"));
        assert!(me.kinds.contains(&HoldKind::WorkingDirectory));
    }
}
