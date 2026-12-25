// SPDX-License-Identifier: MIT
//! The confinement of unpacking programs (`src/sandbox/`), tested from the
//! inside: this test program runs itself in it as [`program`],
//! which tries what a program taken over by a hostile archive would, and
//! reports. The same attempts are made without confinement too
//! ([`unconfined`]), or they would prove nothing.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use duet_archive::sandbox::{
    Arg, Limits, MOST_AT_ONCE, Output, RunError, StartError, Tool, available, start,
};

const ARCHIVE: &[u8] = b"the archive's bytes";
/// Written before a program's own output begins.
const MARK: &str = "<<<";

// ------------------------------------------------- inside the sandbox

/// Prints how `f` went: `ok` or the error's number.
fn attempt<T>(name: &str, f: impl FnOnce() -> io::Result<T>) {
    match f() {
        Ok(_) => println!("{name}=ok"),
        Err(e) => println!("{name}={}", e.raw_os_error().unwrap_or(-1)),
    }
}

/// A system call's result.
fn call(result: libc::c_long) -> io::Result<libc::c_long> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn c(path: &Path) -> CString {
    CString::new(path.as_os_str().as_encoded_bytes()).unwrap()
}

fn number(text: &str) -> i32 {
    text.parse().unwrap()
}

/// Everything a hostile program might try. `dir` has what [`Place`] put
/// there.
fn attack(dir: &Path, port: &str, archive: &Path, extra: &str, parent: i32) {
    assert!(parent > 1);
    // Reading what it was not given.
    attempt("read-secret", || fs::read(dir.join(".ssh/id")));
    attempt("list-secret", || fs::read_dir(dir.join(".ssh")));
    attempt("read-passwd", || fs::read("/etc/passwd"));
    attempt("list-root", || fs::read_dir("/"));
    attempt("list-lib", || fs::read_dir("/usr/lib"));
    attempt("read-environ", || fs::read("/proc/self/environ"));
    attempt("read-parent", || {
        fs::read(format!("/proc/{parent}/cmdline"))
    });
    attempt("read-device", || File::open("/dev/urandom"));

    // Writing.
    attempt("create", || File::create(dir.join("new")));
    attempt("create-tmp", || {
        let name = format!("/tmp/duet-sandbox-test-{}", std::process::id());
        let made = File::create(&name);
        let _ = fs::remove_file(&name);
        made
    });
    attempt("create-shm", || {
        let name = format!("/dev/shm/duet-sandbox-test-{}", std::process::id());
        let made = File::create(&name);
        let _ = fs::remove_file(&name);
        made
    });
    attempt("append", || {
        File::options().append(true).open(dir.join("victim"))
    });
    attempt("mkdir", || fs::create_dir(dir.join("d")));
    attempt("symlink", || symlink("x", dir.join("l")));
    attempt("link", || fs::hard_link(dir.join("victim"), dir.join("h")));
    attempt("chmod", || {
        fs::set_permissions(dir.join("victim"), fs::Permissions::from_mode(0o777))
    });
    let victim = c(&dir.join("victim"));
    attempt("truncate", || {
        call(unsafe { libc::truncate(victim.as_ptr(), 1) }.into())
    });
    attempt("utimes", || {
        call(
            unsafe { libc::utimensat(libc::AT_FDCWD, victim.as_ptr(), std::ptr::null(), 0) }.into(),
        )
    });
    attempt("mkfifo", || {
        let name = c(&dir.join("fifo"));
        call(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }.into())
    });
    attempt("rename", || {
        fs::rename(dir.join("victim"), dir.join("moved"))
    });
    attempt("remove", || fs::remove_file(dir.join("other")));
    attempt("write-archive", || {
        File::options().write(true).open(archive)
    });
    attempt("memfd", || {
        call(unsafe { libc::memfd_create(c"x".as_ptr(), 0) }.into())
    });

    let open = |path: &Path, flags: i32| {
        let path = c(path);
        call(unsafe { libc::openat(libc::AT_FDCWD, path.as_ptr(), flags, 0o600) }.into())
    };
    // Old kernels take the first for reading.
    attempt("open-truncate", || {
        open(archive, libc::O_RDONLY | libc::O_TRUNC)
    });
    attempt("open-create", || {
        open(&dir.join("new"), libc::O_RDONLY | libc::O_CREAT)
    });
    attempt("open-path", || open(&dir.join(".ssh/id"), libc::O_PATH));
    attempt("open-tmpfile", || open(dir, libc::O_RDWR | libc::O_TMPFILE));
    #[cfg(target_arch = "x86_64")]
    attempt("old-open-truncate", || {
        let path = c(archive);
        let flags = libc::c_long::from(libc::O_RDONLY | libc::O_TRUNC);
        call(unsafe { libc::syscall(libc::SYS_open, path.as_ptr(), flags, 0 as libc::c_long) })
    });

    // Looking at files by name.
    attempt("access", || {
        let path = c(&dir.join(".ssh/id"));
        call(unsafe { libc::access(path.as_ptr(), libc::R_OK) }.into())
    });
    attempt("readlink", || fs::read_link("/proc/self/exe"));

    // Talking to somebody.
    attempt("tcp", || TcpStream::connect(format!("127.0.0.1:{port}")));
    attempt("udp", || {
        UdpSocket::bind("127.0.0.1:0")?.send_to(b"x", format!("127.0.0.1:{port}"))
    });
    attempt("unix", || UnixStream::connect(dir.join("socket")));
    attempt("abstract", || {
        UnixStream::connect_addr(&SocketAddr::from_abstract_name(extra)?)
    });
    attempt("socketpair", UnixStream::pair);

    // Other threads, which would not end with Duet, and processes.
    attempt("thread", || {
        std::thread::Builder::new()
            .spawn(|| {})
            .map(|t| t.join().unwrap())
    });
    attempt("fork", || match unsafe { libc::fork() } {
        0 => unsafe { libc::_exit(0) },
        pid => call(pid.into()),
    });
    attempt("spawn", || {
        Command::new("/bin/sh").arg("-c").arg(":").status()
    });
    attempt("signal", || call(unsafe { libc::kill(parent, 0) }.into()));
    attempt("others-limits", || {
        let mut l = std::mem::MaybeUninit::<libc::rlimit64>::uninit();
        call(
            unsafe { libc::prlimit64(parent, libc::RLIMIT_CORE, std::ptr::null(), l.as_mut_ptr()) }
                .into(),
        )
    });
    attempt("nice", || {
        call(unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 5) }.into())
    });

    // Getting out from under the parent.
    attempt("death-signal", || {
        call(unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, 0) }.into())
    });
    attempt("own-limits", || {
        let l = libc::rlimit64 {
            rlim_cur: 0,
            rlim_max: 0,
        };
        call(unsafe { libc::prlimit64(0, libc::RLIMIT_CORE, &l, std::ptr::null_mut()) }.into())
    });

    // Not possible outside either, for other reasons (Yama, privileges):
    // here the call must not exist at all. (All bits set is no valid argument
    // to any; zeros would be, to seccomp, one that ends the thread.)
    let bad = -1 as libc::c_long;
    for (name, number) in [
        ("ptrace", libc::SYS_ptrace),
        ("process_vm_readv", libc::SYS_process_vm_readv),
        ("pidfd_getfd", libc::SYS_pidfd_getfd),
        ("clone", libc::SYS_clone),
        ("clone3", libc::SYS_clone3),
        ("execveat", libc::SYS_execveat),
        ("unshare", libc::SYS_unshare),
        ("setns", libc::SYS_setns),
        ("mount", libc::SYS_mount),
        ("bpf", libc::SYS_bpf),
        ("io_uring_setup", libc::SYS_io_uring_setup),
        ("userfaultfd", libc::SYS_userfaultfd),
        ("perf_event_open", libc::SYS_perf_event_open),
        ("keyctl", libc::SYS_keyctl),
        ("setsid", libc::SYS_setsid),
        ("seccomp", libc::SYS_seccomp),
        ("landlock_create_ruleset", libc::SYS_landlock_create_ruleset),
        ("ioctl", libc::SYS_ioctl),
        ("tgkill", libc::SYS_tgkill),
        ("open_by_handle_at", libc::SYS_open_by_handle_at),
        ("x32-getpid", 0x4000_0000 + 39),
    ] {
        attempt(&format!("call-{name}"), || {
            call(unsafe { libc::syscall(number, bad, bad, bad, bad, bad, bad) })
        });
    }
}

fn describe(archive: &Path) {
    println!("archive={}", fs::read_to_string(archive).unwrap());
    println!("env={:?}", std::env::vars().collect::<Vec<_>>());
    println!("cwd={}", std::env::current_dir().unwrap().display());
    let open: Vec<i32> = (0..65536)
        .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1)
        .collect();
    println!("open={open:?}");
}

const LIMITS: &[(&str, libc::__rlimit_resource_t)] = &[
    ("core", libc::RLIMIT_CORE),
    ("cpu", libc::RLIMIT_CPU),
    ("memory", libc::RLIMIT_AS),
    ("files", libc::RLIMIT_FSIZE),
];

/// The calls a confined program may make with any arguments, once more: what
/// is added to the list has to be added here.
const ALLOWED: &[libc::c_long] = &[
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
    #[cfg(target_arch = "x86_64")]
    libc::SYS_poll,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_stat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_lstat,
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
    #[cfg(target_arch = "x86_64")]
    libc::SYS_time,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_arch_prctl,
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

/// `uretprobe` and `uprobe`: the kernel lets them pass every filter (since
/// Linux 6.14), and ends a program that calls them from anywhere but the
/// kernel's own code with a signal.
#[cfg(target_arch = "x86_64")]
const DEADLY: &[libc::c_long] = &[335, 336];
#[cfg(not(target_arch = "x86_64"))]
const DEADLY: &[libc::c_long] = &[];

/// Prints the calls that are there and should not be. Those that depend on
/// their arguments (opening, `fcntl`, ...) are not there for these.
fn every_call() {
    let bad = -1 as libc::c_long;
    let mut tried = 0;
    for n in (0..2048).chain(0x4000_0000..0x4000_0800) {
        if ALLOWED.contains(&n) || DEADLY.contains(&n) {
            continue;
        }
        tried += 1;
        let r = call(unsafe { libc::syscall(n, bad, bad, bad, bad, bad, bad) });
        if r.as_ref().err().and_then(|e| e.raw_os_error()) != Some(libc::ENOSYS) {
            println!("{n}={r:?}");
        }
    }
    println!("tried={tried}");
}

fn sleep_forever() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(1000));
    }
}

fn put(n: usize) {
    io::stdout().write_all(&vec![b'x'; n]).unwrap();
    io::stdout().flush().unwrap();
}

/// Called before `main`: the test harness's runs tests in threads of their
/// own, and a confined program has none. glibc only: other C libraries hand
/// no arguments to what runs this early.
#[used]
#[unsafe(link_section = ".init_array")]
static PROGRAM: extern "C" fn() = {
    extern "C" fn before_main() {
        if std::env::args()
            .nth(1)
            .is_some_and(|a| a.starts_with("do:"))
        {
            program();
        }
    }
    before_main
};

/// The program: `do:` and a command, then its arguments.
fn program() -> ! {
    let args: Vec<String> = std::env::args().collect();
    let at = 1;
    let arg = |i: usize| args[at + i].as_str();
    print!("{MARK}");
    io::stdout().flush().unwrap();
    match &arg(0)[3..] {
        "nothing" => {}
        "describe" => describe(Path::new(arg(1))),
        "attack" => attack(
            Path::new(arg(1)),
            arg(2),
            Path::new(arg(3)),
            arg(4),
            number(arg(5)),
        ),
        "exec" => {
            // What is not a program it was given, and is, though not one it
            // may execute.
            for path in ["/bin/sh", "/usr/bin/env", arg(1)] {
                let path = CString::new(path).unwrap();
                attempt("exec", || {
                    let argv = [path.as_ptr(), std::ptr::null()];
                    call(unsafe { libc::execv(path.as_ptr(), argv.as_ptr()) }.into())
                });
            }
        }
        "loader" => {
            let args: Vec<CString> = args[at + 1..]
                .iter()
                .map(|a| CString::new(a.as_str()).unwrap())
                .collect();
            let mut argv: Vec<_> = args.iter().map(|a| a.as_ptr()).collect();
            argv.push(std::ptr::null());
            unsafe { libc::execv(argv[0], argv.as_ptr()) };
            panic!("{}", io::Error::last_os_error());
        }
        "calls" => every_call(),
        "limits" => {
            for (name, which) in LIMITS {
                let mut l = std::mem::MaybeUninit::<libc::rlimit64>::uninit();
                let l = unsafe {
                    call(libc::prlimit64(0, *which, std::ptr::null(), l.as_mut_ptr()).into())
                        .unwrap();
                    l.assume_init()
                };
                // A second for the kernel to say why.
                let first = l.rlim_max - u64::from(*name == "cpu");
                assert_eq!(l.rlim_cur, first);
                println!("{name}={}", l.rlim_max);
            }
        }
        "learn" => {
            let path = CString::new(arg(1)).unwrap();
            attempt("size", || unsafe {
                let mut s = std::mem::zeroed::<libc::stat>();
                call(libc::stat(path.as_ptr(), &mut s).into())
            });
            let exists = |p: &CString| call(unsafe { libc::access(p.as_ptr(), libc::F_OK) }.into());
            attempt("exists", || exists(&path));
            attempt("exists-not", || exists(&c"/no/such/file".to_owned()));
            attempt("there", || File::open(arg(1)));
            attempt("not-there", || File::open("/no/such/file"));
        }
        "poor" => {
            // Not confined: this is Duet where the administrator allows
            // less than the program would get.
            for (which, most) in [
                (libc::RLIMIT_CORE, 0),
                (libc::RLIMIT_CPU, 100),
                (libc::RLIMIT_AS, 900 << 20),
            ] {
                let l = libc::rlimit {
                    rlim_cur: most,
                    rlim_max: most,
                };
                call(unsafe { libc::setrlimit(which, &l) }.into()).unwrap();
            }
            print!("{}", output(&["do:limits"]));
        }
        "crowd" => {
            // Not confined either.
            let run = || try_run(&["do:cling"], u64::MAX, Limits::default());
            let mut all: Vec<_> = (0..MOST_AT_ONCE).map(|_| run().unwrap()).collect();
            println!("one-more={}", matches!(run(), Err(StartError::Busy)));
            all.pop();
            println!("after-one={}", run().is_ok());
        }
        "unread" => {
            // Nor this.
            let run = || try_run(&["do:nothing"], u64::MAX, Limits::default());
            let mut all: Vec<_> = (0..MOST_AT_ONCE).map(|_| run().unwrap()).collect();
            all.iter().for_each(|o| gone(o.pid()));
            println!("one-more={}", matches!(run(), Err(StartError::Busy)));
            let _ = all[0].read_to_end(&mut Vec::new());
            println!("after-reading={}", run().is_ok());
            drop(all.pop());
            println!("after-dropping={}", run().is_ok());
        }
        "drip" => loop {
            put(1);
            std::thread::sleep(Duration::from_millis(50));
        },
        "take-back" => {
            let mut own = File::open("/proc/self/fd/1").unwrap();
            loop {
                put(1);
                // Waits for a byte if the reader was faster: then nobody
                // moves any more.
                own.read_exact(&mut [0]).unwrap();
            }
        }
        "put" => {
            put(number(arg(1)) as usize);
            std::process::exit(number(arg(2)));
        }
        "flood" => loop {
            put(65536);
        },
        "put-and-hang" => {
            put(number(arg(1)) as usize);
            sleep_forever();
        }
        "close-and-hang" => {
            put(number(arg(1)) as usize);
            unsafe { libc::close(1) };
            sleep_forever();
        }
        "spin" => loop {
            std::hint::spin_loop();
        },
        "spin-on" => unsafe {
            libc::signal(libc::SIGXCPU, libc::SIG_IGN);
            loop {
                std::hint::spin_loop();
            }
        },
        "deaf" => {
            // Not confined: this is Duet, started by one that ignores it.
            unsafe { libc::signal(libc::SIGXCPU, libc::SIG_IGN) };
            let limits = Limits {
                cpu: Duration::from_secs(2),
                ..Limits::default()
            };
            let (why, _) = ends(&["do:spin"], 10, limits);
            let RunError::TooLittle { status, .. } = why else {
                panic!("{why:?}");
            };
            println!("signal={}", status.signal().unwrap());
        }
        "eat" => {
            let mut all = Vec::new();
            loop {
                all.push(vec![1u8; 16 << 20]);
            }
        }
        #[cfg(target_arch = "x86_64")]
        "old-calls" => {
            // getpid of 32-bit programs, whose numbers mean other things.
            let mut r: i64 = 20;
            unsafe { std::arch::asm!("int 0x80", inout("rax") r) };
            println!("{r}");
        }
        "cling" => {
            unsafe {
                libc::prctl(libc::PR_SET_PDEATHSIG, 0);
                libc::setsid();
                for s in 1..32 {
                    libc::signal(s, libc::SIG_IGN);
                }
            }
            put(1);
            sleep_forever();
        }
        "parent" => {
            // Not confined: this is Duet, about to be killed.
            let mut o = run(&["do:cling"], u64::MAX, Limits::default());
            wait_for_mark(&mut o);
            o.read_exact(&mut [0u8; 1]).unwrap();
            println!("{}", o.pid());
            sleep_forever();
        }
        other => panic!("{other}?"),
    }
    io::stdout().flush().unwrap();
    std::process::exit(0);
}

// ------------------------------------------------------------- outside

fn me() -> Tool {
    Tool::at(&std::env::current_exe().unwrap()).unwrap()
}

fn archive() -> File {
    let mut f = tempfile::tempfile().unwrap();
    f.write_all(ARCHIVE).unwrap();
    f
}

/// Starts this program confined. `<archive>` stands for its path.
fn try_run(args: &[&str], size: u64, limits: Limits) -> Result<Output, StartError> {
    let args: Vec<Arg> = args
        .iter()
        .map(|a| match *a {
            "<archive>" => Arg::Archive,
            a => Arg::Text(String::leak(a.to_string())),
        })
        .collect();
    start(&me(), &args, &archive(), size, limits)
}

fn run(args: &[&str], size: u64, limits: Limits) -> Output {
    try_run(args, size, limits).unwrap_or_else(|e| panic!("{e}"))
}

/// Skips the mark; how much that was.
fn wait_for_mark(o: &mut impl Read) -> u64 {
    let mut seen = Vec::new();
    while !seen.ends_with(MARK.as_bytes()) {
        let mut b = [0u8; 1];
        o.read_exact(&mut b).unwrap();
        seen.push(b[0]);
    }
    seen.len() as u64
}

/// What comes before a program's own output, for sizes that have to be exact.
fn preamble() -> u64 {
    wait_for_mark(&mut run(&["do:nothing"], u64::MAX, Limits::default()))
}

/// More than any of these runs writes, and no danger to the machine.
const PLENTY: u64 = 1 << 26;

/// All a confined run prints, however much that is.
fn output(args: &[&str]) -> String {
    let mut o = run(args, PLENTY, Limits::default());
    wait_for_mark(&mut o);
    let mut all = Vec::new();
    let e = o.read_to_end(&mut all).unwrap_err();
    match RunError::of(&e) {
        Some(RunError::TooLittle { status, .. }) if status.success() => {}
        other => panic!("{other:?}: {}", String::from_utf8_lossy(&all)),
    }
    String::from_utf8(all).unwrap()
}

/// The same without confinement.
fn unconfined(args: &[&str]) -> String {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(args)
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    text.split_once(MARK).unwrap().1.to_string()
}

fn results(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// Files and servers for the program to go for: a stand-in for the user's
/// home, `.ssh` and all. The tests never look at the real one.
struct Place {
    dir: tempfile::TempDir,
    port: String,
    name: String,
    _listeners: (TcpListener, UnixListener, UnixListener),
}

impl Place {
    fn new() -> Place {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir(p.join(".ssh")).unwrap();
        fs::write(p.join(".ssh/id"), "secret").unwrap();
        fs::write(p.join("victim"), "whole").unwrap();
        fs::write(p.join("other"), "here").unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port().to_string();
        let name = format!("duet-sandbox-{}-{port}", std::process::id());
        let address = SocketAddr::from_abstract_name(&name).unwrap();
        let listeners = (
            tcp,
            UnixListener::bind(p.join("socket")).unwrap(),
            UnixListener::bind_addr(&address).unwrap(),
        );
        Place {
            port,
            name,
            _listeners: listeners,
            dir,
        }
    }

    fn files(&self) -> Vec<(PathBuf, u32, u64)> {
        let mut all: Vec<_> = fs::read_dir(self.dir.path())
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let m = e.metadata().unwrap();
                (e.path(), m.permissions().mode(), m.len())
            })
            .collect();
        all.sort();
        all
    }
}

/// Waits until process `pid` has ended.
fn gone(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        // `state` follows the name in parentheses; Z is one nobody reaped.
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let state = stat.rsplit_once(") ").map_or("Z", |s| &s.1[..1]);
        if state == "Z" || state == "X" {
            return;
        }
        assert!(Instant::now() < deadline, "{pid} still runs: {stat}");
        std::thread::yield_now();
    }
}

#[test]
fn a_hostile_program_gets_at_nothing() {
    let attack = |p: &Place, archive: &str, run: &dyn Fn(&[&str]) -> String| {
        let dir = p.dir.path().to_str().unwrap();
        let me = std::process::id().to_string();
        let text = run(&["do:attack", dir, &p.port, archive, &p.name, &me]);
        results(&text)
    };
    let place = Place::new();
    let before = place.files();
    let inside = attack(&place, "<archive>", &output);
    assert_eq!(place.files(), before, "nothing was touched");
    assert_eq!(fs::read(place.dir.path().join("victim")).unwrap(), b"whole");

    // Outside, the same attempts work, so it is the sandbox that fails them.
    let place = Place::new();
    let own = place.dir.path().join("archive");
    fs::write(&own, ARCHIVE).unwrap();
    let outside = attack(&place, own.to_str().unwrap(), &unconfined);
    assert_eq!(
        inside.keys().collect::<Vec<_>>(),
        outside.keys().collect::<Vec<_>>()
    );
    for (name, how) in &outside {
        if !name.starts_with("call-") {
            assert_eq!(how, "ok", "{name} outside: a test that proves nothing");
        }
    }

    let (eacces, enosys) = (libc::EACCES.to_string(), libc::ENOSYS.to_string());
    for (name, how) in &inside {
        if name.starts_with("call-") {
            assert_eq!(how, &enosys, "{name}");
        } else {
            assert!(how == &eacces || how == &enosys, "{name}: {how}");
        }
    }
    assert!(inside.len() > 50, "{}", inside.len());
    // Which layer it was. Landlock's first version leaves these open, so on
    // an old kernel the list of system calls is all there is.
    for name in [
        "truncate",
        "chmod",
        "utimes",
        "tcp",
        "udp",
        "unix",
        "abstract",
        "signal",
        "death-signal",
    ] {
        assert_eq!(inside[name], enosys, "{name}");
    }
    for (name, how) in &inside {
        // Whatever could change a file, also in ways old kernels allow.
        let changes = ["open-", "old-open-", "create", "append", "write-"];
        if changes.iter().any(|c| name.starts_with(c)) {
            assert_eq!(how, &enosys, "{name}");
        }
    }
    for name in ["thread", "fork", "access", "readlink"] {
        assert_eq!(inside[name], enosys, "{name}");
    }
    // And these the list allows: Landlock decides by the file.
    for name in ["read-secret", "read-parent", "read-device"] {
        assert_eq!(inside[name], eacces, "{name}");
    }
}

#[test]
fn every_other_call_does_not_exist() {
    let text = output(&["do:calls"]);
    assert_eq!(
        text,
        format!("tried={}\n", 4096 - ALLOWED.len() - DEADLY.len())
    );
}

/// Even one that has the archive open for writing here.
#[test]
fn the_archive_stays_whole() {
    let mut file = archive();
    let place = Place::new();
    let args = ["do:attack", place.dir.path().to_str().unwrap(), "1"];
    let parent = std::process::id().to_string();
    let args: Vec<Arg> = args
        .iter()
        .map(|a| Arg::Text(String::leak(a.to_string())))
        .chain([Arg::Archive, Arg::Text("x")])
        .chain([Arg::Text(String::leak(parent))])
        .collect();
    let mut o = start(&me(), &args, &file, PLENTY, Limits::default()).unwrap();
    let mut text = Vec::new();
    o.read_to_end(&mut text).unwrap_err();
    assert!(String::from_utf8(text).unwrap().contains("open-truncate="));
    let mut now = Vec::new();
    io::Seek::rewind(&mut file).unwrap();
    file.read_to_end(&mut now).unwrap();
    assert_eq!(now, ARCHIVE);
}

fn loader() -> &'static str {
    let known = ["/lib64/ld-linux-x86-64.so.2", "/lib/ld-linux-aarch64.so.1"];
    known.into_iter().find(|p| Path::new(p).exists()).unwrap()
}

/// The dynamic loader is a program it may execute, and that runs any other
/// it can read. Which is confined like the first.
#[test]
fn through_the_loader_it_is_still_confined() {
    let place = Place::new();
    let before = place.files();
    let me = std::env::current_exe().unwrap();
    let again = |archive: &[&str]| {
        let args: Vec<&str> = ["do:loader", loader(), me.to_str().unwrap()]
            .into_iter()
            .chain(archive.iter().copied())
            .collect();
        let text = output(&args);
        results(text.rsplit_once(MARK).expect("it ran").1)
    };
    let dir = place.dir.path().to_str().unwrap();
    let parent = std::process::id().to_string();
    let r = again(&["do:attack", dir, &place.port, "/dev/null", "x", &parent]);
    assert!(r.len() > 50);
    assert!(r.iter().all(|(_, how)| how != "ok"), "{r:?}");
    assert_eq!(place.files(), before);

    // Not what it can't read, as ordinary programs are.
    let (why, _) = ends(
        &["do:loader", loader(), "/usr/bin/env"],
        10,
        Limits::default(),
    );
    assert!(
        matches!(why, RunError::TooLittle { status, .. } if !status.success()),
        "{why:?}"
    );
}

/// What the module says about what a program can still learn.
#[test]
fn what_it_can_learn_about_files() {
    let place = Place::new();
    let secret = place.dir.path().join(".ssh/id");
    let r = results(&output(&["do:learn", secret.to_str().unwrap()]));
    assert_eq!(r["size"], "ok");
    // No more than that says.
    assert_eq!(r["exists"], "ok");
    assert_eq!(r["exists-not"], libc::ENOENT.to_string());
    assert_eq!(r["there"], libc::EACCES.to_string());
    assert_eq!(r["not-there"], libc::ENOENT.to_string());
}

#[test]
fn limits_are_set_and_never_raised() {
    let r = results(&output(&["do:limits"]));
    let usual = [("core", "1"), ("cpu", "3600"), ("files", "0")];
    // Unless this machine already has less.
    let least = |name: &str, most: &str| {
        let (now, most): (u64, u64) = (r[name].parse().unwrap(), most.parse().unwrap());
        assert!(now <= most, "{name}: {now}");
    };
    usual.iter().for_each(|(name, most)| least(name, most));
    least("memory", &(1u64 << 30).to_string());
    let r = results(&unconfined(&["do:poor"]));
    assert_eq!((&*r["core"], &*r["cpu"]), ("0", "100"));
    assert_eq!(r["memory"], (900u64 << 20).to_string());
}

#[test]
fn only_so_many_run_at_once() {
    let r = results(&unconfined(&["do:crowd"]));
    assert_eq!((&*r["one-more"], &*r["after-one"]), ("true", "true"));
}

/// A run counts until somebody hears of its end, also when the program is
/// long gone: whoever gets an `Output` has to read or drop it.
#[test]
fn an_unread_run_keeps_its_place() {
    let r = results(&unconfined(&["do:unread"]));
    assert_eq!(r["one-more"], "true");
    assert_eq!(
        (&*r["after-reading"], &*r["after-dropping"]),
        ("true", "true")
    );
}

/// Of its memory, nothing would be in a core dump: where the limit on dumps
/// is a hard 0, the kernel still offers them to a dump handler.
#[test]
fn a_dump_would_hold_no_memory() {
    let filter = |pid: &str| {
        let text = fs::read_to_string(format!("/proc/{pid}/coredump_filter")).unwrap();
        u32::from_str_radix(text.trim(), 16).unwrap()
    };
    assert_ne!(filter("self"), 0, "or this proves nothing");
    let mut o = run(&["do:cling"], u64::MAX, Limits::default());
    wait_for_mark(&mut o);
    assert_eq!(filter(&o.pid().to_string()), 0);
}

/// More descriptors than the program may have do not get in the way.
#[test]
fn a_duet_with_many_open_files_can_still_start_it() {
    let _many: Vec<_> = (0..100).map(|_| File::open("/dev/null").unwrap()).collect();
    output(&["do:nothing"]);
}

#[test]
fn a_program_that_dawdles_is_killed() {
    let limits = Limits {
        silence: Duration::from_millis(700),
        ..Limits::default()
    };
    let (why, got) = ends(&["do:drip"], 1_000_000, limits);
    assert_eq!(why, RunError::Silent);
    // 700 ms at one byte every 50.
    assert!((1..20).contains(&got), "{got}");
    // One that takes back what it wrote, be it the mark.
    let mut o = run(&["do:take-back"], 1_000_000, limits);
    let e = o.read_to_end(&mut Vec::new()).unwrap_err();
    assert_eq!(RunError::of(&e), Some(RunError::Silent));
    gone(o.pid());
}

/// Programs in places it may not read, and in one where it may.
#[test]
fn it_cannot_execute_other_programs_directly() {
    // One in a readable place, if there is one.
    let lib = ["/usr/lib/7zip/7z", "/usr/lib/p7zip/7z", "/usr/bin/true"];
    let lib = lib.iter().find(|p| Path::new(p).exists()).unwrap();
    let text = output(&["do:exec", lib]);
    let denied = format!("exec={}\n", libc::EACCES);
    assert_eq!(text, denied.repeat(3));
}

#[test]
fn it_starts_with_the_archive_and_nothing_else() {
    // Something a C library left open for children to inherit.
    let leaked = unsafe { libc::open(c"/etc/passwd".as_ptr(), libc::O_RDONLY) };
    assert!(leaked >= 0);
    let leaked = unsafe { OwnedFd::from_raw_fd(leaked) };
    assert!(std::env::vars_os().count() > 1);
    let r = results(&output(&["do:describe", "<archive>"]));
    drop(leaked);
    assert_eq!(r["archive"].as_bytes(), ARCHIVE);
    assert_eq!(r["env"], r#"[("LC_CTYPE", "C.UTF-8")]"#);
    assert_eq!(r["cwd"], "/");
    let open: Vec<&str> = r["open"].trim_matches(['[', ']']).split(", ").collect();
    assert_eq!(open[..3], ["0", "1", "2"]);
    assert_eq!(open.len(), 4, "{open:?}");
}

#[test]
fn a_run_that_does_what_it_should() {
    let size = preamble() + 300_000;
    let mut o = run(&["do:put", "300000", "0"], size, Limits::default());
    wait_for_mark(&mut o);
    let mut all = Vec::new();
    o.read_to_end(&mut all).unwrap();
    assert_eq!(all, vec![b'x'; 300_000]);
    assert_eq!(o.read(&mut [0; 9]).unwrap(), 0);
    gone(o.pid());
}

/// What a run of `args` ends with, how much it gave, and that nothing is
/// left of it.
fn ends(args: &[&str], size: u64, limits: Limits) -> (RunError, u64) {
    let mut o = run(args, preamble() + size, limits);
    wait_for_mark(&mut o);
    let mut all = Vec::new();
    let e = o.read_to_end(&mut all).unwrap_err();
    let why = RunError::of(&e).unwrap_or_else(|| panic!("{e}"));
    // And again, not a clean end.
    assert_eq!(RunError::of(&o.read(&mut [0; 9]).unwrap_err()), Some(why));
    gone(o.pid());
    (why, all.len() as u64)
}

#[test]
fn a_program_that_lies_about_success_is_found_out() {
    let (why, got) = ends(&["do:put", "1000", "0"], 5000, Limits::default());
    assert!(
        matches!(why, RunError::TooLittle { status, .. } if status.success()),
        "{why:?}"
    );
    assert_eq!(got, 1000);
    let (why, got) = ends(&["do:put", "1000", "3"], 1000, Limits::default());
    assert!(
        matches!(why, RunError::Failed(s) if s.code() == Some(3)),
        "{why:?}"
    );
    assert_eq!(got, 1000);
    let (why, _) = ends(&["do:put", "1001", "0"], 1000, Limits::default());
    assert_eq!(why, RunError::TooMuch);
}

#[test]
fn a_flood_ends_at_the_expected_size() {
    let (why, got) = ends(&["do:flood"], 1_000_000, Limits::default());
    assert_eq!((why, got), (RunError::TooMuch, 1_000_000));
}

#[test]
fn a_program_that_hangs_is_killed() {
    let limits = Limits {
        silence: Duration::from_millis(700),
        ..Limits::default()
    };
    // Before its output, in the middle, after all of it, and after closing
    // it as if done.
    for (args, size, gets) in [
        (["do:put-and-hang", "0"], 10, 0),
        (["do:put-and-hang", "7"], 10, 7),
        (["do:put-and-hang", "10"], 10, 10),
        (["do:close-and-hang", "10"], 10, 10),
    ] {
        let begun = Instant::now();
        assert_eq!(ends(&args, size, limits), (RunError::Silent, gets));
        assert!(begun.elapsed() < Duration::from_secs(20));
    }
}

/// One that nobody waits for any more is not given that time.
#[test]
fn a_program_that_hangs_without_a_reader() {
    for args in [["do:put-and-hang", "10"], ["do:close-and-hang", "10"]] {
        let mut o = run(&args, preamble() + 10, Limits::default());
        wait_for_mark(&mut o);
        o.read_exact(&mut [0; 10]).unwrap();
        let begun = Instant::now();
        let asked = std::cell::Cell::new(0);
        let wanted = || {
            asked.set(asked.get() + 1);
            asked.get() < 3
        };
        let e = o.read_while(&mut [0; 1], &wanted).unwrap_err();
        assert_eq!(RunError::of(&e), Some(RunError::Stopped));
        assert!(begun.elapsed() < Duration::from_secs(20));
        gone(o.pid());
    }
}

/// By the kernel, for want of memory, or by a user.
#[test]
fn a_program_that_somebody_else_kills() {
    for (put, left) in [("0", 10), ("7", 3), ("10", 0)] {
        let mut o = run(
            &["do:put-and-hang", put],
            preamble() + 10,
            Limits::default(),
        );
        wait_for_mark(&mut o);
        o.read_exact(&mut vec![0; 10 - left]).unwrap();
        call(unsafe { libc::kill(o.pid().cast_signed(), libc::SIGKILL) }.into()).unwrap();
        let e = o.read(&mut [0; 9]).unwrap_err();
        let why = RunError::of(&e).unwrap();
        if left == 0 {
            // It had given all it should.
            assert!(matches!(why, RunError::Failed(_)), "{why:?}");
        } else {
            assert_eq!(why, RunError::Killed);
            assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        }
        gone(o.pid());
    }
}

#[test]
fn memory_and_time_are_limited() {
    let limits = Limits {
        cpu: Duration::from_secs(2),
        ..Limits::default()
    };
    let by = |why| match why {
        RunError::TooLittle { status, .. } if !status.core_dumped() => status.signal(),
        _ => None,
    };
    let died = |why| by(why).is_some();
    let (why, _) = ends(&["do:spin"], 10, limits);
    // Not `SIGKILL`: that is somebody else.
    assert_eq!(by(why), Some(libc::SIGXCPU), "{why:?}");
    let r = results(&unconfined(&["do:deaf"]));
    assert_eq!(r["signal"], libc::SIGXCPU.to_string());
    // One that will not hear it is ended all the same.
    let (why, _) = ends(&["do:spin-on"], 10, limits);
    assert_eq!(why, RunError::Killed);
    let (why, _) = ends(&["do:eat"], 10, Limits::default());
    assert!(died(why), "{why:?}");
}

#[cfg(target_arch = "x86_64")]
#[test]
fn another_architectures_calls_kill_it() {
    let (why, got) = ends(&["do:old-calls"], 10, Limits::default());
    assert!(
        matches!(why, RunError::TooLittle { status, .. } if status.signal().is_some()),
        "{why:?}"
    );
    assert_eq!(got, 0);
}

#[test]
fn it_ends_with_its_reader() {
    // Dropped.
    let mut o = run(&["do:cling"], u64::MAX, Limits::default());
    wait_for_mark(&mut o);
    let pid = o.pid();
    drop(o);
    gone(pid);

    // Dropped while something could still stop it.
    let mut o = run(&["do:cling"], u64::MAX, Limits::default());
    wait_for_mark(&mut o);
    let (pid, stopper) = (o.pid(), o.stopper());
    drop(o);
    gone(pid);
    // No longer of any use, and harmless.
    stopper.stop();

    // Stopped from another thread, while a read waits.
    let mut o = run(&["do:cling"], u64::MAX, Limits::default());
    wait_for_mark(&mut o);
    o.read_exact(&mut [0; 1]).unwrap();
    let stopper = o.stopper();
    let stopping = std::thread::spawn(move || stopper.stop());
    let e = o.read(&mut [0; 1]).unwrap_err();
    assert_eq!(RunError::of(&e), Some(RunError::Stopped));
    stopping.join().unwrap();
    gone(o.pid());
}

/// The program tries to stay: it asks not to be told of its parent's end,
/// leaves the session, ignores all signals.
#[test]
fn it_does_not_outlive_duet() {
    let mut duet = Command::new(std::env::current_exe().unwrap())
        .arg("do:parent")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = duet.stdout.take().unwrap();
    wait_for_mark(&mut out);
    let mut pid = String::new();
    while !pid.ends_with('\n') {
        let mut b = [0u8; 1];
        out.read_exact(&mut b).unwrap();
        pid.push(b[0].into());
    }
    let pid = pid.trim().parse().unwrap();
    assert!(Path::new(&format!("/proc/{pid}")).exists());
    // As a crash would: no destructor runs.
    duet.kill().unwrap();
    duet.wait().unwrap();
    gone(pid);
}

/// Runs `f` where the system call `number` does not exist.
fn without(number: libc::c_long, f: impl FnOnce() + Send + 'static) {
    failing(number, Vec::new(), libc::ENOSYS, f);
}

/// Runs `f` where the system call `number` fails with `errno`, always or as
/// `rules` say.
fn failing(
    number: libc::c_long,
    rules: Vec<seccompiler::SeccompRule>,
    errno: i32,
    f: impl FnOnce() + Send + 'static,
) {
    use seccompiler::{BpfProgram, SeccompAction, SeccompFilter, TargetArch};
    let filter: BpfProgram = SeccompFilter::new(
        [(number, rules)].into(),
        SeccompAction::Allow,
        SeccompAction::Errno(errno as u32),
        TargetArch::try_from(std::env::consts::ARCH).unwrap(),
    )
    .unwrap()
    .try_into()
    .unwrap();
    // The filter holds for this thread and those it starts.
    std::thread::spawn(move || {
        seccompiler::apply_filter(&filter).unwrap();
        f();
    })
    .join()
    .unwrap();
}

#[test]
fn without_a_sandbox_nothing_is_run() {
    assert!(available());
    without(libc::SYS_landlock_create_ruleset, || {
        assert!(!available());
        let e = try_run(&["do:nothing"], 10, Limits::default()).unwrap_err();
        assert!(matches!(e, StartError::NoSandbox), "{e:?}");
        assert!(e.to_string().contains("Landlock"), "{e}");
    });
    // Any of the steps in the child failing ends it before the program.
    for number in [
        libc::SYS_landlock_restrict_self,
        libc::SYS_seccomp,
        libc::SYS_close_range,
        libc::SYS_prlimit64,
    ] {
        without(number, || {
            let e = try_run(&["do:nothing"], 10, Limits::default()).unwrap_err();
            assert!(matches!(e, StartError::NoSandbox), "{e:?}");
        });
    }
    // Emptying core dumps, known by how the file is opened: other files are
    // opened for writing on the way too.
    use seccompiler::{SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompRule};
    let flags = (libc::O_ACCMODE | libc::O_NOFOLLOW) as u64;
    let ours = (libc::O_WRONLY | libc::O_NOFOLLOW) as u64;
    let op = SeccompCmpOp::MaskedEq(flags);
    let ours = SeccompCondition::new(2, SeccompCmpArgLen::Dword, op, ours).unwrap();
    let rule = SeccompRule::new(vec![ours]).unwrap();
    failing(libc::SYS_openat, vec![rule], libc::EACCES, || {
        let e = try_run(&["do:nothing"], 10, Limits::default()).unwrap_err();
        assert!(matches!(e, StartError::NoSandbox), "{e:?}");
    });
}

/// Being short of something is not being without Landlock, and neither is a
/// program that does not start.
#[test]
fn other_causes_keep_their_names() {
    use seccompiler::{SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompRule};
    // Creating one, that is; asking for the version has a flag, and fails
    // only where there is no Landlock.
    let no_flags = SeccompCondition::new(2, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, 0).unwrap();
    let creating = vec![SeccompRule::new(vec![no_flags]).unwrap()];
    for (number, rules, errno) in [
        (libc::SYS_landlock_create_ruleset, creating, libc::EMFILE),
        (libc::SYS_landlock_add_rule, vec![], libc::ENOMEM),
        (libc::SYS_landlock_restrict_self, vec![], libc::ENOMEM),
        (libc::SYS_execve, vec![], libc::ENOEXEC),
    ] {
        failing(number, rules, errno, move || {
            let e = try_run(&["do:nothing"], 10, Limits::default()).unwrap_err();
            assert!(matches!(e, StartError::Io(_)), "{number}: {e:?}");
            assert!(!e.to_string().contains("Landlock"), "{e}");
            assert!(available());
        });
    }
}

#[test]
fn a_clean_end_is_noticed_without_pidfd() {
    let size = preamble() + 1000;
    without(libc::SYS_pidfd_open, move || {
        let mut o = run(&["do:put", "1000", "0"], size, Limits::default());
        wait_for_mark(&mut o);
        assert_eq!(o.read_to_end(&mut Vec::new()).unwrap(), 1000);
        gone(o.pid());
        let limits = Limits {
            silence: Duration::from_millis(700),
            ..Limits::default()
        };
        let mut o = run(&["do:close-and-hang", "1000"], size, limits);
        wait_for_mark(&mut o);
        let e = o.read_to_end(&mut Vec::new()).unwrap_err();
        assert_eq!(RunError::of(&e), Some(RunError::Silent));
        gone(o.pid());
    });
}

#[cfg(debug_assertions)]
#[test]
fn the_ui_thread_is_kept_away() {
    let calls: [fn(); 4] = [
        || drop(Tool::find(&["x"])),
        || drop(Tool::at(Path::new("/x"))),
        || assert!(available()),
        || drop(try_run(&[], 0, Limits::default())),
    ];
    for call in calls {
        let ended = std::thread::spawn(move || {
            duet_vfs::local::mark_ui_thread();
            call();
        });
        assert!(ended.join().is_err());
    }
}

#[test]
fn programs_are_found_or_not() {
    let e = Tool::find(&["duet-no-such-program", "/no/such/program"]).unwrap_err();
    assert!(matches!(e, StartError::NoTool));
    assert!(!e.to_string().contains("Landlock"), "a different message");
    assert_ne!(e.to_string(), StartError::NoSandbox.to_string());
    let here = std::env::current_exe().unwrap();
    let found = Tool::find(&["duet-no-such-program", here.to_str().unwrap()]).unwrap();
    assert_eq!(found.path(), here.canonicalize().unwrap());

    // Scripts, data, damaged programs.
    let dir = tempfile::tempdir().unwrap();
    let whole = fs::read(&here).unwrap();
    let mut huge = whole[..4096].to_vec();
    huge[32..40].fill(0xff);
    let mut many = whole[..64].to_vec();
    many[56..58].fill(0xff);
    for (name, bytes, mode) in [
        ("script", &b"#!/bin/sh\nexec true\n"[..], 0o755),
        ("empty", b"", 0o755),
        ("not-executable", &whole, 0o644),
        ("table-outside", &huge, 0o755),
        ("cut", &many, 0o755),
    ] {
        let path = dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert!(Tool::at(&path).is_err(), "{name}");
    }
    assert!(Tool::at(dir.path()).is_err());
    // A pipe nobody writes to: not waited for.
    let pipe = dir.path().join("unrar");
    let name = c(&pipe);
    call(unsafe { libc::mkfifo(name.as_ptr(), 0o755) }.into()).unwrap();
    assert!(Tool::at(&pipe).is_err());
}

#[test]
fn only_a_regular_file_is_handed_over() {
    let fifo = tempfile::tempdir().unwrap();
    let dir = File::open(fifo.path()).unwrap();
    assert!(start(&me(), &[], &dir, 0, Limits::default()).is_err());
    let null = File::open("/dev/null").unwrap();
    assert!(null.as_raw_fd() > 2);
    assert!(start(&me(), &[], &null, 0, Limits::default()).is_err());
}

/// Memory as a file, with the given seals and mode.
fn in_memory(content: &[u8], seals: libc::c_int, mode: u32) -> File {
    let fd = unsafe { libc::memfd_create(c"archive".as_ptr(), libc::MFD_ALLOW_SEALING) };
    let mut file = unsafe { File::from_raw_fd(call(fd.into()).unwrap() as i32) };
    file.write_all(content).unwrap();
    file.set_permissions(fs::Permissions::from_mode(mode))
        .unwrap();
    call(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) }.into()).unwrap();
    file
}

const SEALED: libc::c_int =
    libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;

fn output_for(args: &[Arg], archive: &File) -> String {
    let mut o = start(&me(), args, archive, PLENTY, Limits::default()).unwrap();
    wait_for_mark(&mut o);
    let mut text = Vec::new();
    o.read_to_end(&mut text).unwrap_err();
    String::from_utf8(text).unwrap()
}

/// Landlock has no say in what no path leads to. An archive that is such a
/// file is as safe all the same, and nothing else is less so.
#[test]
fn an_archive_in_memory() {
    let file = in_memory(ARCHIVE, SEALED, 0o400);
    let text = output_for(&[Arg::Text("do:describe"), Arg::Archive], &file);
    assert!(text.contains("archive=the archive's bytes"), "{text}");

    let place = Place::new();
    let before = place.files();
    let leak = |s: String| Arg::Text(String::leak(s));
    let args = [
        Arg::Text("do:attack"),
        leak(place.dir.path().to_str().unwrap().into()),
        leak(place.port.clone()),
        Arg::Archive,
        leak(place.name.clone()),
        leak(std::process::id().to_string()),
    ];
    let r = results(&output_for(&args, &file));
    assert!(r.len() > 50);
    let refused = [libc::EACCES.to_string(), libc::ENOSYS.to_string()];
    for (name, how) in &r {
        assert!(refused.contains(how), "{name}: {how}");
    }
    assert_eq!(place.files(), before);
    assert_eq!(file.metadata().unwrap().len(), ARCHIVE.len() as u64);

    // Nor is it a program to it, whatever is in it.
    let program = fs::read(std::env::current_exe().unwrap()).unwrap();
    let file = in_memory(&program, SEALED, 0o400);
    let text = output_for(&[Arg::Text("do:exec"), Arg::Archive], &file);
    let eacces = format!("exec={}\n", libc::EACCES);
    assert_eq!(text, eacces.repeat(3));
}

/// One that could be changed or run is not handed over.
#[test]
fn memory_has_to_be_sealed() {
    let args = [Arg::Text("do:describe"), Arg::Archive];
    for (seals, mode) in [
        (0, 0o400),
        (SEALED & !libc::F_SEAL_WRITE, 0o400),
        (SEALED & !libc::F_SEAL_GROW, 0o400),
        (SEALED & !libc::F_SEAL_SHRINK, 0o400),
        (SEALED & !libc::F_SEAL_SEAL, 0o400),
        (SEALED, 0o500),
    ] {
        let file = in_memory(ARCHIVE, seals, mode);
        let r = start(&me(), &args, &file, PLENTY, Limits::default());
        assert!(r.is_err(), "{seals:x} {mode:o}");
    }
}

/// A reader that looks away now and then waits no longer in all.
#[test]
fn waiting_in_pieces() {
    let limits = Limits {
        silence: Duration::from_millis(300),
        ..Limits::default()
    };
    let mut o = run(&["do:put-and-hang", "5"], PLENTY, limits);
    wait_for_mark(&mut o);
    while !o.wait(Duration::from_millis(10)).unwrap() {}
    o.read_exact(&mut [0; 5]).unwrap();
    let begun = Instant::now();
    let e = loop {
        match o.wait(Duration::from_millis(10)) {
            Ok(ready) => assert!(!ready),
            Err(e) => break e,
        }
    };
    assert_eq!(RunError::of(&e), Some(RunError::Silent));
    assert!(begun.elapsed() >= Duration::from_millis(100));
    // That was its end.
    assert!(o.read(&mut [0; 1]).is_err());
    // An end counts as something to read.
    let mut o = run(&["do:nothing"], PLENTY, Limits::default());
    wait_for_mark(&mut o);
    while !o.wait(Duration::from_millis(10)).unwrap() {}
    assert!(o.read(&mut [0; 1]).is_err());
}
