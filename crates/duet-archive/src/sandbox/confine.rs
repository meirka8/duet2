// SPDX-License-Identifier: MIT
//! What the kernel is told about a program before it starts.
//!
//! Three layers, each made before the fork and entered after it:
//! descriptors and limits, Landlock (which files), and seccomp (which
//! system calls). Landlock is asked for its first version only (Linux
//! 5.13); what that version leaves open (truncating, connecting, signals,
//! devices) the list of system calls is there to close. Newer versions close
//! it once more, so on a new kernel most tests cannot tell the two apart.
//! **Tried on Linux 6.18 only**: that the list alone is enough on the older
//! ones is reasoned, not proven.

use std::collections::BTreeMap;
use std::io::{self, PipeWriter};
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::path::Path;

use landlock::{
    ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset,
    RulesetAttr, RulesetCreatedAttr, Scope,
};
use rustix::fs::{CWD, Mode, OFlags, SealFlags};
use rustix::process::Signal;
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
    limits: [(libc::__rlimit_resource_t, u64); 5],
    /// Duet's process id.
    parent: u32,
    /// Where [`Confinement::enter`] says that it failed: the standard
    /// library passes on the error, but not whose it is.
    failed: PipeWriter,
}

fn no_sandbox(e: impl std::fmt::Display) -> StartError {
    tracing::debug!("programs cannot be confined: {e}");
    StartError::NoSandbox
}

/// What the kernel is short of at the moment says nothing about whether it
/// can confine programs.
fn short(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM)
    )
}

/// The system's error in `e`, which wraps it any number of times.
fn cause<'a>(e: &'a (dyn std::error::Error + 'static)) -> Option<&'a io::Error> {
    std::iter::successors(Some(e), |e| e.source()).find_map(|e| e.downcast_ref())
}

fn failed(e: impl std::error::Error + 'static) -> StartError {
    match cause(&e) {
        Some(io) if short(io) => StartError::Io(io::Error::new(io.kind(), e.to_string())),
        _ => no_sandbox(e),
    }
}

/// What it means that [`Confinement::enter`] failed with `e`.
pub(super) fn not_entered(e: io::Error) -> StartError {
    failed(e)
}

impl Confinement {
    /// `programs` may be executed, `files` read ([`sealed`] ones too). A
    /// byte in the pipe `failed` tells that the child could not be confined.
    pub(super) fn new(
        programs: &[&Path],
        files: &[BorrowedFd<'_>],
        limits: &Limits,
        failed_in_child: PipeWriter,
    ) -> Result<Confinement, StartError> {
        let mut rules = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI::V1))
            .map_err(failed)?
            // The rest is a second lock, see above.
            .set_compatibility(CompatLevel::BestEffort)
            .handle_access(AccessFs::from_all(ABI::V5))
            .and_then(|r| r.handle_access(AccessNet::from_all(ABI::V4)))
            .and_then(|r| r.scope(Scope::from_all(ABI::V6)))
            .and_then(|r| r.create())
            .map_err(failed)?
            .set_compatibility(CompatLevel::HardRequirement);
        let stores = STORES
            .iter()
            .filter(|s| programs.iter().any(|p| p.starts_with(s)));
        for dir in LIBRARIES.iter().chain(stores) {
            let fd = match PathFd::new(dir) {
                Ok(fd) => fd,
                Err(e) if cause(&e).is_some_and(short) => return Err(failed(e)),
                // Not there: nothing to allow.
                Err(_) => continue,
            };
            rules = rules
                .add_rule(PathBeneath::new(fd, AccessFs::ReadFile))
                .map_err(failed)?;
        }
        for program in programs {
            let fd = PathFd::new(program).map_err(|e| io::Error::other(e.to_string()))?;
            rules = rules
                .add_rule(PathBeneath::new(fd, AccessFs::ReadFile | AccessFs::Execute))
                .map_err(failed)?;
        }
        for file in files {
            if sealed(file)? {
                continue;
            }
            rules = rules
                .add_rule(PathBeneath::new(file, AccessFs::ReadFile))
                .map_err(failed)?;
        }
        let rules: Option<OwnedFd> = rules.into();
        Ok(Confinement {
            rules: rules.ok_or_else(|| no_sandbox("no ruleset"))?,
            calls: calls().map_err(no_sandbox)?,
            keep: files.iter().map(|f| f.as_raw_fd()).collect(),
            limits: [
                (libc::RLIMIT_AS, limits.memory),
                (libc::RLIMIT_CPU, limits.cpu.as_secs().max(1)),
                // No core dump: it could hold decrypted data. 0 would stop
                // the kernel from writing a file, but not from handing the
                // dump to a program such as systemd-coredump; 1 stops both.
                // `confine` also empties the dump.
                (libc::RLIMIT_CORE, 1),
                (libc::RLIMIT_FSIZE, 0),
                (libc::RLIMIT_NOFILE, 64),
            ],
            parent: std::process::id(),
            failed: failed_in_child,
        })
    }

    /// Confines the calling process, which is about to become the program.
    /// Runs between fork and exec: system calls only.
    pub(super) fn enter(&self) -> io::Result<()> {
        self.confine().inspect_err(|_| {
            // Closed by the exec, if it had come to that.
            let _ = rustix::io::write(&self.failed, &[1]);
        })
    }

    fn confine(&self) -> io::Result<()> {
        // Before the check: a parent that ended in between is noticed.
        rustix::process::set_parent_process_death_signal(Some(Signal::KILL))?;
        let parent = rustix::process::getppid().map(|p| p.as_raw_nonzero().get().cast_unsigned());
        if parent != Some(self.parent) {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        // Should its memory be dumped all the same, none of it goes into the
        // dump. This outlives the exec, and what the program may open and
        // call does not let it write here. Before the limits: one of them is
        // on descriptors, of which Duet may have more open.
        // (`NOFOLLOW` changes nothing; the tests know the call by it.)
        let filter = rustix::fs::openat(
            CWD,
            c"/proc/self/coredump_filter",
            OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )?;
        if rustix::io::write(&filter, b"0")? != 1 {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        drop(filter);
        // Whoever started Duet may have it ignored, and that is passed on.
        // SAFETY: the default handler, for a signal there is.
        if unsafe { libc::signal(libc::SIGXCPU, libc::SIG_DFL) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error());
        }
        for (resource, most) in self.limits {
            // Raising the hard limit Duet itself has is not allowed. Where
            // that is 0 for core dumps, so is the program's: the kernel then
            // writes no file but still offers a dump, of registers only (see
            // above), to a dump handler.
            // (`rustix`'s getter takes for granted that the call exists.)
            let mut now = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: a limit of this process, and room for it.
            check(unsafe { libc::prlimit(0, resource, std::ptr::null(), &mut now) }.into())?;
            let most = most.min(now.rlim_max);
            // At the hard limit the kernel kills, as anybody could; a second
            // before, it says why (`SIGXCPU`).
            let first = match resource {
                libc::RLIMIT_CPU if most > 1 => most - 1,
                _ => most,
            };
            let limit = libc::rlimit {
                rlim_cur: first,
                rlim_max: most,
            };
            // SAFETY: the same, the other way round.
            check(unsafe { libc::prlimit(0, resource, &limit, std::ptr::null_mut()) }.into())?;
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
        // Variadic, and the kernel looks at whole registers.
        let (yes, zero): (libc::c_ulong, libc::c_ulong) = (1, 0);
        // SAFETY: takes numbers only.
        check(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, yes, zero, zero, zero) }.into())?;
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

/// Whether `file` is memory that nobody can change any more (a sealed
/// memfd). Landlock takes no rule for one, as no path leads to it, and does
/// not stand in the way of opening one again through `/proc/self/fd` either;
/// so nothing is allowed here, and what a rule would have kept back is to
/// be impossible in other ways: writing (the seals; and the list of system
/// calls), and running it as a program (its mode, checked here).
fn sealed(file: &BorrowedFd<'_>) -> io::Result<bool> {
    let all = SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE;
    // Other files have no seals, or (on a tmpfs) no others than `SEAL`.
    if !rustix::fs::fcntl_get_seals(file).is_ok_and(|s| s.contains(all)) {
        return Ok(false);
    }
    if rustix::fs::fstat(file)?.st_mode & 0o111 != 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(true)
}

fn check(result: libc::c_long) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// System calls the program may make with any arguments: memory, reading
/// and writing what is open, clocks, what a C library sets up for its one
/// thread, and the end.
///
/// No `clone`: a new thread would not have the death signal, so an `exec`
/// from it would outlive Duet, and threads cost memory no limit here counts.
/// Of the calls that look at files by name only `stat` in the forms C
/// libraries use: `unrar` and `7z` do not open an archive without. Landlock
/// has no say in it, so size and times of any file are to be had. (And
/// `access`, in [`calls`], which says less.)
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
    libc::SYS_fstat,
    libc::SYS_newfstatat,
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
const FREE_HERE: &[libc::c_long] = &[libc::SYS_poll, libc::SYS_time, libc::SYS_arch_prctl];
#[cfg(not(target_arch = "x86_64"))]
const FREE_HERE: &[libc::c_long] = &[];

/// What may be asked for when opening: nothing that writes, creates or
/// empties a file (before Linux 6.2 Landlock lets `O_RDONLY | O_TRUNC` pass
/// as reading), and no flag this list does not know.
const OPEN_FLAGS: libc::c_int = libc::O_RDONLY
    | libc::O_CLOEXEC
    | libc::O_NOCTTY
    | libc::O_NONBLOCK
    | libc::O_DIRECTORY
    | libc::O_NOFOLLOW
    | LARGE_FILE;

/// `O_LARGEFILE` as the kernel has it (musl passes it; `libc` says 0).
#[cfg(target_arch = "x86_64")]
const LARGE_FILE: libc::c_int = 0o100_000;
#[cfg(not(target_arch = "x86_64"))]
const LARGE_FILE: libc::c_int = 0o400_000;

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
    // Opening for reading. Landlock decides what.
    let only_flags = |arg: u8| {
        let others = u64::from(!OPEN_FLAGS.cast_unsigned());
        SeccompCondition::new(
            arg,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::MaskedEq(others),
            0,
        )
    };
    rules.insert(
        libc::SYS_openat,
        vec![SeccompRule::new(vec![only_flags(2)?])?],
    );
    #[cfg(target_arch = "x86_64")]
    rules.insert(
        libc::SYS_open,
        vec![SeccompRule::new(vec![only_flags(1)?])?],
    );
    // Whether a file is there, and only that (`F_OK`): `unrar` up to 7.2
    // asks so for the archive, and looks for another name when the call
    // fails. `stat`, which is in the list, answers the same question and
    // more, for any path, so this tells a program nothing new. Not what
    // the user may do with a file: `stat` leaves that to be worked out.
    #[cfg(target_arch = "x86_64")]
    let (exists, mode) = (libc::SYS_access, 1);
    #[cfg(not(target_arch = "x86_64"))]
    let (exists, mode) = (libc::SYS_faccessat, 2);
    let f_ok = libc::F_OK as u64;
    let f_ok = SeccompCondition::new(mode, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, f_ok)?;
    rules.insert(exists, vec![SeccompRule::new(vec![f_ok])?]);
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
