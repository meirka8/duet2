// SPDX-License-Identifier: MIT
//! The confinement of unpacking programs (`src/sandbox/`), tested from the
//! inside: this test program runs itself in it as [`the_program_itself`],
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

use duet_archive::sandbox::{Arg, Limits, Output, RunError, StartError, Tool, available, start};

const HERE: &[&str] = &[
    "the_program_itself",
    "--exact",
    "--nocapture",
    "--test-threads=1",
];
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

    // Other processes.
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
    println!(
        "thread={}",
        std::thread::spawn(|| 42).join().unwrap_or_default()
    );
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

/// Run as an ordinary test this does nothing. In the sandbox it is the
/// program: `do:` and a command, then its arguments.
#[test]
fn the_program_itself() {
    let args: Vec<String> = std::env::args().collect();
    let Some(at) = args.iter().position(|a| a.starts_with("do:")) else {
        return;
    };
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
        // Only looks: should the sandbox leak, nothing is lost.
        "list" => attempt("list", || fs::read_dir(arg(1))),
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
    let args: Vec<Arg> = HERE
        .iter()
        .chain(args)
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

/// Skips what the test harness prints; how much that was.
fn wait_for_mark(o: &mut impl Read) -> u64 {
    let mut seen = Vec::new();
    while !seen.ends_with(MARK.as_bytes()) {
        let mut b = [0u8; 1];
        o.read_exact(&mut b).unwrap();
        seen.push(b[0]);
    }
    seen.len() as u64
}

/// The harness's part of the output, for sizes that have to be exact.
fn preamble() -> u64 {
    wait_for_mark(&mut run(&["do:nothing"], u64::MAX, Limits::default()))
}

/// All a confined run prints, however much that is.
fn output(args: &[&str]) -> String {
    let mut o = run(args, u64::MAX, Limits::default());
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
        .args(HERE)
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

/// Files and servers for the program to go for.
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
    // And these the list allows: Landlock decides by the file.
    for name in ["read-secret", "read-parent", "create", "write-archive"] {
        assert_eq!(inside[name], eacces, "{name}");
    }
}

/// The real thing the attempts above stand for. Only listed: the attack
/// itself is for directories made for it.
#[test]
fn the_users_own_keys_are_out_of_reach() {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return;
    };
    let ssh = home.join(".ssh");
    if fs::read_dir(&ssh).is_err() {
        return;
    }
    let text = output(&["do:list", ssh.to_str().unwrap()]);
    assert_eq!(text, format!("list={}\n", libc::EACCES));
}

#[test]
fn it_cannot_become_another_program() {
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
    assert_eq!(r["thread"], "42");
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

#[test]
fn memory_and_time_are_limited() {
    let limits = Limits {
        cpu: Duration::from_secs(1),
        ..Limits::default()
    };
    let died = |why| match why {
        RunError::TooLittle { status, .. } => status.signal().is_some() && !status.core_dumped(),
        _ => false,
    };
    let (why, _) = ends(&["do:spin"], 10, limits);
    assert!(died(why), "{why:?}");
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
        .args(HERE)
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
    use seccompiler::{BpfProgram, SeccompAction, SeccompFilter, TargetArch};
    let filter: BpfProgram = SeccompFilter::new(
        [(number, Vec::new())].into(),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOSYS as u32),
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
            assert!(matches!(e, StartError::Io(_)), "{e:?}");
        });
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
