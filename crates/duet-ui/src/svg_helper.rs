// SPDX-License-Identifier: MIT
//! Draws SVGs in a process of their own.
//!
//! What an SVG costs `usvg` and `resvg` cannot be told from its text: a few
//! hundred bytes can take all memory, never finish, or run out of stack,
//! which ends the process. So another process does it, which may.
//!
//! Duet starts itself again (`/proc/self/exe`: the very file that is
//! running, even if it has been replaced on disk since) with [`ARGUMENT`],
//! and [`run_if_requested`], the first thing `main` does, serves drawings
//! from there and never returns. The child puts itself under limits before
//! it reads a byte ([`confine`]); with no descriptor to spare it cannot
//! open a file either. It has nothing to start from but its standard input,
//! a socket: an SVG and the wanted size come in, pixels go out.
//!
//! The parent ([`Helper`]) believes nothing it is told, gives up when time
//! is up or nobody wants the picture any more, and always kills and reaps
//! the child. [`Helper::draw`] blocks: never call it on the UI thread.

use std::io::{self, Read, Write};
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use rustix::process::{Resource, Rlimit, Signal};

use crate::viewer::image::{DECODE_STACK, Decoded, MAX_SIDE, MAX_SVG_TEXT, decode_svg};

/// Asks for the helper; the parent's process id follows.
const ARGUMENT: &str = "--svg-helper=";

/// The most address space the child may use. It starts with up to 300 MiB in
/// a debug build (the program itself, the stack, the allocator's reserve). On
/// a canvas of [`MAX_SIDE`] an ordinary drop shadow takes that to about 920;
/// none of the 90,000 SVGs of a desktop went over 430.
const MEMORY: u64 = 1 << 30;

/// The most processor time, in seconds, a child may use in its life.
const CPU_SECONDS: u64 = 10;

/// How long one drawing in the viewer may take.
pub(crate) const TIME: Duration = Duration::from_secs(10);

/// How long one icon may take.
const ICON_TIME: Duration = Duration::from_secs(2);

/// How long the icons' child is kept for the next one.
const ICON_IDLE: Duration = Duration::from_secs(5);

/// How often a wait looks whether the picture is still wanted.
const TICK: Duration = Duration::from_millis(20);

const REQUEST: [u8; 4] = *b"DSVG";
const REPLY: [u8; 4] = *b"DPIX";

/// The size a drawing gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fit {
    /// Its own, made smaller if a side is longer than [`MAX_SIDE`].
    Own,
    /// Centred in a square of this many pixels.
    Square(u32),
}

/// Why there is no picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Invalid,
    Empty,
    TooMuchText,
    TooComplex,
    TookTooLong,
    /// Nobody wants it any more.
    Cancelled,
    Failed,
}

impl Refusal {
    /// For the user.
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Invalid => "This image can't be shown. It is not a valid SVG.",
            Self::Empty => "This image can't be shown. It has no size.",
            Self::TooMuchText => "This image can't be shown. It has more than 64\u{a0}MiB of text.",
            Self::TooComplex => "This image can't be shown. It is too complex.",
            Self::TookTooLong => "This image can't be shown. Drawing it took too long.",
            Self::Cancelled | Self::Failed => "This image can't be shown.",
        }
    }

    /// The reasons the child itself can give.
    const ON_THE_WIRE: [Self; 4] = [
        Self::Invalid,
        Self::Empty,
        Self::TooMuchText,
        Self::TooComplex,
    ];
}

// -- the child --------------------------------------------------------------

/// If this process was started to draw SVGs, does that and exits.
///
/// Every program that shows icons or the viewer (Duet, but also a benchmark
/// that installs `IconCache`) must call this before anything else in `main`:
/// it starts itself again to draw an SVG, and would open another window
/// instead. Without this call no SVG is drawn ([`ready`]).
pub fn run_if_requested() {
    let argument = std::env::args_os().nth(1);
    let parent = argument
        .as_ref()
        .and_then(|a| a.to_str()?.strip_prefix(ARGUMENT));
    if let Some(parent) = parent {
        run(parent.parse().ok());
    }
    READY.store(true, Ordering::Relaxed);
}

/// [`run_if_requested`] has been called.
static READY: AtomicBool = AtomicBool::new(false);

/// Whether this program, started again, would be the helper.
fn ready() -> io::Result<()> {
    if READY.load(Ordering::Relaxed) {
        return Ok(());
    }
    Err(io::Error::other("run_if_requested was not called in main"))
}

fn run(parent: Option<i32>) -> ! {
    let served = confine(parent).and_then(|stream| {
        // Deep nesting needs more stack than a main thread has.
        std::thread::Builder::new()
            .stack_size(DECODE_STACK)
            .spawn(move || {
                // Needed no more: now it can start neither a thread nor a
                // process, which would live on when this one is killed.
                // (The limit does not apply to root.)
                limit(Resource::Nproc, 0, 0)?;
                serve(stream)
            })?
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("drawing panicked")))
    });
    std::process::exit(if served.is_ok() { 0 } else { 1 });
}

fn limit(resource: Resource, soft: u64, hard: u64) -> io::Result<()> {
    // Duet may have been started under a lower one, which stays.
    let most = rustix::process::getrlimit(resource)
        .maximum
        .unwrap_or(u64::MAX);
    rustix::process::setrlimit(
        resource,
        Rlimit {
            current: Some(soft.min(most)),
            maximum: Some(hard.min(most)),
        },
    )?;
    Ok(())
}

/// Limits this process for the rest of its life and returns the socket to
/// the parent. An error means that it is not limited: draw nothing then.
fn confine(parent: Option<i32>) -> io::Result<UnixStream> {
    use rustix::process;

    process::set_parent_process_death_signal(Some(Signal::KILL))?;
    // It may have died before that was set.
    if parent.is_none() || process::getppid().map(|p| p.as_raw_nonzero().get()) != parent {
        return Err(io::Error::other("the parent is gone"));
    }
    rustix::thread::set_no_new_privs(true)?;

    // `oom_score_adj` is left alone on purpose. Raised, it would make the
    // kernel end this small process instead of the one that uses up the
    // memory, and systemd then stops all of Duet (`OOMPolicy=stop`).

    // Whatever some library of the parent left open without CLOEXEC.
    let listed = std::fs::read_dir("/proc/self/fd")?
        .map(|entry| Ok(entry?.path()))
        .collect::<io::Result<Vec<_>>>()?;
    for path in listed {
        let fd = path.file_name().and_then(|n| n.to_str()?.parse().ok());
        // The listing had one too, which is gone by now.
        if let Some(fd @ 3..) = fd
            && path.symlink_metadata().is_ok()
        {
            // SAFETY: open, as just seen, and this early in `main`, on the
            // only thread, nothing owns a descriptor. (Not so in the tests:
            // there the harness has started this thread and waits for it.
            // It has no descriptor above 2 that it uses again before this
            // process exits.)
            unsafe { rustix::io::close(fd) };
        }
    }
    let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);

    // No crash report either: a pipe in `core_pattern` ignores the limit.
    process::set_dumpable_behavior(process::DumpableBehavior::NotDumpable)?;
    limit(Resource::Core, 0, 0)?;
    limit(Resource::As, MEMORY, MEMORY)?;
    // The first ends it with SIGXCPU, which says why.
    limit(Resource::Cpu, CPU_SECONDS, CPU_SECONDS + 1)?;
    // Nothing can be opened any more, be it a file or a connection.
    limit(Resource::Nofile, 0, 0)?;
    Ok(stream)
}

fn serve(mut stream: UnixStream) -> io::Result<()> {
    loop {
        let mut header = [0; 16];
        match stream.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let [magic, square, len_high, len_low] = words(header);
        let len =
            u64::from(u32::from_le_bytes(len_high)) << 32 | u64::from(u32::from_le_bytes(len_low));
        if magic != REQUEST || len > MAX_SVG_TEXT as u64 {
            return Err(io::Error::other("not a request"));
        }
        let mut svg = vec![0; len as usize];
        stream.read_exact(&mut svg)?;
        let fit = match u32::from_le_bytes(square) {
            0 => Fit::Own,
            side => Fit::Square(side),
        };
        let drawn = decode_svg(&svg, fit);
        #[cfg(test)]
        let drawn = match svg == tests::START_SOMETHING {
            true => Err(tests::start_something()),
            false => drawn,
        };
        let (status, picture) = match drawn {
            Ok(picture) => (0, picture),
            Err(refusal) => {
                let known = Refusal::ON_THE_WIRE.iter().position(|r| *r == refusal);
                let nothing = Decoded {
                    bgra: Vec::new(),
                    width: 0,
                    height: 0,
                };
                (known.map_or(u32::MAX, |at| at as u32 + 1), nothing)
            }
        };
        let mut reply = REPLY.to_vec();
        for word in [status, picture.width, picture.height] {
            reply.extend(word.to_le_bytes());
        }
        stream.write_all(&reply)?;
        stream.write_all(&picture.bgra)?;
    }
}

fn words(header: [u8; 16]) -> [[u8; 4]; 4] {
    std::array::from_fn(|i| std::array::from_fn(|j| header[i * 4 + j]))
}

// -- the parent -------------------------------------------------------------

/// The command that starts this program as the helper.
fn command() -> Command {
    let mut command = Command::new("/proc/self/exe");
    command.env_clear();
    // Of the environment only this, if Duet has it: a bundle such as an
    // AppImage may need it for the program to load at all.
    if let Some(libraries) = std::env::var_os("LD_LIBRARY_PATH") {
        command.env("LD_LIBRARY_PATH", libraries);
    }
    #[cfg(not(test))]
    {
        use std::os::unix::process::CommandExt as _;

        command.arg0("duet-svg-helper");
        command.arg(format!("{ARGUMENT}{}", std::process::id()));
    }
    // The test program has no `main` of ours; one of its tests stands in.
    #[cfg(test)]
    {
        command.args([
            "svg_helper::tests::the_helper_itself",
            "--exact",
            "--nocapture",
        ]);
        command.env(ARGUMENT, std::process::id().to_string());
    }
    command
}

/// A running child. Dropping it kills and reaps it.
///
/// The child also dies with the *thread* that started it, so this stays on
/// one thread.
pub(crate) struct Helper {
    child: Child,
    stream: UnixStream,
    /// It has answered everything so far, if only with a refusal.
    in_step: bool,
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Helper {
    pub(crate) fn start() -> io::Result<Self> {
        // The tests have their own way, see `command`.
        #[cfg(not(test))]
        let ready = ready();
        #[cfg(test)]
        let ready = Ok(());
        Self::start_if(ready, command())
    }

    fn start_if(ready: io::Result<()>, command: Command) -> io::Result<Self> {
        ready?;
        Self::start_as(command)
    }

    fn start_as(mut command: Command) -> io::Result<Self> {
        let (stream, theirs) = UnixStream::pair()?;
        stream.set_read_timeout(Some(TICK))?;
        stream.set_write_timeout(Some(TICK))?;
        let child = command
            // Not to keep a drive busy that is to be unmounted.
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        #[cfg(test)]
        tests::started(&child);
        Ok(Self {
            child,
            stream,
            in_step: true,
        })
    }

    /// Draws `svg`. After an error it can only be used again if it is
    /// [`Self::in_step`].
    pub(crate) fn draw(
        &mut self,
        svg: &[u8],
        fit: Fit,
        time: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Decoded, Refusal> {
        if svg.len() > MAX_SVG_TEXT {
            return Err(Refusal::TooMuchText);
        }
        self.in_step = false;
        let deadline = Instant::now() + time;
        let square = match fit {
            Fit::Own => 0,
            Fit::Square(side) => side,
        };
        let mut request = REQUEST.to_vec();
        request.extend(square.to_le_bytes());
        request.extend(((svg.len() as u64 >> 32) as u32).to_le_bytes());
        request.extend((svg.len() as u32).to_le_bytes());
        for mut data in [request.as_slice(), svg] {
            while !data.is_empty() {
                let n = self.step(deadline, cancelled, |stream| stream.write(data))?;
                data = &data[n..];
            }
        }

        let mut header = [0; 16];
        self.receive(&mut header, deadline, cancelled)?;
        let [magic, rest @ ..] = words(header);
        let [status, width, height] = rest.map(u32::from_le_bytes);
        if magic != REPLY {
            return Err(Refusal::Failed);
        }
        if status != 0 {
            let known = Refusal::ON_THE_WIRE.get(status as usize - 1);
            self.in_step = known.is_some();
            return Err(known.copied().unwrap_or(Refusal::Failed));
        }
        let fits = match fit {
            Fit::Own => (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height),
            Fit::Square(side) => width == side && height == side,
        };
        if !fits {
            return Err(Refusal::Failed);
        }
        let mut bgra = vec![0; width as usize * height as usize * 4];
        self.receive(&mut bgra, deadline, cancelled)?;
        self.in_step = true;
        Ok(Decoded {
            bgra,
            width,
            height,
        })
    }

    fn receive(
        &mut self,
        mut into: &mut [u8],
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), Refusal> {
        while !into.is_empty() {
            let n = self.step(deadline, cancelled, |stream| stream.read(into))?;
            into = &mut into[n..];
        }
        Ok(())
    }

    /// One read or write that does something.
    fn step(
        &mut self,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
        mut transfer: impl FnMut(&mut UnixStream) -> io::Result<usize>,
    ) -> Result<usize, Refusal> {
        loop {
            if cancelled() {
                return Err(Refusal::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(Refusal::TookTooLong);
            }
            match transfer(&mut self.stream) {
                Ok(0) => return Err(self.cause_of_death()),
                Ok(n) => return Ok(n),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return Err(self.cause_of_death()),
            }
        }
    }

    /// Why the child hung up. Its socket closes a moment before it is gone.
    fn cause_of_death(&mut self) -> Refusal {
        for _ in 0..50 {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    let refusal = match status.signal().and_then(Signal::from_named_raw) {
                        Some(Signal::XCPU) => Refusal::TookTooLong,
                        // Out of stack or memory, by its own limit. (By the
                        // system's it is `KILL`, which may be no fault of
                        // the drawing.)
                        Some(Signal::ABORT | Signal::SEGV | Signal::BUS) => Refusal::TooComplex,
                        _ => Refusal::Failed,
                    };
                    tracing::warn!(target: "duet_ui::svg", %status, "the SVG helper ended");
                    return refusal;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
        Refusal::Failed
    }
}

/// Draws one SVG for the viewer in a child of its own.
pub(crate) fn draw(svg: &[u8], cancelled: &dyn Fn() -> bool) -> Result<Decoded, Refusal> {
    or_refuse(Helper::start())?.draw(svg, Fit::Own, TIME, cancelled)
}

fn or_refuse(started: io::Result<Helper>) -> Result<Helper, Refusal> {
    started.map_err(|e| {
        tracing::error!(target: "duet_ui::svg", error = %e, "the SVG helper failed to start");
        Refusal::Failed
    })
}

struct IconJob {
    svg: Vec<u8>,
    side: u32,
    reply: mpsc::Sender<Result<Decoded, Refusal>>,
}

/// Draws the SVGs of the icon theme. All go through one child, one after
/// the other, which is kept for a few seconds.
pub(crate) struct IconDrawer {
    /// To the thread that has the child, started with the first icon.
    jobs: OnceLock<Mutex<mpsc::Sender<IconJob>>>,
    quit: AtomicBool,
}

pub(crate) static ICONS: IconDrawer = IconDrawer::new();

/// Dropping this gives up the icons being drawn and waiting. Tokio's runtime
/// waits for them when it is dropped, so this has to go before it.
pub(crate) struct QuitIcons(pub(crate) &'static IconDrawer);

impl Drop for QuitIcons {
    fn drop(&mut self) {
        self.0.quit.store(true, Ordering::Relaxed);
    }
}

impl IconDrawer {
    const fn new() -> Self {
        Self {
            jobs: OnceLock::new(),
            quit: AtomicBool::new(false),
        }
    }

    fn quitting(&self) -> bool {
        self.quit.load(Ordering::Relaxed)
    }

    /// Blocks until the icon is drawn or refused.
    pub(crate) fn draw(&'static self, svg: Vec<u8>, side: u32) -> Result<Decoded, Refusal> {
        let jobs = self.jobs.get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("duet-icons".to_string())
                .spawn(move || self.serve(&rx));
            if let Err(e) = spawned {
                tracing::error!(target: "duet_ui::svg", error = %e, "icon thread failed to start");
            }
            Mutex::new(tx)
        });
        let (reply, answer) = mpsc::channel();
        let job = IconJob { svg, side, reply };
        let sent = jobs.lock().unwrap_or_else(|e| e.into_inner()).send(job);
        // Errors if the thread has ended, and dropped the job.
        sent.map_err(|_| Refusal::Cancelled)?;
        answer.recv().unwrap_or(Err(Refusal::Cancelled))
    }

    fn serve(&self, jobs: &mpsc::Receiver<IconJob>) {
        let mut helper: Option<Helper> = None;
        loop {
            let job = if helper.is_some() {
                match jobs.recv_timeout(ICON_IDLE) {
                    Ok(job) => job,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        helper = None;
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match jobs.recv() {
                    Ok(job) => job,
                    Err(_) => return,
                }
            };
            let result = self.draw_one(&job, &mut helper);
            if self.quitting() {
                // Drops the jobs still waiting, and whoever waits for them
                // goes on.
                return;
            }
            let _ = job.reply.send(result);
        }
    }

    /// Draws with `helper` or a new one, and leaves there the one that is
    /// good for the next icon.
    fn draw_one(&self, job: &IconJob, helper: &mut Option<Helper>) -> Result<Decoded, Refusal> {
        while !self.quitting() {
            let used = helper.is_some();
            let mut current = match helper.take() {
                Some(helper) => helper,
                None => or_refuse(Helper::start())?,
            };
            let fit = Fit::Square(job.side);
            let result = current.draw(&job.svg, fit, ICON_TIME, &|| self.quitting());
            if current.in_step {
                *helper = Some(current);
                return result;
            }
            // One that was not new may have been worn out by the icons
            // before this one: try again with another.
            if !used {
                return result;
            }
        }
        Err(Refusal::Cancelled)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use std::thread::ThreadId;

    /// Not a test: what [`command`] starts here instead of `main`.
    #[test]
    fn the_helper_itself() {
        if let Ok(parent) = std::env::var(ARGUMENT) {
            run(parent.parse().ok());
        }
    }

    /// Every child so far and the thread that started it.
    static STARTED: Mutex<Vec<(ThreadId, u32)>> = Mutex::new(Vec::new());

    pub(super) fn started(child: &Child) {
        STARTED
            .lock()
            .unwrap()
            .push((std::thread::current().id(), child.id()));
    }

    /// The children `thread` started and has not reaped, dead or alive.
    /// (Not all of this process: under `cargo test` others run in it.)
    pub(crate) fn children_of(thread: ThreadId) -> Vec<u32> {
        let us = std::process::id().to_string();
        let started = STARTED.lock().unwrap().clone();
        started
            .into_iter()
            .filter(|(by, pid)| {
                *by == thread
                    && std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                        // pid (name) state parent ...
                        let after = stat.rsplit(')').next().unwrap_or_default();
                        after.split_whitespace().nth(1) == Some(us.as_str())
                    })
            })
            .map(|(_, pid)| pid)
            .collect()
    }

    fn children() -> Vec<u32> {
        children_of(std::thread::current().id())
    }

    /// As [`draw`], where the helper's program is missing.
    pub(crate) fn draw_without_a_helper(
        svg: &[u8],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Decoded, Refusal> {
        let missing = Command::new("/nonexistent/duet");
        or_refuse(Helper::start_as(missing))?.draw(svg, Fit::Own, TIME, cancelled)
    }

    #[test]
    fn a_helper_that_does_not_start_is_a_refusal() {
        assert_eq!(
            draw_without_a_helper(&svg(8, ""), NEVER).unwrap_err(),
            Refusal::Failed
        );
    }

    /// A program that forgot to call it must not start itself over and
    /// over.
    #[test]
    fn nothing_is_started_before_main_has_asked() {
        // Without the check this would be a child, and `Ok`.
        assert!(Helper::start_if(ready(), Command::new("true")).is_err());
        run_if_requested();
        assert!(ready().is_ok());
    }

    pub(crate) fn svg(side: u32, body: &str) -> Vec<u8> {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
             width='{side}' height='{side}'>{body}</svg>"
        )
        .into_bytes()
    }

    fn rect(attributes: &str) -> String {
        format!("<rect width='8' height='8' {attributes}/>")
    }

    /// Never finishes: noise added up two thousand million times.
    pub(crate) fn endless() -> Vec<u8> {
        let noise = "<filter id='f'><feTurbulence baseFrequency='.1' \
                     numOctaves='2000000000'/></filter>";
        svg(8, &format!("{noise}{}", rect("filter='url(#f)'")))
    }

    const NOBODY: [u32; 0] = [];
    const NEVER: &dyn Fn() -> bool = &|| false;

    fn draw_within(bytes: &[u8], seconds: u64) -> Result<Decoded, Refusal> {
        let time = Duration::from_secs(seconds);
        let result = Helper::start().unwrap().draw(bytes, Fit::Own, time, NEVER);
        assert_eq!(children(), NOBODY, "left a process behind");
        result
    }

    /// Three `kind`s, each drawn with the next by `attribute`.
    fn circle(kind: &str, attribute: &str) -> Vec<u8> {
        let mut body = String::new();
        for (id, next) in [("a", "b"), ("b", "c"), ("c", "a")] {
            let inside = rect(&format!("{attribute}='url(#{next})'"));
            body += &format!(
                "<{kind} id='{id}' width='8' height='8' patternUnits='userSpaceOnUse'>\
                 {inside}</{kind}>"
            );
        }
        svg(8, &(body + &rect(&format!("{attribute}='url(#a)'"))))
    }

    #[test]
    fn drawings_that_go_round_in_a_circle_are_refused() {
        let mut images = String::new();
        for (id, next) in [("a", "b"), ("b", "c"), ("c", "a")] {
            images += &format!("<filter id='f{id}'><feImage href='#{next}'/></filter>");
            images += &rect(&format!("id='{id}' filter='url(#f{id})'"));
        }
        let mask_pattern = format!(
            "<mask id='m'>{}</mask>\
             <pattern id='p' width='8' height='8' patternUnits='userSpaceOnUse'>{}</pattern>{}",
            rect("fill='url(#p)'"),
            rect("mask='url(#m)'"),
            rect("mask='url(#m)'"),
        );
        let filter_mask = format!(
            "<filter id='f'><feImage href='#r'/></filter><mask id='m'>{}</mask>{}{}",
            rect("filter='url(#f)'"),
            rect("id='r' mask='url(#m)'"),
            rect("filter='url(#f)'"),
        );
        // Not a circle, but as deep: each inherits the next one as its fill.
        let mut chain = String::new();
        for i in 0..14_000 {
            chain += &format!(
                "<pattern id='p{i}' fill='url(#p{})' width='8' height='8' \
                 patternUnits='userSpaceOnUse'>{}</pattern>",
                i + 1,
                rect("")
            );
        }
        for (name, bytes) in [
            ("masks", circle("mask", "mask")),
            ("clip paths", circle("clipPath", "clip-path")),
            ("patterns", circle("pattern", "fill")),
            ("images in filters", svg(8, &images)),
            ("mask and pattern", svg(8, &mask_pattern)),
            ("filter and mask", svg(8, &filter_mask)),
            (
                "inherited fills",
                svg(8, &(chain + &rect("fill='url(#p0)'"))),
            ),
        ] {
            assert_eq!(
                draw_within(&bytes, 10).unwrap_err(),
                Refusal::TooComplex,
                "{name}"
            );
        }
    }

    #[test]
    fn drawings_that_never_finish_are_given_up() {
        let mut masks = format!("<mask id='m0'>{}</mask>", rect("fill='#fff'"));
        for i in 1..=40 {
            let twice = rect(&format!("fill='#fff' mask='url(#m{})'", i - 1)).repeat(2);
            masks += &format!("<mask id='m{i}'>{twice}</mask>");
        }
        masks += &rect("mask='url(#m40)'");
        // The style is split by comments, and the first `m` is harmless.
        let markers = format!(
            "<marker id='n'/><marker id='m' markerWidth='1' markerHeight='1' \
             overflow='visible'><path d='M0 0{}'/></marker>\
             <style>path.a{{marker-mid/**/:/* x */url(#m)}}</style>\
             <path class='a' d='M0 0{}'/>",
            "L1 1".repeat(1000),
            "h1v1".repeat(20_000)
        );
        for (name, bytes) in [
            ("noise", endless()),
            ("masks used twice", svg(8, &masks)),
            ("markers", svg(8, &markers)),
        ] {
            let started = Instant::now();
            // Out of time or, on a faster machine, of memory.
            let refusal = draw_within(&bytes, 2).unwrap_err();
            assert!(
                matches!(refusal, Refusal::TookTooLong | Refusal::TooComplex),
                "{name}: {refusal:?}"
            );
            assert!(started.elapsed() < Duration::from_secs(8), "{name}");
        }
    }

    #[test]
    fn other_costly_drawings_end_one_way_or_the_other() {
        let part = svg(
            4096,
            &format!(
                "{}{}{}",
                "<g opacity='.9'>".repeat(5),
                rect(""),
                "</g>".repeat(5)
            ),
        );
        let part: String = String::from_utf8(part).unwrap().replace('#', "%23");
        let embedded =
            format!("<image width='4096' height='4096' href=\"data:image/svg+xml;utf8,{part}\"/>");
        // Which `a` is meant decides what the rest costs.
        let mut same_id = format!("<g id='a0'/><g id='a0'>{}</g>", rect("").repeat(2000));
        for i in 1..9 {
            let uses = format!("<use href='#a{}'/>", i - 1).repeat(10);
            same_id += &format!("<g id='a{i}'>{uses}</g>");
        }
        same_id += "<use href='#a8'/>";
        for bytes in [svg(4096, &embedded.repeat(8)), svg(8, &same_id)] {
            let _ = draw_within(&bytes, 3);
        }
    }

    #[test]
    fn a_drawing_that_needs_too_much_memory_is_refused() {
        // Every group is drawn on a layer of 64 MiB.
        let layers = svg(
            4096,
            &format!(
                "{}<rect width='4096' height='4096'/>{}",
                "<g opacity='.9'>".repeat(100),
                "</g>".repeat(100)
            ),
        );
        assert_eq!(draw_within(&layers, 10).unwrap_err(), Refusal::TooComplex);
    }

    /// As design tools export it, on the largest canvas there is.
    #[test]
    fn a_large_drawing_with_a_drop_shadow_is_drawn() {
        let shadow = svg(
            MAX_SIDE,
            "<filter id='s' x='0' y='0' width='100%' height='100%'>\
             <feGaussianBlur in='SourceAlpha' stdDeviation='4'/><feOffset dy='4' result='o'/>\
             <feFlood flood-opacity='.5'/><feComposite in2='o' operator='in'/>\
             <feMerge><feMergeNode/><feMergeNode in='SourceGraphic'/></feMerge></filter>\
             <g filter='url(#s)'><rect width='4000' height='4000' fill='#f00'/></g>",
        );
        draw_within(&shadow, 60).unwrap();
    }

    #[test]
    fn an_ordinary_drawing_has_the_same_pixels_as_ever() {
        let mut helper = Helper::start().unwrap();
        for (bytes, fit) in [
            (svg(300, &rect("fill='#123' opacity='.3'")), Fit::Own),
            (svg(9000, &rect("transform='scale(700)'")), Fit::Own),
            (svg(8, "<circle cx='4' cy='4' r='3'/>"), Fit::Square(32)),
            (b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 4 2'><path d='M0 0h4v2z'/></svg>".to_vec(), Fit::Square(24)),
        ] {
            let here = decode_svg(&bytes, fit).unwrap();
            let there = helper.draw(&bytes, fit, TIME, NEVER).unwrap();
            assert_eq!((here.width, here.height), (there.width, there.height));
            assert!(here.bgra == there.bgra);
        }
        // A refusal is no reason to start another.
        let refusal = helper.draw(b"<svg", Fit::Own, TIME, NEVER).unwrap_err();
        assert_eq!(refusal, Refusal::Invalid);
        assert!(helper.draw(&svg(8, ""), Fit::Own, TIME, NEVER).is_ok());
    }

    #[test]
    fn a_lying_reply_is_refused() {
        // Magic, status, width, height; then two pixels and a closed socket.
        for (name, reply, refusal) in [
            ("honest", r"DPIX\0\0\0\0\2\0\0\0\1\0\0\0", None),
            ("no reply", "", Some(Refusal::Failed)),
            (
                "not ours",
                r"DUCK\0\0\0\0\2\0\0\0\1\0\0\0",
                Some(Refusal::Failed),
            ),
            (
                "too wide",
                r"DPIX\0\0\0\0\1\20\0\0\1\0\0\0",
                Some(Refusal::Failed),
            ),
            (
                "overflowing",
                r"DPIX\0\0\0\0\377\377\377\377\377\377\377\377",
                Some(Refusal::Failed),
            ),
            (
                "no pixels",
                r"DPIX\0\0\0\0\0\0\0\0\1\0\0\0",
                Some(Refusal::Failed),
            ),
            (
                "too short",
                r"DPIX\0\0\0\0\3\0\0\0\1\0\0\0",
                Some(Refusal::Failed),
            ),
            (
                "unknown reason",
                r"DPIX\377\377\377\377\0\0\0\0\0\0\0\0",
                Some(Refusal::Failed),
            ),
            (
                "a reason",
                r"DPIX\4\0\0\0\0\0\0\0\0\0\0\0",
                Some(Refusal::TooComplex),
            ),
        ] {
            let mut liar = Command::new("sh");
            liar.arg("-c").arg(format!(
                "head -c 19 >/dev/null; printf '{reply}ABCDEFGH' >&0"
            ));
            if reply.is_empty() {
                liar = Command::new("true");
            }
            let mut helper = Helper::start_as(liar).unwrap();
            let result = helper.draw(b"svg", Fit::Own, TIME, NEVER);
            assert_eq!(result.as_ref().err().copied(), refusal, "{name}");
            if let Ok(picture) = result {
                assert_eq!(picture.bgra, b"ABCDEFGH");
            }
            drop(helper);
            assert_eq!(children(), NOBODY);
        }
        // An icon has the size that was asked for.
        let mut liar = Command::new("sh");
        liar.args([
            "-c",
            r"head -c 19 >/dev/null; printf 'DPIX\0\0\0\0\2\0\0\0\1\0\0\0ABCDEFGH' >&0",
        ]);
        let result = Helper::start_as(liar)
            .unwrap()
            .draw(b"svg", Fit::Square(16), TIME, NEVER);
        assert_eq!(result.unwrap_err(), Refusal::Failed);
    }

    #[test]
    fn a_child_that_says_nothing_is_killed_when_time_is_up() {
        let mut mute = Command::new("sleep");
        mute.arg("60");
        let started = Instant::now();
        let mut helper = Helper::start_as(mute).unwrap();
        // More than a socket holds, so that already the sending waits.
        let bytes = vec![b' '; 4 << 20];
        let refusal = helper.draw(&bytes, Fit::Own, Duration::from_millis(200), NEVER);
        assert_eq!(refusal.unwrap_err(), Refusal::TookTooLong);
        drop(helper);
        assert_eq!(children(), NOBODY);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_child_is_confined() {
        // Left open for the child by mistake.
        let (mut ours, theirs) = io::pipe().unwrap();
        rustix::io::fcntl_setfd(&theirs, rustix::io::FdFlags::empty()).unwrap();
        let mut helper = Helper::start().unwrap();
        helper.draw(&svg(8, ""), Fit::Own, TIME, NEVER).unwrap();
        drop(theirs);
        assert_eq!(ours.read(&mut [0]).unwrap(), 0, "the child has it open");

        let proc = |file: &str| {
            std::fs::read_to_string(format!("/proc/{}/{file}", helper.child.id())).unwrap()
        };
        let limits = proc("limits");
        for (name, value) in [
            ("Max address space", "1073741824"),
            ("Max cpu time", "10"),
            ("Max open files", "0"),
            ("Max processes", "0"),
            ("Max core file size", "0"),
        ] {
            let line = limits.lines().find(|l| l.starts_with(name)).unwrap();
            let found = line[name.len()..].split_whitespace().next().unwrap();
            assert_eq!(found, value, "{name}");
        }
        // It holds for a thread and those started from it; here, unlike in
        // the program, that is not the main one.
        let confined = std::fs::read_dir(format!("/proc/{}/task", helper.child.id()))
            .unwrap()
            .filter(|task| {
                let status = task.as_ref().unwrap().path().join("status");
                let status = std::fs::read_to_string(status).unwrap();
                status.contains("NoNewPrivs:\t1")
            });
        assert!(confined.count() >= 2);
    }

    /// What happens when Duet quits or crashes while a drawing is made.
    #[test]
    fn the_child_dies_with_whoever_started_it() {
        let mut helper = std::thread::spawn(|| {
            let mut helper = Helper::start().unwrap();
            helper.draw(&svg(8, ""), Fit::Own, TIME, NEVER).unwrap();
            helper
        })
        .join()
        .unwrap();
        for _ in 0..500 {
            if let Some(status) = helper.child.try_wait().unwrap() {
                assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the child is still there");
    }

    /// An icon drawer of the test's own, and what it has started.
    fn icon_drawer() -> (&'static IconDrawer, impl Fn() -> Vec<u32>) {
        let drawer: &'static IconDrawer = Box::leak(Box::new(IconDrawer::new()));
        let (tx, jobs) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .spawn(move || drawer.serve(&jobs))
            .unwrap();
        assert!(drawer.jobs.set(Mutex::new(tx)).is_ok());
        (drawer, move || children_of(thread.thread().id()))
    }

    #[test]
    fn a_hostile_icon_costs_only_itself() {
        let (icons, children) = icon_drawer();
        let good = || svg(8, &rect("fill='#f00'"));
        assert!(icons.draw(good(), 16).is_ok());
        let first = children();
        assert_eq!(first.len(), 1);
        assert!(icons.draw(good(), 16).is_ok());
        assert_eq!(children(), first, "one child for all icons");
        assert_eq!(
            icons.draw(circle("mask", "mask"), 16).unwrap_err(),
            Refusal::TooComplex
        );
        let picture = icons.draw(good(), 16).unwrap();
        assert_eq!(picture.bgra[..4], [0, 0, 255, 255]);

        // The next icon finds the child dead through no fault of its own.
        let dead = rustix::process::Pid::from_raw(children()[0] as i32).unwrap();
        rustix::process::kill_process(dead, Signal::KILL).unwrap();
        assert!(icons.draw(good(), 16).is_ok());

        // An idle child is let go.
        let started = Instant::now();
        while children() != NOBODY {
            assert!(started.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// As at the end of `workspace::run`.
    #[test]
    fn quitting_does_not_wait_for_icons() {
        let (icons, children) = icon_drawer();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let quit = QuitIcons(icons);
        for _ in 0..5 {
            runtime.spawn_blocking(|| icons.draw(endless(), 16));
        }
        while children().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let started = Instant::now();
        drop(quit);
        drop(runtime);
        // Any one of them would take longer than that.
        assert!(started.elapsed() < ICON_TIME, "{:?}", started.elapsed());
        assert_eq!(children(), NOBODY);
    }

    /// The child may answer with open files attached, to use up the
    /// parent's.
    #[test]
    fn files_sent_along_with_a_reply_are_not_kept() {
        use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};

        let (mut ours, sent) = io::pipe().unwrap();
        let (stream, theirs) = UnixStream::pair().unwrap();
        let mut helper = Helper {
            child: Command::new("sleep").arg("60").spawn().unwrap(),
            stream,
            in_step: true,
        };
        let sender = std::thread::spawn(move || {
            (&theirs).read_exact(&mut [0; 16 + 3]).unwrap();
            for part in [&b"DPIX\0\0\0\0\x02\0\0\0\x01\0\0\0"[..], b"ABCD", b"EFGH"] {
                let files = [sent.as_fd(); 3];
                let mut space =
                    [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
                let mut control = SendAncillaryBuffer::new(&mut space);
                assert!(control.push(SendAncillaryMessage::ScmRights(&files)));
                let data = [io::IoSlice::new(part)];
                sendmsg(&theirs, &data, &mut control, SendFlags::empty()).unwrap();
            }
        });
        let picture = helper.draw(b"svg", Fit::Own, TIME, NEVER).unwrap();
        assert_eq!(picture.bgra, b"ABCDEFGH");
        sender.join().unwrap();
        // The end of the file: nobody has the other side open any more.
        assert_eq!(ours.read(&mut [0]).unwrap(), 0);
    }

    /// Asks [`serve`] for [`start_something`] instead of a drawing.
    pub(super) const START_SOMETHING: &[u8] = b"start something";

    /// A thread is as good as a process here: the kernel makes both the
    /// same way, under the same limit.
    pub(super) fn start_something() -> Refusal {
        match std::thread::Builder::new().spawn(|| {}) {
            Ok(_) => Refusal::Empty,
            Err(_) => Refusal::TooComplex,
        }
    }

    #[test]
    fn the_child_cannot_start_another() {
        if rustix::process::getuid().is_root() {
            return; // The limit does not apply.
        }
        let mut helper = Helper::start().unwrap();
        let mut answer = |bytes: &[u8]| helper.draw(bytes, Fit::Own, TIME, NEVER);
        assert!(answer(&svg(8, "")).is_ok());
        assert_eq!(answer(START_SOMETHING).unwrap_err(), Refusal::TooComplex);
        assert!(answer(&svg(8, "")).is_ok());
    }

    /// Every SVG under a folder, drawn here and by a helper:
    /// `DUET_SVGS=/usr/share/icons cargo nextest run -p duet-ui
    /// --run-ignored only --no-capture survey`
    #[test]
    #[ignore = "needs a folder of trusted SVGs"]
    fn survey() {
        let mut folders = vec![std::path::PathBuf::from(
            std::env::var_os("DUET_SVGS").unwrap(),
        )];
        let (mut same, mut different, mut refused) = (0, 0, 0);
        let mut spent = Duration::ZERO;
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                let path = entry.path();
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    folders.push(path);
                    continue;
                }
                if !kind.is_file() || path.extension().is_none_or(|e| e != "svg" && e != "svgz") {
                    continue;
                }
                let bytes = std::fs::read(&path).unwrap();
                let here = decode_svg(&bytes, Fit::Own);
                let started = Instant::now();
                let there = draw(&bytes, NEVER);
                spent += started.elapsed();
                match (here, there) {
                    (Ok(a), Ok(b)) if a.width == b.width && a.bgra == b.bgra => same += 1,
                    (Err(a), Err(b)) if a == b => refused += 1,
                    (_, there) => {
                        different += 1;
                        eprintln!("{}: {:?}", path.display(), there.err());
                    }
                }
            }
        }
        eprintln!(
            "SURVEY same {same}, refused by both {refused}, different {different}, {spent:?}"
        );
        assert_eq!(different, 0);
    }
}
