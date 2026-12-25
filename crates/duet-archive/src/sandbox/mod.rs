// SPDX-License-Identifier: MIT
//! Runs an installed unpacking program (`unrar`, `7z`, ...) on one
//! archive and gives its standard output, for formats Duet has no decoder
//! for (T-6.1.5, RAR).
//!
//! Such a program parses the archive in C or C++ and may be taken over by
//! it. So it is treated as hostile: it gets the archive, a pipe to write
//! to, and nothing else. In particular
//!
//! - it can read the archive, its own program file, the dynamic loader and
//!   the system's libraries, and the contents of no other file, directory or
//!   device (Landlock);
//! - it can create, change or empty no file, connect to nothing, start no
//!   process or thread, signal or trace none, and not undo any of this (a
//!   list of the system calls it may make; all others do not exist for it).
//!   It could turn itself into another program that is in a library
//!   directory, by way of the dynamic loader; that one is confined all the
//!   same;
//! - it starts with an empty environment, `/` as its directory, no
//!   descriptor but the archive and the pipe, and limits on memory and
//!   processor time ([`Limits`]), and at most [`MOST_AT_ONCE`] of them run;
//! - it is killed when its [`Output`] is dropped or stopped, when it is
//!   silent or slow for too long, when it writes more than it should, and by
//!   the kernel when Duet ends, however that happens.
//!
//! What it can still find out, and put into its output: which paths exist
//! (from how opening them fails), with that which processes run, and sizes
//! and times of files. Looking a path up also reaches the server of a network
//! mount or an automounter. None of it leaves Duet by itself.
//!
//! **Without all of this it is not run.** There is no weaker mode: a kernel
//! without Landlock gives [`StartError::NoSandbox`].
//!
//! What it writes and how it exits is the archive's word, not the
//! program's: callers check sizes and checksums against the headers they
//! parsed themselves, and pass no member name as an argument.
//!
//! **All of this blocks**, finding a program and asking the kernel too:
//! only call it on the blocking pool, never on the UI thread (checked in
//! debug builds). [`Stopper::stop`] and dropping an [`Output`] do not.

mod confine;

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, PipeWriter, Read};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Condvar, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use duet_vfs::local::assert_not_ui_thread;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::OFlags;
use rustix::process::{Pid, PidfdFlags, pidfd_open};

/// Why no program was started.
#[derive(Debug)]
pub enum StartError {
    /// The kernel cannot confine it, or is not allowed to (in a container).
    NoSandbox,
    /// None is installed.
    NoTool,
    /// [`MOST_AT_ONCE`] are running, and none ended while this one waited.
    Busy,
    Io(io::Error),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::NoSandbox => f.write_str(
                "Duet runs unpacking programs only when it can shut them off from your files, \
                 and this system doesn\u{2019}t offer that (Landlock or seccomp is missing, turned \
                 off or not allowed)",
            ),
            StartError::NoTool => f.write_str("no program that can unpack it is installed"),
            StartError::Busy => f.write_str(
                "too many archives are being unpacked at once. Try again when one is done",
            ),
            StartError::Io(e) => write!(f, "the unpacking program could not be started: {e}"),
        }
    }
}

impl std::error::Error for StartError {}

impl From<io::Error> for StartError {
    fn from(e: io::Error) -> Self {
        StartError::Io(e)
    }
}

/// How a run ended, if not well. Inside the [`io::Error`] of
/// [`Output::read`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunError {
    /// It wrote nothing or next to nothing, or did not exit, for
    /// [`Limits::silence`].
    Silent,
    /// It wrote more than it was asked for.
    TooMuch,
    /// It ended before it had written everything.
    TooLittle { got: u64, status: ExitStatus },
    /// It wrote as much as it should, and then reported a failure.
    Failed(ExitStatus),
    /// Something else ended it before it had written everything: the kernel,
    /// for want of memory, or a user.
    Killed,
    /// Stopped by a [`Stopper`], or no longer wanted.
    Stopped,
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Silent => f.write_str("the unpacking program stopped responding"),
            RunError::TooMuch => f.write_str("the unpacking program gave more data than expected"),
            RunError::TooLittle { got, status } => {
                write!(
                    f,
                    "the unpacking program ended after {got} bytes ({status})"
                )
            }
            RunError::Failed(status) => write!(f, "the unpacking program failed ({status})"),
            RunError::Killed => f.write_str(
                "the unpacking program was ended from outside, perhaps because memory was \
                 short. Try again",
            ),
            RunError::Stopped => f.write_str("the read was abandoned"),
        }
    }
}

impl std::error::Error for RunError {}

impl RunError {
    /// The `RunError` in `e`, if it is one.
    pub fn of(e: &io::Error) -> Option<RunError> {
        e.get_ref()?.downcast_ref().copied()
    }

    fn io(self) -> io::Error {
        let kind = match self {
            // What is worth another try.
            RunError::Silent | RunError::Killed => io::ErrorKind::TimedOut,
            // Not `Interrupted`: readers try again after that.
            RunError::Stopped => io::ErrorKind::ConnectionAborted,
            _ => io::ErrorKind::InvalidData,
        };
        io::Error::new(kind, self)
    }
}

/// A program that may be run.
#[derive(Debug, Clone)]
pub struct Tool {
    path: PathBuf,
    /// The dynamic loader it names; `None` for a static one.
    loader: Option<PathBuf>,
}

impl Tool {
    /// The first of `names` that is installed: absolute paths as they are,
    /// others in the directories of `$PATH` (absolute ones only). Blocking.
    pub fn find(names: &[&str]) -> Result<Tool, StartError> {
        assert_not_ui_thread();
        Tool::find_in(names, &std::env::var_os("PATH").unwrap_or_default())
    }

    fn find_in(names: &[&str], path: &OsStr) -> Result<Tool, StartError> {
        let dirs: Vec<PathBuf> = std::env::split_paths(path)
            .filter(|d| d.is_absolute())
            .collect();
        for name in names {
            // `join` with an absolute name is that name.
            let own = Path::new(name).is_absolute().then(|| PathBuf::from("/"));
            for dir in own
                .iter()
                .chain(own.is_none().then_some(&dirs).into_iter().flatten())
            {
                if let Ok(tool) = Tool::at(&dir.join(name)) {
                    return Ok(tool);
                }
            }
        }
        Err(StartError::NoTool)
    }

    /// The program at `path`. Scripts are refused: their interpreter would
    /// have to be allowed too. Blocking.
    pub fn at(path: &Path) -> io::Result<Tool> {
        assert_not_ui_thread();
        let path = path.canonicalize()?;
        // Not waiting for a writer, if it is a pipe.
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let loader = loader(&file)?;
        Ok(Tool { path, loader })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The dynamic loader the ELF program `file` names.
fn loader(file: &File) -> io::Result<Option<PathBuf>> {
    const PT_INTERP: u32 = 3;
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "not a 64-bit ELF program");
    let mut head = [0u8; 64];
    file.read_exact_at(&mut head, 0).map_err(|_| bad())?;
    // 64-bit, little-endian: what `confine` has a call list for.
    if !head.starts_with(b"\x7fELF\x02\x01") {
        return Err(bad());
    }
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    let u64_at = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().expect("8"));
    let table = u64_at(&head, 32);
    let (size, count) = (u64::from(u16_at(&head, 54)), u64::from(u16_at(&head, 56)));
    if size < 56 {
        return Err(bad());
    }
    for i in 0..count {
        let mut p = [0u8; 56];
        let at = table.checked_add(i * size).ok_or_else(bad)?;
        file.read_exact_at(&mut p, at)?;
        if p[..4] != PT_INTERP.to_le_bytes() {
            continue;
        }
        let len = u64_at(&p, 32);
        if !(2..=4096).contains(&len) {
            return Err(bad());
        }
        let mut name = vec![0u8; len as usize];
        file.read_exact_at(&mut name, u64_at(&p, 8))?;
        name.pop();
        use std::os::unix::ffi::OsStringExt;
        let name = PathBuf::from(OsString::from_vec(name));
        return if name.is_absolute() {
            Ok(Some(name))
        } else {
            Err(bad())
        };
    }
    Ok(None)
}

/// One argument of a run.
#[derive(Debug, Clone)]
pub enum Arg {
    /// Never text from the archive: a member name could be an option, a
    /// pattern or a list file to the program.
    Text(&'static str),
    /// A path the program can open the archive by.
    Archive,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// How long it may write nothing while output is being waited for. In a
    /// solid archive that includes unpacking everything before the member.
    /// Waiting uses this up and output refills it, one second for each
    /// [`RATE`] bytes: a byte now and then does not keep a program alive.
    pub silence: Duration,
    /// Address space: the program with its libraries, and its dictionary.
    pub memory: u64,
    /// Processor time. A net under `silence`, which does not run while
    /// nobody reads.
    pub cpu: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            silence: Duration::from_secs(60),
            memory: 1 << 30,
            cpu: Duration::from_secs(3600),
        }
    }
}

/// Bytes per second below which a program counts as (partly) silent.
pub const RATE: u64 = 4096;

/// Programs running at the same time. Each may take [`Limits::memory`].
pub const MOST_AT_ONCE: usize = 4;

/// And how many of them may work for background mounts (a search): one for
/// an archive, one for the archive that it is in.
pub const BACKGROUND_AT_ONCE: usize = 2;

/// How often a read that waits asks whether it is still wanted.
pub const LOOK: Duration = Duration::from_millis(100);

/// How long [`start`] waits for one of the others to end.
const TURN: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct Running {
    all: usize,
    background: usize,
}

impl Running {
    fn has_room(&self, background: bool) -> bool {
        self.all < MOST_AT_ONCE && !(background && self.background >= BACKGROUND_AT_ONCE)
    }
}

static RUNNING: Mutex<Running> = Mutex::new(Running {
    all: 0,
    background: 0,
});
static ENDED: Condvar = Condvar::new();

/// The right to run a program: one of [`MOST_AT_ONCE`].
#[derive(Debug)]
pub struct Turn {
    background: bool,
}

impl Turn {
    /// Waits for one for at most `at_most`; `background` as in the mount's
    /// `MountOptions`. Blocking.
    pub fn wait(at_most: Duration, background: bool) -> Option<Turn> {
        assert_not_ui_thread();
        let running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut running, _) = ENDED
            .wait_timeout_while(running, at_most, |r| !r.has_room(background))
            .unwrap_or_else(PoisonError::into_inner);
        if !running.has_room(background) {
            return None;
        }
        running.all += 1;
        running.background += usize::from(background);
        Some(Turn { background })
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        running.all -= 1;
        running.background -= usize::from(self.background);
        drop(running);
        // Not just one: that may be who still has no room.
        ENDED.notify_all();
    }
}

/// Whether programs can be confined here, as far as that shows without
/// starting one ([`start`] may still find that it is not allowed). Asks the
/// kernel each time. Blocking.
pub fn available() -> bool {
    assert_not_ui_thread();
    let asked = io::pipe()
        .map_err(StartError::from)
        .and_then(|(_, tell)| confine::Confinement::new(&[], &[], &Limits::default(), tell));
    // Not when it is only short of something now.
    !matches!(asked, Err(StartError::NoSandbox))
}

/// Starts `tool` on `archive`, to write exactly `size` bytes. Blocking:
/// briefly, unless [`MOST_AT_ONCE`] are running; then up to five seconds.
///
/// `archive` has to be a regular file, or a memfd that is sealed in every
/// way and not executable. The program gets a descriptor of its
/// own, opened for reading.
pub fn start(
    tool: &Tool,
    args: &[Arg],
    archive: &File,
    size: u64,
    limits: Limits,
) -> Result<Output, StartError> {
    // Messages are text by the archive, of any length. Nobody reads them.
    start_heard(tool, args, archive, size, limits, None)
}

/// [`start`] for one who has waited for a turn already.
pub fn start_in(
    turn: Turn,
    tool: &Tool,
    args: &[Arg],
    archive: &File,
    size: u64,
    limits: Limits,
) -> Result<Output, StartError> {
    run(turn, tool, args, archive, size, limits, None)
}

/// [`start`] with the program's standard error going to `messages`: for
/// tests, to say why a program did not do what it should. It is as
/// confined as ever, with one more pipe to write to.
#[doc(hidden)]
pub fn start_heard(
    tool: &Tool,
    args: &[Arg],
    archive: &File,
    size: u64,
    limits: Limits,
    messages: Option<PipeWriter>,
) -> Result<Output, StartError> {
    let turn = Turn::wait(TURN, false).ok_or(StartError::Busy)?;
    run(turn, tool, args, archive, size, limits, messages)
}

fn run(
    turn: Turn,
    tool: &Tool,
    args: &[Arg],
    archive: &File,
    size: u64,
    limits: Limits,
    messages: Option<PipeWriter>,
) -> Result<Output, StartError> {
    assert_not_ui_thread();
    if !archive.metadata()?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
    }
    // A new open file description: neither write access nor the position is
    // shared. Number 3 at least, out of the way of the standard streams.
    let by_number = |fd: i32| format!("/proc/self/fd/{fd}");
    let archive = File::open(by_number(archive.as_raw_fd()))?;
    let archive = rustix::io::fcntl_dupfd_cloexec(&archive, 3).map_err(io::Error::from)?;
    let mut programs = vec![tool.path.as_path()];
    programs.extend(tool.loader.as_deref());
    let (mut told, tell) = io::pipe()?;
    let confinement = confine::Confinement::new(&programs, &[archive.as_fd()], &limits, tell)?;

    let mut command = Command::new(&tool.path);
    for a in args {
        match a {
            Arg::Text(t) => command.arg(t),
            Arg::Archive => command.arg(by_number(archive.as_raw_fd())),
        };
    }
    command
        .env_clear()
        // Names in UTF-8; everything else, such as messages, as in C.
        // (`LC_ALL` would have glibc open a directory, and fail.)
        .env("LC_CTYPE", "C.UTF-8")
        .current_dir("/")
        // Not reached by a Ctrl+C in the terminal Duet runs in.
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(messages.map_or_else(Stdio::null, Stdio::from));
    // SAFETY: between fork and exec only calls that are safe in a child of
    // a program with several threads are allowed. `enter` makes system
    // calls on values made before the fork, and neither allocates nor locks.
    unsafe {
        command.pre_exec(move || confinement.enter());
    }

    // The kernel kills the child when the thread that started it ends, so
    // it gets a thread that stays with it.
    let (orders, inbox) = mpsc::channel();
    let (started, start) = mpsc::sync_channel(1);
    let (ended, end) = mpsc::sync_channel(1);
    let silence = limits.silence;
    std::thread::Builder::new()
        .name("unpacker".into())
        .spawn(move || {
            let mut child = match command.spawn() {
                Ok(c) => c,
                Err(e) => {
                    // The child has ended; with this, no one has the
                    // writing end any more.
                    drop(command);
                    let confined = matches!(told.read(&mut [0; 1]), Ok(0));
                    let _ = started.send(Err(if confined {
                        StartError::Io(e)
                    } else {
                        confine::not_entered(e)
                    }));
                    return;
                }
            };
            // Closes this process's copy of the archive's descriptor.
            drop((command, archive, told));
            let pid = child.id();
            let stdout = child.stdout.take().expect("piped");
            let _ = started.send(Ok((stdout, pid)));
            let result = keep(&mut child, &inbox, silence);
            // Before anybody hears of it.
            drop(turn);
            let _ = ended.send(result);
        })?;
    let (stdout, pid) = start
        .recv()
        .map_err(|_| io::Error::other("the thread that starts programs ended"))??;
    let output = Output {
        stdout,
        orders,
        end,
        pid,
        size,
        got: 0,
        silence,
        credit: silence,
        done: None,
    };
    // The program can read its pipe too (`/proc/self/fd/1`) and so take back
    // what was there a moment ago: a read must never wait.
    let flags = rustix::fs::fcntl_getfl(&output.stdout).map_err(io::Error::from)?;
    rustix::fs::fcntl_setfl(&output.stdout, flags | OFlags::NONBLOCK).map_err(io::Error::from)?;
    Ok(output)
}

#[derive(Debug)]
enum Order {
    /// It has closed its output: let it exit.
    Finish,
    Kill,
}

/// Stays with the child until it has ended and is reaped.
fn keep(child: &mut Child, inbox: &mpsc::Receiver<Order>, grace: Duration) -> Ended {
    // How often a program that is to exit by itself is checked on.
    const TICK: Duration = Duration::from_millis(50);
    // Disconnected: the `Output` and all `Stopper`s are gone.
    let mut killed = match inbox.recv() {
        Ok(Order::Finish) => None,
        Ok(Order::Kill) | Err(_) => Some(RunError::Stopped),
    };
    if killed.is_none() {
        let deadline = Instant::now() + grace;
        // To hear of its end at once; without, it is asked for every tick.
        let exit = pidfd_open(Pid::from_child(child), PidfdFlags::empty()).ok();
        // `child` remembers the status, so waiting for it once more is fine.
        while !matches!(child.try_wait(), Ok(Some(_))) {
            if matches!(inbox.try_recv(), Ok(Order::Kill)) {
                killed = Some(RunError::Stopped);
                break;
            }
            if Instant::now() >= deadline {
                killed = Some(RunError::Silent);
                break;
            }
            if exit.as_ref().is_none_or(|e| readable(e, TICK).is_err()) {
                std::thread::sleep(TICK);
            }
        }
    }
    if killed.is_some() {
        // It is not reaped yet, so its number is still its own.
        let _ = child.kill();
    }
    match child.wait() {
        Ok(status) => Ended { killed, status },
        Err(_) => Ended {
            killed: Some(RunError::Stopped),
            status: ExitStatus::from_raw(libc::SIGKILL),
        },
    }
}

#[derive(Debug, Clone, Copy)]
struct Ended {
    /// Why `keep` ended it, if it did.
    killed: Option<RunError>,
    status: ExitStatus,
}

/// Whether `fd` is readable (or at its end) before `limit` is over.
fn readable(fd: &impl AsFd, limit: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + limit;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let left = Timespec {
            tv_sec: left.as_secs().try_into().unwrap_or(i64::MAX),
            tv_nsec: left.subsec_nanos().into(),
        };
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        match poll(&mut fds, Some(&left)) {
            Ok(n) => return Ok(n > 0),
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// The output of a running program. Reading it to its end also waits for
/// the program to exit; dropping it kills the program.
#[derive(Debug)]
pub struct Output {
    stdout: ChildStdout,
    orders: mpsc::Sender<Order>,
    end: mpsc::Receiver<Ended>,
    pid: u32,
    size: u64,
    got: u64,
    silence: Duration,
    /// What is left of it.
    credit: Duration,
    /// How it went, once that is known.
    done: Option<Result<(), RunError>>,
}

/// Ends a run from another thread, also while its output is being read.
#[derive(Debug, Clone)]
pub struct Stopper(mpsc::Sender<Order>);

impl Stopper {
    pub fn stop(&self) {
        let _ = self.0.send(Order::Kill);
    }
}

impl Output {
    pub fn stopper(&self) -> Stopper {
        Stopper(self.orders.clone())
    }

    /// The program's process id.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Waits until there is something to read or the end, for at most
    /// `at_most`; `false` if there is not. It counts as silence, like
    /// waiting in [`Read::read`], and fails once there was too much of it.
    /// For a reader that has to look at something else now and then.
    pub fn wait(&mut self, at_most: Duration) -> io::Result<bool> {
        assert_not_ui_thread();
        if self.done.is_some() {
            return Ok(true);
        }
        let begun = Instant::now();
        let ready = readable(&self.stdout, at_most.min(self.credit))?;
        self.credit = self.credit.saturating_sub(begun.elapsed());
        if !ready && self.credit.is_zero() {
            return Err(self.give_up(RunError::Silent).io());
        }
        Ok(ready)
    }

    /// [`Read::read`] that ends the program once `wanted` says no: asked
    /// every [`LOOK`] while there is nothing to read, and while a program
    /// that has closed its output does not exit.
    pub fn read_while(&mut self, buf: &mut [u8], wanted: &dyn Fn() -> bool) -> io::Result<usize> {
        assert_not_ui_thread();
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(done) = self.done {
            return done.map(|()| 0).map_err(RunError::io);
        }
        let left = self.size - self.got;
        if left == 0 {
            // Is there more?
            return match self.next(&mut [0u8; 1], wanted)? {
                0 => self.finish(wanted).map(|()| 0).map_err(RunError::io),
                _ => Err(self.give_up(RunError::TooMuch).io()),
            };
        }
        let n = usize::try_from(left).map_or(buf.len(), |l| l.min(buf.len()));
        let n = self.next(&mut buf[..n], wanted)?;
        if n == 0 {
            return self.finish(wanted).map(|()| 0).map_err(RunError::io);
        }
        self.got += n as u64;
        Ok(n)
    }

    fn give_up(&mut self, why: RunError) -> RunError {
        let _ = self.orders.send(Order::Kill);
        self.done = Some(Err(why));
        why
    }

    /// The next of its output, waited for while there is patience left.
    fn next(&mut self, buf: &mut [u8], wanted: &dyn Fn() -> bool) -> io::Result<usize> {
        loop {
            match self.stdout.read(buf) {
                Ok(n) => {
                    let earned = Duration::from_nanos(n as u64 * 1_000_000_000 / RATE);
                    self.credit = self.silence.min(self.credit + earned);
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            let begun = Instant::now();
            // Also ends one that takes its output back again and again.
            if self.credit.is_zero() {
                return Err(self.give_up(RunError::Silent).io());
            }
            if !readable(&self.stdout, LOOK.min(self.credit))? && !wanted() {
                return Err(self.give_up(RunError::Stopped).io());
            }
            self.credit = self.credit.saturating_sub(begun.elapsed());
        }
    }

    /// Its output is at an end; is it all, and what does it say itself?
    fn finish(&mut self, wanted: &dyn Fn() -> bool) -> Result<(), RunError> {
        let _ = self.orders.send(Order::Finish);
        let ended = loop {
            match self.end.recv_timeout(LOOK) {
                Err(mpsc::RecvTimeoutError::Timeout) if wanted() => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(self.give_up(RunError::Stopped));
                }
                ended => break ended,
            }
        };
        let killed = |s: ExitStatus| matches!(s.signal(), Some(libc::SIGKILL | libc::SIGTERM));
        let result = match ended {
            Err(_) => Err(RunError::Stopped),
            Ok(Ended {
                killed: Some(why), ..
            }) => Err(why),
            Ok(Ended { status, .. }) if self.got < self.size && killed(status) => {
                Err(RunError::Killed)
            }
            Ok(Ended { status, .. }) if self.got < self.size => Err(RunError::TooLittle {
                got: self.got,
                status,
            }),
            Ok(Ended { status, .. }) if !status.success() => Err(RunError::Failed(status)),
            Ok(_) => Ok(()),
        };
        self.done = Some(result);
        result
    }
}

impl Drop for Output {
    /// Also with a [`Stopper`] still around, which keeps the channel open.
    /// A program that has ended is not there to be killed.
    fn drop(&mut self) {
        let _ = self.orders.send(Order::Kill);
    }
}

impl Read for Output {
    /// Up to `size` bytes; then `Ok(0)` if the program wrote no more and
    /// exited with success, else an error.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_while(buf, &|| true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The only test in here that takes any: they are the program's.
    #[test]
    fn a_search_leaves_places_to_the_panels() {
        let get = |background| Turn::wait(Duration::ZERO, background);
        let search: Vec<_> = (0..BACKGROUND_AT_ONCE)
            .map(|_| get(true).unwrap())
            .collect();
        assert!(get(true).is_none());
        let panels = MOST_AT_ONCE - BACKGROUND_AT_ONCE;
        let mut panels: Vec<_> = (0..panels).map(|_| get(false).unwrap()).collect();
        assert!(!panels.is_empty() && get(false).is_none());
        drop(search);
        panels.extend((0..BACKGROUND_AT_ONCE).map(|_| get(false).unwrap()));
        // Its own share is of no use where all are taken.
        assert!(get(true).is_none());
        panels.pop();
        assert!(get(true).is_some());
    }
}
