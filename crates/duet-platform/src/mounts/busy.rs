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

use super::display_text;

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

/// Scan `/proc` for processes holding `mount_point`.
pub fn scan_mount_holders(mount_point: &Path) -> BusyReport {
    scan_in(Path::new("/proc"), mount_point, std::process::id())
}

fn scan_in(proc_root: &Path, mount_point: &Path, self_pid: u32) -> BusyReport {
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
        let proc_dir = proc_root.join(pid.to_string());
        let mut kinds = BTreeSet::new();
        let mut denied = false;
        match fs::read_link(proc_dir.join("cwd")) {
            Ok(target) if is_inside(&target, mount_point) => {
                kinds.insert(HoldKind::WorkingDirectory);
            }
            Ok(_) => {}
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
        let report = scan_in(Path::new("/nonexistent-proc"), Path::new("/mnt"), 1);
        assert!(report.incomplete);
        assert!(report.holders.is_empty());
    }
}
