// SPDX-License-Identifier: MIT
//! What the kernel is told about a program before it starts.
//!
//! Three layers, each made before the fork and entered after it:
//! descriptors and limits, Landlock (which files), and seccomp (which
//! system calls). Landlock is asked for its first version only (Linux
//! 5.13); what that version leaves open (truncating, connecting, signals,
//! devices) the list of system calls closes, on every kernel. Newer
//! versions close it once more.

use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::path::Path;

use landlock::{
    ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset,
    RulesetAttr, RulesetCreatedAttr, Scope,
};
use rustix::process::{Resource, Rlimit, Signal};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

use super::{Limits, StartError};

/// Where programs' libraries are, as far as they exist. Only system
/// directories: nothing of the user's.
const LIBRARIES: &[&str] = &[
    "/etc/ld.so.cache",
    "/lib",
    "/lib32",
    "/lib64",
    "/usr/lib",
    "/usr/lib64",
    "/usr/local/lib",
    "/usr/local/lib64",
];

/// Package stores that hold programs together with their libraries, each
/// readable only for programs that come from it.
const STORES: &[&str] = &["/nix/store", "/gnu/store"];

/// Everything [`Confinement::enter`] needs.
pub(super) struct Confinement {
    rules: OwnedFd,
    calls: BpfProgram,
    /// Descriptors the program keeps, besides the standard streams.
    keep: Vec<RawFd>,
    limits: [(Resource, u64); 5],
    /// Duet's process id.
    parent: u32,
}

fn no_sandbox(e: impl std::fmt::Display) -> StartError {
    tracing::debug!("programs cannot be confined: {e}");
    StartError::NoSandbox
}

impl Confinement {
    /// `programs` may be executed, `files` read.
    pub(super) fn new(
        programs: &[&Path],
        files: &[BorrowedFd<'_>],
        limits: &Limits,
    ) -> Result<Confinement, StartError> {
        let mut rules = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI::V1))
            .map_err(no_sandbox)?
            // The rest is a second lock, see above.
            .set_compatibility(CompatLevel::BestEffort)
            .handle_access(AccessFs::from_all(ABI::V5))
            .and_then(|r| r.handle_access(AccessNet::from_all(ABI::V4)))
            .and_then(|r| r.scope(Scope::from_all(ABI::V6)))
            .and_then(|r| r.create())
            .map_err(no_sandbox)?
            .set_compatibility(CompatLevel::HardRequirement);
        let stores = STORES
            .iter()
            .filter(|s| programs.iter().any(|p| p.starts_with(s)));
        for dir in LIBRARIES.iter().chain(stores) {
            // Not there: nothing to allow.
            if let Ok(fd) = PathFd::new(dir) {
                rules = rules
                    .add_rule(PathBeneath::new(fd, AccessFs::ReadFile))
                    .map_err(no_sandbox)?;
            }
        }
        for program in programs {
            let fd = PathFd::new(program).map_err(|e| io::Error::other(e.to_string()))?;
            rules = rules
                .add_rule(PathBeneath::new(fd, AccessFs::ReadFile | AccessFs::Execute))
                .map_err(no_sandbox)?;
        }
        for file in files {
            rules = rules
                .add_rule(PathBeneath::new(file, AccessFs::ReadFile))
                .map_err(no_sandbox)?;
        }
        let rules: Option<OwnedFd> = rules.into();
        Ok(Confinement {
            rules: rules.ok_or_else(|| no_sandbox("no ruleset"))?,
            calls: calls().map_err(no_sandbox)?,
            keep: files.iter().map(|f| f.as_raw_fd()).collect(),
            limits: [
                (Resource::As, limits.memory),
                (Resource::Cpu, limits.cpu.as_secs().max(1)),
                // No core dump: it could hold decrypted data. 0 would stop
                // the kernel from writing a file, but not from handing the
                // dump to a program such as systemd-coredump; 1 stops both.
                (Resource::Core, 1),
                (Resource::Fsize, 0),
                (Resource::Nofile, 64),
            ],
            parent: std::process::id(),
        })
    }

    /// Confines the calling process, which is about to become the program.
    /// Runs between fork and exec: system calls only.
    pub(super) fn enter(&self) -> io::Result<()> {
        // Before the check: a parent that ended in between is noticed.
        rustix::process::set_parent_process_death_signal(Some(Signal::KILL))?;
        let parent = rustix::process::getppid().map(|p| p.as_raw_nonzero().get().cast_unsigned());
        if parent != Some(self.parent) {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        for (resource, most) in self.limits {
            let limit = Rlimit {
                current: Some(most),
                maximum: Some(most),
            };
            rustix::process::setrlimit(resource, limit)?;
        }
        // Whatever Duet or a C library in it has open: closed by the exec.
        // (Not now: the standard library reports a failed exec through one.)
        // SAFETY: takes numbers only.
        check(unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3 as libc::c_uint,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        })?;
        for fd in &self.keep {
            // SAFETY: takes numbers only.
            check(unsafe { libc::fcntl(*fd, libc::F_SETFD, 0) }.into())?;
        }
        // SAFETY: takes numbers only.
        check(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) }.into())?;
        // SAFETY: a ruleset descriptor and no flags.
        check(unsafe {
            libc::syscall(
                libc::SYS_landlock_restrict_self,
                self.rules.as_raw_fd(),
                0 as libc::c_uint,
            )
        })?;
        // Last: it takes away the calls above.
        seccompiler::apply_filter(&self.calls).map_err(|_| io::Error::last_os_error())
    }
}

fn check(result: libc::c_long) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// System calls the program may make with any arguments: memory, reading
/// and writing what is open, opening (Landlock decides what), clocks,
/// threads' upkeep, and the end.
const FREE: &[libc::c_long] = &[
    libc::SYS_brk,
    libc::SYS_mmap,
    libc::SYS_mprotect,
    libc::SYS_munmap,
    libc::SYS_mremap,
    libc::SYS_madvise,
    libc::SYS_read,
    libc::SYS_readv,
    libc::SYS_pread64,
    libc::SYS_write,
    libc::SYS_writev,
    libc::SYS_lseek,
    libc::SYS_ppoll,
    libc::SYS_close,
    libc::SYS_dup,
    libc::SYS_openat,
    libc::SYS_fstat,
    libc::SYS_newfstatat,
    libc::SYS_statx,
    libc::SYS_faccessat,
    libc::SYS_readlinkat,
    libc::SYS_fadvise64,
    libc::SYS_execve,
    libc::SYS_exit,
    libc::SYS_exit_group,
    libc::SYS_futex,
    libc::SYS_set_tid_address,
    libc::SYS_set_robust_list,
    libc::SYS_rseq,
    libc::SYS_sched_yield,
    libc::SYS_sched_getaffinity,
    libc::SYS_rt_sigaction,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigreturn,
    libc::SYS_sigaltstack,
    libc::SYS_clock_gettime,
    libc::SYS_clock_getres,
    libc::SYS_clock_nanosleep,
    libc::SYS_nanosleep,
    libc::SYS_gettimeofday,
    libc::SYS_getrandom,
    libc::SYS_getpid,
    libc::SYS_gettid,
    libc::SYS_getuid,
    libc::SYS_geteuid,
    libc::SYS_getgid,
    libc::SYS_getegid,
    libc::SYS_getcwd,
    libc::SYS_uname,
    libc::SYS_sysinfo,
];

/// Older forms of the above that only x86-64 has.
#[cfg(target_arch = "x86_64")]
const FREE_HERE: &[libc::c_long] = &[
    libc::SYS_open,
    libc::SYS_poll,
    libc::SYS_stat,
    libc::SYS_lstat,
    libc::SYS_access,
    libc::SYS_readlink,
    libc::SYS_time,
    libc::SYS_arch_prctl,
];
#[cfg(not(target_arch = "x86_64"))]
const FREE_HERE: &[libc::c_long] = &[];

/// The filter: everything not listed fails with `ENOSYS`, as on a kernel
/// that does not have it, which C libraries are prepared for. (Killing the
/// program instead would break it with every new C library.) Calls of
/// another architecture's numbering kill it.
fn calls() -> Result<BpfProgram, seccompiler::BackendError> {
    let arch = TargetArch::try_from(std::env::consts::ARCH)?;
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = FREE
        .iter()
        .chain(FREE_HERE)
        .map(|&call| (call, Vec::new()))
        .collect();
    let equal = |arg: u8, value: u64| {
        SeccompCondition::new(arg, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, value)
    };
    // Threads, not processes. `clone3` keeps its flags in memory, where a
    // filter cannot see them: it is not listed, and C libraries use `clone`.
    let thread = libc::CLONE_THREAD as u64;
    let is_thread = SeccompCondition::new(
        0,
        SeccompCmpArgLen::Qword,
        SeccompCmpOp::MaskedEq(thread),
        thread,
    )?;
    rules.insert(libc::SYS_clone, vec![SeccompRule::new(vec![is_thread])?]);
    // Its own limits, to look at: not another process's, nor new ones.
    rules.insert(
        libc::SYS_prlimit64,
        vec![SeccompRule::new(vec![equal(0, 0)?, equal(2, 0)?])?],
    );
    // Not the commands that have signals sent to somebody.
    let commands = [libc::F_GETFD, libc::F_SETFD, libc::F_GETFL];
    rules.insert(
        libc::SYS_fcntl,
        commands
            .iter()
            .map(|&c| SeccompRule::new(vec![equal(1, c as u64)?]))
            .collect::<Result<_, _>>()?,
    );
    let refuse = SeccompAction::Errno(libc::ENOSYS as u32);
    SeccompFilter::new(rules, refuse, SeccompAction::Allow, arch)?.try_into()
}
