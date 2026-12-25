// SPDX-License-Identifier: MIT
//! Running a command line with its output captured (T-5.3.5, FR-TOOL-06):
//! the process half of the command line's Enter, kept here, GPUI-free and
//! testable, next to [`crate::launch`] (which handles Shift+Enter's
//! terminal window).
//!
//! The child runs `shell -c line` in its **own session** (`setsid`), so
//! it has no controlling terminal: it can never read from, or be stopped
//! by, the terminal Duet itself was started from, and a Ctrl+C typed
//! there never reaches it (nor does the child's Ctrl+C reach Duet).
//! A program that insists on a terminal (`sudo` asking for a password,
//! `vim`) fails with its own "no terminal" message instead of hanging.
//!
//! stdout and stderr share one pipe, so their order is kept. The reader
//! reports complete lines as [`RunEvent::Line`]; the unterminated tail (a
//! prompt such as `Continue? [y/N] `, or a `\r` progress bar) is kept in
//! a shared, bounded slot the caller reads with [`OutputTail::text`] when
//! a [`RunEvent::Partial`] says it changed -- one notification at a time,
//! so a progress bar can't flood the caller.
//!
//! **stdin is a pipe the caller keeps open** while the command runs:
//! [`RunControl::send_line`] answers a prompt (`read`, `rm -i`, Python's
//! `input()`), [`RunControl::close_input`] sends end-of-file, and
//! [`RunControl::interrupt`] signals the whole process group, SIGINT
//! first and SIGKILL on the second call. Dropping the control (or
//! [`RunControl::hang_up`], for a quitting application, where nothing is
//! dropped) sends SIGHUP to a group that is still running, as closing a
//! terminal would.
//!
//! **Limits.** Signals only reach the command's process group. Something
//! it started that left the group (`setsid`, a daemon, `timeout`'s own
//! group) survives Ctrl+C; something left behind in the group after the
//! shell exited (`cmd &`) can no longer be signalled, because the group
//! id is only trusted while the shell is unreaped. Neither is ever
//! claimed killed: [`RunEvent::Exited`] says whether the output pipe is
//! still open and whether the group still has members, and
//! [`RunEvent::OutputClosed`] follows when the last writer is gone.
//!
//! Everything here blocks: [`RunStart::run`] spawns and returns at once,
//! but must itself be called off the UI thread (it forks, resolves the
//! shell and changes directory). The control calls are a channel send,
//! a short lock or a `kill(2)`, none of which waits on anything.

use std::io::Write as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};

/// How long the waiter gives the output reader, once the shell has
/// exited, to drain the pipe before reporting the exit. Something still
/// holding the pipe after that (`cmd &`) keeps writing; its lines arrive
/// after the exit, then [`RunEvent::OutputClosed`].
const DRAIN_GRACE: Duration = Duration::from_millis(250);

/// The longest unterminated tail kept. Output without newlines past this
/// (`head -c 4M /dev/zero | tr '\0' x`) is cut into lines of this size,
/// so neither memory nor the cost of each read grows with it.
pub const TAIL_CAP: usize = 8 * 1024;

/// How a captured command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    /// It exited with this status code.
    Code(i32),
    /// It was killed by this signal number.
    Signal(i32),
    /// It never started (the error is in the output).
    Unknown,
}

impl RunStatus {
    /// Classifies a std exit status: a code, else the terminating
    /// signal, else [`RunStatus::Unknown`].
    pub fn from_std(status: std::process::ExitStatus) -> Self {
        use std::os::unix::process::ExitStatusExt as _;
        match (status.code(), status.signal()) {
            (Some(code), _) => Self::Code(code),
            (None, Some(sig)) => Self::Signal(sig),
            _ => Self::Unknown,
        }
    }

    /// Exit code 0, and nothing else.
    pub fn is_success(self) -> bool {
        self == Self::Code(0)
    }
}

/// What a running command reports, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEvent {
    /// A complete output line, without its `\n` (or `\r\n`); for a line
    /// rewritten with `\r`, only its last version.
    Line(String),
    /// The unterminated tail changed: read it with [`OutputTail::text`].
    /// At most one is outstanding until the tail is read.
    Partial,
    /// The shell exited (always sent, once).
    Exited {
        /// How it ended.
        status: RunStatus,
        /// Time from spawn to exit.
        elapsed: Duration,
        /// The output pipe is still open: something the command started
        /// is still running and may still write. [`RunEvent::OutputClosed`]
        /// follows when it closes.
        output_open: bool,
        /// The command's process group still has members after the shell
        /// was reaped (a background job), which Duet can no longer signal.
        group_alive: bool,
    },
    /// After an `Exited { output_open: true, .. }`: the last writer closed
    /// the pipe.
    OutputClosed,
}

/// What [`RunControl::interrupt`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupt {
    /// SIGINT went to the command's process group, or, if the command had
    /// not started yet, it will not start. Caught in the act of starting it
    /// gets the signal at once, which some shells ignore that early: the
    /// second interrupt always works.
    Interrupted,
    /// A second interrupt: SIGKILL went to the group. Whether everything
    /// is gone shows in [`RunEvent::Exited`] (processes that left the
    /// group are out of reach).
    KillSent,
    /// Nothing to signal: already exited.
    NotRunning,
}

enum InputMsg {
    Line(String),
    Close,
}

#[derive(Default)]
struct ProcState {
    /// The child's pid, which is also its process group (`setsid`).
    pgid: Option<Pid>,
    /// Set (under the lock) while the exited child is still an unreaped
    /// zombie, so a signal is never sent to a recycled group id.
    exited: bool,
    interrupts: u32,
}

impl ProcState {
    /// Signals the group if it is still trusted (module doc).
    fn signal(&self, signal: Signal) -> bool {
        match self.pgid {
            Some(pgid) if !self.exited => rustix::process::kill_process_group(pgid, signal).is_ok(),
            _ => false,
        }
    }
}

#[derive(Default)]
struct Tail {
    bytes: Vec<u8>,
    /// A [`RunEvent::Partial`] is outstanding (sent, tail not yet read).
    notified: bool,
    /// What was taken away of the line that `bytes` goes on with, for
    /// telling a prompt that comes in pieces.
    taken: Vec<u8>,
    /// See [`OutputTail::asked_for_secret`].
    asked: bool,
}

impl Tail {
    /// The unterminated line, what was taken of it included.
    fn whole(&self) -> Vec<u8> {
        [self.taken.as_slice(), &self.bytes].concat()
    }
}

/// Whether a prompt asks for a secret, so the reply is masked. The
/// words are `password`, `passphrase`, `PIN` and `token`, whole words,
/// case-insensitively: the prompt ends with one (ignoring a `:` and
/// blanks: `Password:`, `API token`), or it ends with `:` and has one
/// earlier (`Enter passphrase for key 'k':`). `[sudo] …:` is `sudo`'s in
/// any language. Colours and other escape sequences don't count.
pub fn is_secret_prompt(prompt: &str) -> bool {
    in_either_reading(prompt, asks_in_words)
}

/// Whether an output line says that a secret was asked for, or could not be:
/// a prompt left behind (`Password:`), or any message of `sudo` or `doas`,
/// whatever its language. Lines that only mention a password don't count.
fn is_missed_secret_prompt(line: &str) -> bool {
    in_either_reading(line, |line| {
        let line = line.trim();
        (line.ends_with(':') && asks_in_words(line))
            || line.starts_with("sudo:")
            || line.starts_with("doas:")
    })
}

/// [`is_secret_prompt`] for plain text.
fn asks_in_words(prompt: &str) -> bool {
    const WORDS: [&str; 4] = ["password", "passphrase", "pin", "token"];
    let trimmed = prompt.trim_end();
    let colon = trimmed.ends_with(':');
    let lower = trimmed.trim_end_matches(':').trim_end().to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    match words.last() {
        Some(last) if WORDS.contains(last) => true,
        _ => {
            colon
                && (trimmed.trim_start().starts_with("[sudo]")
                    || words.iter().any(|w| WORDS.contains(w)))
        }
    }
}

/// `judge` of `text` as a terminal would show it. An escape sequence or
/// another control character may stand inside a word (a colour) or between
/// two (moving the cursor): it is left out in one reading, a blank in the
/// other.
fn in_either_reading(text: &str, judge: impl Fn(&str) -> bool) -> bool {
    if !text.contains(char::is_control) {
        return judge(text);
    }
    judge(&without_escapes(text, "")) || judge(&without_escapes(text, " "))
}

/// `text` with `gap` for each escape sequence and control character; a
/// backspace takes the character before it away.
fn without_escapes(text: &str, gap: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        rest = match c {
            '\x1b' => after_escape(after),
            '\u{9b}' => after_csi(after),
            '\x08' => {
                out.pop();
                rest = after;
                continue;
            }
            c if c == '\t' || !c.is_control() => {
                out.push(c);
                rest = after;
                continue;
            }
            _ => after,
        };
        out.push_str(gap);
    }
    out
}

/// What follows the escape sequence whose ESC came just before `text`. An
/// ESC inside one starts the next.
fn after_escape(text: &str) -> &str {
    let mut chars = text.chars();
    match chars.next() {
        Some('[') => after_csi(chars.as_str()),
        // OSC and the like (titles, links): up to BEL, ST or ESC \. One that
        // doesn't end hides nothing: only its start is dropped.
        Some(']' | 'P' | '_' | '^' | 'X') => {
            let body = chars.as_str();
            match body.find(['\x07', '\u{9c}', '\x1b']) {
                Some(end) => {
                    let end = &body[end..];
                    end.strip_prefix("\x1b\\")
                        .or_else(|| end.strip_prefix(['\x07', '\u{9c}']))
                        .unwrap_or(body)
                }
                None => body,
            }
        }
        // A character set and the like: one more character.
        Some(' '..='/') => {
            let end = text.trim_start_matches(|c| (' '..='/').contains(&c));
            end.strip_prefix(|c| c != '\x1b').unwrap_or(end)
        }
        Some('\x1b') | None => text,
        Some(_) => chars.as_str(),
    }
}

/// What follows a CSI sequence (colours, cursor): it goes up to its final
/// character.
fn after_csi(text: &str) -> &str {
    match text.find(|c| ('@'..='~').contains(&c) || c == '\x1b') {
        Some(end) => text[end..]
            .strip_prefix(|c| c != '\x1b')
            .unwrap_or(&text[end..]),
        None => "",
    }
}

/// Whether `bytes`, a line `ended` by a line break or not yet, asks for a
/// secret, or did before a `\r` rewrote it.
fn asks_for_secret(bytes: &[u8], ended: bool) -> bool {
    bytes.split(|&b| b == b'\r').any(|part| {
        let part = String::from_utf8_lossy(part);
        is_missed_secret_prompt(&part) || (!ended && is_secret_prompt(&part))
    })
}

/// The unterminated output of a run, readable after the run's
/// [`RunControl`] is gone (a background job may still be writing).
#[derive(Clone, Default)]
pub struct OutputTail(Arc<Mutex<Tail>>);

impl OutputTail {
    fn lock(&self) -> MutexGuard<'_, Tail> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The current unterminated tail (`None` when empty), and clears the
    /// outstanding [`RunEvent::Partial`] so the next change notifies
    /// again. Decoded outside the lock.
    pub fn text(&self) -> Option<String> {
        let bytes = {
            let mut tail = self.lock();
            tail.notified = false;
            if tail.bytes.is_empty() {
                return None;
            }
            tail.bytes.clone()
        };
        Some(decode_line(&bytes))
    }

    /// Takes the tail away as a finished line (`None` when empty): the
    /// caller is about to show something after it (`^C`, `^D`).
    pub fn take_text(&self) -> Option<String> {
        let bytes = self.take();
        (!bytes.is_empty()).then(|| decode_line(&bytes))
    }

    /// The command has asked for a secret, or tried to, at any time: told by
    /// the reader as the output comes, so that no prompt is missed that was
    /// answered or over before the caller looked. Set before the event for
    /// that output is sent.
    pub fn asked_for_secret(&self) -> bool {
        self.lock().asked
    }

    /// The unterminated line asks for a secret, also when a first part of it
    /// has been taken away.
    pub fn at_secret_prompt(&self) -> bool {
        let whole = self.lock().whole();
        is_secret_prompt(&decode_line(&whole))
    }

    /// Takes the tail away (it is being answered).
    fn take(&self) -> Vec<u8> {
        let mut tail = self.lock();
        tail.notified = false;
        let bytes = std::mem::take(&mut tail.bytes);
        tail.taken.extend_from_slice(&bytes);
        // What follows an answered secret prompt is a prompt of its own.
        if tail.taken.len() > TAIL_CAP || is_secret_prompt(&decode_line(&tail.taken)) {
            tail.taken.clear();
        }
        bytes
    }
}

/// The caller's handle on a captured command: input and signals.
/// Dropping it closes the command's stdin and hangs up a group that is
/// still running, or keeps a command from starting.
pub struct RunControl {
    input: mpsc::Sender<InputMsg>,
    state: Arc<Mutex<ProcState>>,
    tail: OutputTail,
}

/// The other half, consumed by [`RunStart::run`] off the UI thread.
pub struct RunStart {
    input: mpsc::Receiver<InputMsg>,
    state: Arc<Mutex<ProcState>>,
    tail: OutputTail,
}

/// A connected [`RunControl`] / [`RunStart`] pair; the control works (and
/// queues input) before the process exists.
pub fn run_channel() -> (RunControl, RunStart) {
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(Mutex::new(ProcState::default()));
    let tail = OutputTail::default();
    (
        RunControl {
            input: tx,
            state: state.clone(),
            tail: tail.clone(),
        },
        RunStart {
            input: rx,
            state,
            tail,
        },
    )
}

fn lock_state(state: &Mutex<ProcState>) -> MutexGuard<'_, ProcState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl RunControl {
    /// The run's unterminated output, for [`RunEvent::Partial`].
    pub fn tail(&self) -> OutputTail {
        self.tail.clone()
    }

    /// Writes `text` plus a newline to the command's stdin, and returns
    /// the unterminated output it answers (the prompt, possibly empty).
    /// That output is consumed: the next [`RunEvent::Line`] starts after
    /// it, so the caller shows `prompt + text` as the echoed line, the
    /// way a terminal would.
    pub fn send_line(&self, text: &str) -> String {
        let prompt = self.tail.take();
        let _ = self.input.send(InputMsg::Line(format!("{text}\n")));
        decode_line(&prompt)
    }

    /// Closes the command's stdin (end-of-file, what Ctrl+D is in a
    /// terminal).
    pub fn close_input(&self) {
        let _ = self.input.send(InputMsg::Close);
    }

    /// Signals the command's process group: SIGINT the first time,
    /// SIGKILL after that (for a program that ignores SIGINT).
    pub fn interrupt(&self) -> Interrupt {
        let mut state = lock_state(&self.state);
        if state.exited {
            return Interrupt::NotRunning;
        }
        state.interrupts += 1;
        if state.pgid.is_none() {
            // `RunStart::run` looks at the count.
            return Interrupt::Interrupted;
        }
        let (signal, outcome) = if state.interrupts == 1 {
            (Signal::INT, Interrupt::Interrupted)
        } else {
            (Signal::KILL, Interrupt::KillSent)
        };
        if state.signal(signal) {
            outcome
        } else {
            Interrupt::NotRunning
        }
    }

    /// The command's process group id, once it is running.
    #[cfg(test)]
    pub(crate) fn pgid(&self) -> Option<i32> {
        lock_state(&self.state)
            .pgid
            .map(Pid::as_raw_nonzero)
            .map(|p| p.get())
    }

    /// SIGHUP to the group if it is still running: what closing a
    /// terminal does. A command not started yet does not start any more.
    /// For application quit, where nothing is dropped.
    pub fn hang_up(&self) {
        let mut state = lock_state(&self.state);
        if state.pgid.is_none() && !state.exited {
            state.interrupts = state.interrupts.max(1);
        }
        state.signal(Signal::HUP);
    }
}

impl Drop for RunControl {
    fn drop(&mut self) {
        self.hang_up();
    }
}

impl RunStart {
    /// Spawns `shell -c line` in `cwd` and returns once it is running;
    /// `on_event` then receives its output and, last, its exit (also when
    /// it couldn't start: the error as a `Line`, then `Exited` with
    /// [`RunStatus::Unknown`]). Blocking: call off the UI thread.
    pub fn run<F>(self, shell: &str, line: &str, cwd: &Path, on_event: F)
    where
        F: Fn(RunEvent) + Send + Sync + 'static,
    {
        let on_event: Arc<dyn Fn(RunEvent) + Send + Sync> = Arc::new(on_event);
        let started = Instant::now();
        {
            let mut state = lock_state(&self.state);
            if state.interrupts > 0 {
                state.exited = true;
                drop(state);
                on_event(RunEvent::Exited {
                    status: RunStatus::Signal(Signal::INT.as_raw()),
                    elapsed: Duration::ZERO,
                    output_open: false,
                    group_alive: false,
                });
                return;
            }
        }
        let (mut child, output, stdin) = match spawn_child(shell, line, cwd) {
            Ok(spawned) => spawned,
            Err(message) => {
                report_failure(&*on_event, message);
                return;
            }
        };
        let pgid = Pid::from_child(&child);
        {
            let mut state = lock_state(&self.state);
            state.pgid = Some(pgid);
            // Interrupted while it was being started.
            match state.interrupts {
                0 => {}
                1 => {
                    state.signal(Signal::INT);
                }
                _ => {
                    state.signal(Signal::KILL);
                }
            }
        }

        // stdin: written by its own thread, so a command that never reads
        // can't block anyone but this thread.
        let input = self.input;
        if let Err(err) = std::thread::Builder::new()
            .name("duet-cmd-stdin".to_string())
            .spawn(move || write_input(stdin, &input))
        {
            abort_run(&mut child, &self.state, &*on_event, err);
            return;
        }

        let drain = Arc::new(Mutex::new(DrainState::default()));
        let (drained_tx, drained_rx) = mpsc::channel::<()>();
        let reader_events = on_event.clone();
        let reader_drain = drain.clone();
        let tail = self.tail;
        if let Err(err) = std::thread::Builder::new()
            .name("duet-cmd-output".to_string())
            .spawn(move || {
                read_output(output, &tail, |event| reader_events(event));
                let report_close = {
                    let mut drain = reader_drain.lock().unwrap_or_else(|e| e.into_inner());
                    drain.drained = true;
                    drain.exit_reported
                };
                let _ = drained_tx.send(());
                if report_close {
                    reader_events(RunEvent::OutputClosed);
                }
            })
        {
            abort_run(&mut child, &self.state, &*on_event, err);
            return;
        }

        let state = self.state.clone();
        let waiter_events = on_event.clone();
        let spawned = std::thread::Builder::new()
            .name("duet-cmd-wait".to_string())
            .spawn(move || {
                let status = wait_child(&mut child, &state);
                let exited_at = Instant::now();
                let _ = drained_rx.recv_timeout(DRAIN_GRACE);
                let group_alive = group_outlives(pgid, exited_at + DRAIN_GRACE);
                let output_open = {
                    let mut drain = drain.lock().unwrap_or_else(|e| e.into_inner());
                    drain.exit_reported = !drain.drained;
                    !drain.drained
                };
                waiter_events(RunEvent::Exited {
                    status,
                    elapsed: started.elapsed(),
                    output_open,
                    group_alive,
                });
            });
        if let Err(err) = spawned {
            // The closure (and the `Child` in it) went with the failed
            // spawn, unreaped, so the group id is still trusted: kill it,
            // then reap by pid.
            {
                let mut state = lock_state(&self.state);
                state.signal(Signal::KILL);
                state.exited = true;
            }
            while let Err(rustix::io::Errno::INTR) =
                rustix::process::waitpid(Some(pgid), rustix::process::WaitOptions::empty())
            {
            }
            report_failure(&*on_event, format!("couldn't run the command: {err}"));
        }
    }
}

/// Whether the (former) group still has members once the shell is gone.
/// A signal-0 probe also sees members that were killed together with
/// the shell but are not reaped yet (zombies of an exiting parent), so
/// it is retried every 10 ms until the group is empty (`ESRCH`) or
/// `deadline` passes.
fn group_outlives(pgid: Pid, deadline: Instant) -> bool {
    loop {
        if rustix::process::test_kill_process_group(pgid).is_err() {
            return false;
        }
        if Instant::now() >= deadline {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[derive(Default)]
struct DrainState {
    /// The reader saw end-of-file.
    drained: bool,
    /// `Exited` went out with `output_open: true`.
    exit_reported: bool,
}

fn report_failure(on_event: &(dyn Fn(RunEvent) + Send + Sync), message: String) {
    on_event(RunEvent::Line(message));
    on_event(RunEvent::Exited {
        status: RunStatus::Unknown,
        elapsed: Duration::ZERO,
        output_open: false,
        group_alive: false,
    });
}

/// A helper thread couldn't start: kill what was started, reap it and
/// report the failure.
fn abort_run(
    child: &mut Child,
    state: &Mutex<ProcState>,
    on_event: &(dyn Fn(RunEvent) + Send + Sync),
    err: std::io::Error,
) {
    lock_state(state).signal(Signal::KILL);
    let _ = wait_child(child, state);
    report_failure(on_event, format!("couldn't run the command: {err}"));
}

type Spawned = (Child, std::io::PipeReader, std::process::ChildStdin);

fn spawn_child(shell: &str, line: &str, cwd: &Path) -> Result<Spawned, String> {
    let (reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
    let writer_err = writer.try_clone().map_err(|e| e.to_string())?;
    let mut command = Command::new(shell);
    command
        .arg("-c")
        .arg(line)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(writer)
        .stderr(writer_err);
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: runs in the forked child before exec and calls only
        // async-signal-safe functions (`setsid`, `sigaction`,
        // `sigemptyset`, `sigprocmask`), touching no memory shared with
        // the parent. `setsid` gives the child its own session and
        // process group and no controlling terminal (module doc);
        // `reset_child_signals` undoes an ignored SIGINT inherited from
        // whatever started Duet.
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid().map_err(std::io::Error::from)?;
                reset_child_signals();
                Ok(())
            });
        }
    }
    let mut child = command.spawn().map_err(|e| format!("{shell}: {e}"))?;
    // `command` still holds the pipe's write ends; drop them so the
    // reader sees end-of-file when the command (and its children) exit.
    drop(command);
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "stdin pipe missing".to_string())?;
    Ok((child, reader, stdin))
}

/// Signals reset to their default action in a child before exec.
const RESET_SIGNALS: [libc::c_int; 9] = [
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTSTP,
    libc::SIGTTIN,
    libc::SIGTTOU,
    libc::SIGPIPE,
    libc::SIGHUP,
    libc::SIGTERM,
    libc::SIGCHLD,
];

/// For a child between fork and exec: the job-control and termination
/// signals back to their default action, and an empty signal mask. An
/// *ignored* signal survives exec, and a POSIX shell can't un-ignore a
/// signal that was ignored when it started -- so when Duet itself was
/// started with SIGINT ignored (a background launch, some session
/// managers, CI), Ctrl+C would never reach the command. Only
/// async-signal-safe calls; errors are ignored (nothing to report to).
pub(crate) fn reset_child_signals() {
    // SAFETY: plain FFI calls on stack values; `sigaction`, `sigemptyset`
    // and `sigprocmask` are async-signal-safe (POSIX.1-2017 §2.4.3).
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in RESET_SIGNALS {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
    }
}

fn write_input(mut stdin: std::process::ChildStdin, input: &mpsc::Receiver<InputMsg>) {
    // Ends on Close, on the control being dropped, or once the command
    // stops reading (EPIPE): either way stdin is closed when this returns.
    while let Ok(InputMsg::Line(text)) = input.recv() {
        if stdin
            .write_all(text.as_bytes())
            .and_then(|()| stdin.flush())
            .is_err()
        {
            return;
        }
    }
}

/// Splits the pipe into [`RunEvent::Line`]s and keeps the unterminated
/// tail in `tail` (bounded by [`TAIL_CAP`]; a bare `\r` restarts it),
/// sending [`RunEvent::Partial`] when it changed and none is outstanding.
/// Nothing is decoded under the lock [`RunControl::send_line`] takes.
fn read_output(mut output: impl std::io::Read, tail: &OutputTail, mut emit: impl FnMut(RunEvent)) {
    let mut buf = [0u8; 8192];
    let mut lines: Vec<Vec<u8>> = Vec::new();
    loop {
        let n = match output.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut before = Vec::new();
        let mut rest = Vec::new();
        let (notify, asked) = {
            let mut tail = tail.lock();
            tail.bytes.extend_from_slice(&buf[..n]);
            let mut start = 0;
            while let Some(off) = tail.bytes[start..].iter().position(|&b| b == b'\n') {
                lines.push(tail.bytes[start..start + off].to_vec());
                start += off + 1;
            }
            tail.bytes.drain(..start);
            if start > 0 {
                before = std::mem::take(&mut tail.taken);
            }
            if !tail.asked {
                rest = tail.whole();
            }
            // A `\r` that isn't the last byte (which may be half of a
            // `\r\n`) rewinds the line: keep what follows it.
            let len = tail.bytes.len();
            if let Some(cr) = tail.bytes[..len.saturating_sub(1)]
                .iter()
                .rposition(|&b| b == b'\r')
            {
                tail.bytes.drain(..=cr);
                tail.taken.clear();
            }
            if tail.bytes.len() > TAIL_CAP {
                // Cut at a character boundary: an incomplete UTF-8
                // sequence at the end (up to 3 bytes) stays in the tail.
                let cut = utf8_complete_prefix(&tail.bytes);
                let rest = tail.bytes.split_off(cut);
                lines.push(std::mem::replace(&mut tail.bytes, rest));
            }
            let notify = !tail.bytes.is_empty() && !tail.notified;
            if notify {
                tail.notified = true;
            }
            (notify, tail.asked)
        };
        if !asked {
            let asks = asks_for_secret(&rest, false)
                || lines.iter().enumerate().any(|(ix, line)| match ix {
                    0 => asks_for_secret(&[before.as_slice(), line].concat(), true),
                    _ => asks_for_secret(line, true),
                });
            if asks {
                tail.lock().asked = true;
            }
        }
        for line in lines.drain(..) {
            emit(RunEvent::Line(decode_line(&line)));
        }
        if notify {
            emit(RunEvent::Partial);
        }
    }
    let rest = tail.take();
    if !rest.is_empty() {
        emit(RunEvent::Line(decode_line(&rest)));
    }
}

/// The length of `bytes` without a trailing incomplete UTF-8 sequence
/// (at most 3 bytes: a lead byte and fewer continuation bytes than it
/// announces). Invalid bytes don't count as incomplete.
fn utf8_complete_prefix(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=3.min(len) {
        let byte = bytes[len - back];
        if byte & 0b1100_0000 == 0b1000_0000 {
            continue; // a continuation byte: look further back
        }
        let needed = match byte {
            0b1100_0000..=0b1101_1111 => 2,
            0b1110_0000..=0b1110_1111 => 3,
            0b1111_0000..=0b1111_0111 => 4,
            _ => return len, // ASCII or invalid: nothing pending
        };
        return if needed > back { len - back } else { len };
    }
    len
}

/// One line's bytes as text: lossy UTF-8, only what follows the last
/// `\r` (a progress bar's final state), no trailing `\r`.
fn decode_line(bytes: &[u8]) -> String {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    let bytes = match bytes.iter().rposition(|&b| b == b'\r') {
        Some(cr) => &bytes[cr + 1..],
        None => bytes,
    };
    String::from_utf8_lossy(bytes).into_owned()
}

/// Waits for the child without reaping it first (`WNOWAIT`), marks it
/// exited under the lock [`RunControl::interrupt`] takes, and only then
/// reaps it: the group id can't be recycled while a signal might go out.
fn wait_child(child: &mut Child, state: &Mutex<ProcState>) -> RunStatus {
    let pid = Pid::from_child(child);
    while let Err(rustix::io::Errno::INTR) = rustix::process::waitid(
        WaitId::Pid(pid),
        WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
    ) {}
    lock_state(state).exited = true;
    match child.wait() {
        Ok(status) => RunStatus::from_std(status),
        Err(_) => RunStatus::Unknown,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(20);

    /// Runs `line` in `sh`, lets `script` drive the control once the
    /// child is running, and collects every event until the channel
    /// disconnects -- every thread holding the callback is done, so no
    /// event can still be in flight. Returns the events, the exit
    /// status and the control (kept alive until the end).
    fn run_sh(
        line: &str,
        script: impl FnOnce(&RunControl, &mpsc::Receiver<RunEvent>, &mut Vec<RunEvent>),
    ) -> (Vec<RunEvent>, RunStatus) {
        let dir = tempfile::tempdir().unwrap();
        let (control, start) = run_channel();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        start.run("/bin/sh", line, dir.path(), move |event| {
            let _ = tx.lock().unwrap().send(event);
        });
        let mut events = Vec::new();
        script(&control, &rx, &mut events);
        let deadline = Instant::now() + LONG;
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(event) => events.push(event),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("no end: {events:?}"),
            }
        }
        drop(control);
        let status = events
            .iter()
            .find_map(|e| match e {
                RunEvent::Exited { status, .. } => Some(*status),
                _ => None,
            })
            .expect("an exit");
        (events, status)
    }

    fn wait_for(
        rx: &mpsc::Receiver<RunEvent>,
        events: &mut Vec<RunEvent>,
        mut want: impl FnMut(&RunEvent) -> bool,
    ) {
        loop {
            let event = rx.recv_timeout(LONG).expect("the expected output arrives");
            let hit = want(&event);
            events.push(event);
            if hit {
                return;
            }
        }
    }

    /// Waits until a process named `comm` runs in process group `pgid`
    /// (read from `/proc`). An interrupt sent the instant a command
    /// prints can land while `sh` (dash) is still between its builtin
    /// `echo` and the `exec` of the next program: dash catches SIGINT in
    /// `-c` mode, and a SIGINT caught just before `exec` is lost with the
    /// handler. A user can't press Ctrl+C that fast; the tests interrupt
    /// once the long-running program itself is there, as a user would.
    pub(crate) fn wait_for_program_in_group(pgid: i32, comm: &str) {
        let deadline = Instant::now() + LONG;
        loop {
            let found = std::fs::read_dir("/proc")
                .into_iter()
                .flatten()
                .flatten()
                .any(|entry| {
                    let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                        return false;
                    };
                    // pid (comm) state ppid pgrp ...
                    let Some((head, rest)) = stat.rsplit_once(") ") else {
                        return false;
                    };
                    let name = head.split_once(" (").map(|(_, n)| n);
                    let pgrp = rest
                        .split_whitespace()
                        .nth(2)
                        .and_then(|g| g.parse::<i32>().ok());
                    name == Some(comm) && pgrp == Some(pgid)
                });
            if found {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{comm} never ran in group {pgid}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn lines(events: &[RunEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|e| match e {
                RunEvent::Line(l) => Some(l.as_str()),
                _ => None,
            })
            .collect()
    }

    /// `(output still open, group alive)` from the exit. An exit that
    /// came before the drain finished (`output_open`, a slow machine
    /// past `DRAIN_GRACE`) counts as closed when `OutputClosed` followed:
    /// only a pipe that stayed open after the run ended is "open".
    fn exited(events: &[RunEvent]) -> (bool, bool) {
        let closed_later = events.contains(&RunEvent::OutputClosed);
        events
            .iter()
            .find_map(|e| match e {
                RunEvent::Exited {
                    output_open,
                    group_alive,
                    ..
                } => Some((*output_open && !closed_later, *group_alive)),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn output_lines_status_and_stderr_order() {
        let (events, status) = run_sh("echo one; echo two >&2; printf three; exit 4", |_, _, _| {});
        assert_eq!(status, RunStatus::Code(4));
        assert_eq!(lines(&events), ["one", "two", "three"]);
        assert_eq!(exited(&events), (false, false));
        assert!(!events.contains(&RunEvent::OutputClosed));
    }

    /// The regression the owner hit: an interactive prompt. Before, stdin
    /// was /dev/null and the first `read` failed with end-of-file; now the
    /// prompt is readable as the tail and the answer reaches the command.
    #[test]
    fn a_prompt_is_shown_and_answered_through_stdin() {
        let (events, status) = run_sh(
            "printf 'Name? '; read name; echo \"hello $name\"; read again; echo \"[$again]\"",
            |control, rx, events| {
                let tail = control.tail();
                wait_for(rx, events, |e| {
                    *e == RunEvent::Partial && tail.text().as_deref() == Some("Name? ")
                });
                assert_eq!(control.send_line("duet"), "Name? ", "the prompt it answers");
                assert_eq!(tail.text(), None, "the answered prompt is consumed");
                wait_for(rx, events, |e| *e == RunEvent::Line("hello duet".into()));
                control.close_input();
            },
        );
        assert_eq!(status, RunStatus::Code(0), "{events:?}");
        assert_eq!(lines(&events), ["hello duet", "[]"]);
    }

    /// No controlling terminal: `/dev/tty` can't be opened, so a program
    /// that insists on one fails by itself instead of reading from (or
    /// being stopped by) the terminal Duet was started from.
    #[test]
    fn the_command_has_no_controlling_terminal() {
        let (events, status) = run_sh(
            "if (exec </dev/tty) 2>/dev/null; then echo tty; else echo no-tty; fi",
            |_, _, _| {},
        );
        assert_eq!(status, RunStatus::Code(0));
        assert_eq!(lines(&events), ["no-tty"]);
    }

    /// Ctrl+C on a running command: SIGINT to its whole group (the shell
    /// and what it started), reported as killed by signal 2.
    #[test]
    fn interrupt_signals_the_group_and_reports_the_signal() {
        let (events, status) = run_sh(
            "echo started; sleep 30; echo not-reached",
            |control, rx, events| {
                wait_for(rx, events, |e| *e == RunEvent::Line("started".into()));
                wait_for_program_in_group(control.pgid().unwrap(), "sleep");
                assert_eq!(control.interrupt(), Interrupt::Interrupted);
            },
        );
        assert!(
            matches!(status, RunStatus::Signal(2) | RunStatus::Code(130)),
            "{status:?}"
        );
        assert!(!lines(&events).contains(&"not-reached"));
        assert_eq!(exited(&events), (false, false), "nothing survived");
    }

    /// CI regression: when the process that starts the command has
    /// SIGINT ignored (inherited across exec, and a POSIX shell can't
    /// un-ignore it), Ctrl+C still interrupts, because the child resets
    /// its dispositions and mask before exec. Each test runs in its own
    /// process under nextest; the disposition is restored at the end.
    #[test]
    fn interrupt_works_when_duet_was_started_with_sigint_ignored() {
        // SAFETY: plain FFI; restores the previous disposition below.
        let previous = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
        let (events, status) = run_sh("echo started; sleep 30", |control, rx, events| {
            wait_for(rx, events, |e| *e == RunEvent::Line("started".into()));
            wait_for_program_in_group(control.pgid().unwrap(), "sleep");
            assert_eq!(control.interrupt(), Interrupt::Interrupted);
        });
        unsafe { libc::signal(libc::SIGINT, previous) };
        assert!(
            matches!(status, RunStatus::Signal(2) | RunStatus::Code(130)),
            "{status:?} {events:?}"
        );
    }

    /// A command that ignores SIGINT is killed by the second interrupt.
    #[test]
    fn a_second_interrupt_kills_a_command_that_ignores_sigint() {
        let (events, status) = run_sh(
            "trap '' INT; echo started; sleep 30",
            |control, rx, events| {
                wait_for(rx, events, |e| *e == RunEvent::Line("started".into()));
                assert_eq!(control.interrupt(), Interrupt::Interrupted);
                assert_eq!(control.interrupt(), Interrupt::KillSent);
            },
        );
        assert_eq!(status, RunStatus::Signal(9));
        assert_eq!(exited(&events), (false, false));
    }

    /// Something that left the group survives the kill, and the run says
    /// so instead of claiming it killed everything: the output pipe is
    /// still open at the exit, and `OutputClosed` follows once it ends.
    #[test]
    fn an_escaped_process_is_reported_not_claimed_killed() {
        let (events, status) = run_sh(
            // `setsid` gives the sleeper its own group; it inherits the
            // output pipe and keeps it open for a second.
            // SIGINT is ignored so the second press, not the first, ends
            // the shell.
            "trap '' INT; setsid sh -c 'echo escaped; sleep 1; echo late' & sleep 30",
            |control, rx, events| {
                // Only once it has left the group (it prints after setsid).
                wait_for(rx, events, |e| *e == RunEvent::Line("escaped".into()));
                assert_eq!(control.interrupt(), Interrupt::Interrupted);
                assert_eq!(control.interrupt(), Interrupt::KillSent);
            },
        );
        assert_eq!(status, RunStatus::Signal(9), "the shell itself was killed");
        // The escaped writer holds the pipe for a second, well past the
        // drain grace: the exit says it is open (`exited()` would fold
        // the later `OutputClosed` in).
        assert!(
            events.iter().any(|e| matches!(
                e,
                RunEvent::Exited {
                    output_open: true,
                    ..
                }
            )),
            "the escaped writer kept the pipe open: {events:?}"
        );
        assert_eq!(events.last(), Some(&RunEvent::OutputClosed));
        assert!(lines(&events).contains(&"late"), "its output still arrived");
    }

    /// A background job left in the group outlives the shell; the exit
    /// reports it.
    #[test]
    fn a_background_job_in_the_group_is_reported() {
        let (events, status) = run_sh("sleep 1 >/dev/null 2>&1 & echo done", |_, _, _| {});
        assert_eq!(status, RunStatus::Code(0));
        assert_eq!(exited(&events), (false, true), "pipe closed, group alive");
    }

    #[test]
    fn dropping_the_control_hangs_up_a_running_command() {
        let dir = tempfile::tempdir().unwrap();
        let (control, start) = run_channel();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        start.run("/bin/sh", "echo started; sleep 30", dir.path(), move |e| {
            let _ = tx.lock().unwrap().send(e);
        });
        let mut events = Vec::new();
        wait_for(&rx, &mut events, |e| *e == RunEvent::Line("started".into()));
        drop(control);
        wait_for(&rx, &mut events, |e| matches!(e, RunEvent::Exited { .. }));
        assert!(
            matches!(
                events.last(),
                Some(RunEvent::Exited {
                    status: RunStatus::Signal(1),
                    ..
                })
            ),
            "{events:?}"
        );
    }

    /// Ctrl+C, quitting, or the control being dropped, before the start.
    #[test]
    fn a_command_stopped_before_it_starts_never_does() {
        let dir = tempfile::tempdir().unwrap();
        let stops: [fn(RunControl) -> Option<RunControl>; 3] = [
            |control| {
                assert_eq!(control.interrupt(), Interrupt::Interrupted);
                Some(control)
            },
            |control| {
                control.hang_up();
                Some(control)
            },
            |_| None,
        ];
        for (ix, stop) in stops.into_iter().enumerate() {
            let (control, start) = run_channel();
            let control = stop(control);
            let (tx, rx) = mpsc::channel();
            let tx = Mutex::new(tx);
            // Trying to start this would be reported first.
            start.run("/definitely/not/a/shell", "x", dir.path(), move |e| {
                let _ = tx.lock().unwrap().send(e);
            });
            let first = rx.recv_timeout(LONG).unwrap();
            assert!(
                matches!(
                    first,
                    RunEvent::Exited {
                        status: RunStatus::Signal(2),
                        ..
                    }
                ),
                "{ix}: {first:?}"
            );
            if let Some(control) = control {
                assert_eq!(control.interrupt(), Interrupt::NotRunning);
            }
        }
    }

    #[test]
    fn interrupt_after_exit_does_nothing_and_a_bad_shell_reports_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (control, start) = run_channel();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        start.run("true", "", dir.path(), move |e| {
            let _ = tx.lock().unwrap().send(e);
        });
        let mut events = Vec::new();
        wait_for(&rx, &mut events, |e| matches!(e, RunEvent::Exited { .. }));
        assert_eq!(control.interrupt(), Interrupt::NotRunning, "exited");

        let (_control, start) = run_channel();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        start.run("/definitely/not/a/shell", "x", dir.path(), move |e| {
            let _ = tx.lock().unwrap().send(e);
        });
        let first = rx.recv_timeout(LONG).unwrap();
        assert!(matches!(first, RunEvent::Line(ref m) if m.contains("/definitely/not/a/shell")));
        assert!(matches!(
            rx.recv_timeout(LONG).unwrap(),
            RunEvent::Exited {
                status: RunStatus::Unknown,
                ..
            }
        ));
    }

    /// 4 MB with no newline and a 20 000-step `\r` progress bar: both
    /// finish quickly, with a bounded number of events and a bounded tail.
    #[test]
    fn floods_without_newlines_stay_bounded() {
        let started = Instant::now();
        let (events, status) = run_sh("head -c 4000000 /dev/zero | tr '\\0' x", |_, _, _| {});
        assert_eq!(status, RunStatus::Code(0));
        let cut = lines(&events);
        assert!(cut.iter().all(|l| l.len() <= TAIL_CAP + 8192));
        assert_eq!(cut.iter().map(|l| l.len()).sum::<usize>(), 4_000_000);
        assert!(events.len() < 1500, "{} events", events.len());
        assert!(
            events.iter().filter(|e| **e == RunEvent::Partial).count() <= 1,
            "nobody read the tail: one notification at most"
        );

        let (events, status) = run_sh(
            "i=0; while [ $i -lt 20000 ]; do printf '\\r%d%%' $i; i=$((i+1)); done; echo",
            |_, _, _| {},
        );
        assert_eq!(status, RunStatus::Code(0));
        assert_eq!(lines(&events), ["19999%"], "only the bar's last state");
        assert!(events.len() <= 4, "{events:?}");
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn the_tail_cap_cuts_at_a_character_boundary() {
        assert_eq!(utf8_complete_prefix(b"abc"), 3);
        assert_eq!(utf8_complete_prefix("aé".as_bytes()), 3);
        assert_eq!(utf8_complete_prefix(&"aé".as_bytes()[..2]), 1);
        assert_eq!(utf8_complete_prefix(&"a€".as_bytes()[..3]), 1);
        assert_eq!(utf8_complete_prefix(&"a😀".as_bytes()[..4]), 1);
        assert_eq!(utf8_complete_prefix("a😀".as_bytes()), 5);
        assert_eq!(
            utf8_complete_prefix(b"a\xff"),
            2,
            "invalid: nothing pending"
        );

        // A flood of 3-byte characters with no newline: every cut line is
        // valid UTF-8, nothing is lost or replaced.
        let text = "€".repeat(TAIL_CAP); // 3 * TAIL_CAP bytes
        let tail = OutputTail::default();
        let mut events = Vec::new();
        // Reads of 1000 bytes: cuts fall inside characters.
        struct Chunks<'a>(std::slice::Chunks<'a, u8>);
        impl std::io::Read for Chunks<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let Some(chunk) = self.0.next() else {
                    return Ok(0);
                };
                buf[..chunk.len()].copy_from_slice(chunk);
                Ok(chunk.len())
            }
        }
        read_output(Chunks(text.as_bytes().chunks(1000)), &tail, |e| {
            events.push(e)
        });
        let joined: String = lines(&events).concat();
        assert_eq!(joined, text);
        assert!(!joined.contains('\u{FFFD}'));
        assert!(lines(&events).len() >= 2, "it was cut");
    }

    /// Also when nobody looks before it is over.
    #[test]
    fn a_secret_asked_for_is_told_from_other_output() {
        struct Pieces<'a>(std::slice::Iter<'a, &'a str>, OutputTail);
        impl std::io::Read for Pieces<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let Some(piece) = self.0.next() else {
                    return Ok(0);
                };
                if *piece == "ENTER" {
                    self.1.take();
                    return self.read(buf);
                }
                buf[..piece.len()].copy_from_slice(piece.as_bytes());
                Ok(piece.len())
            }
        }
        let asked = |pieces: &[&str]| {
            let tail = OutputTail::default();
            read_output(Pieces(pieces.iter(), tail.clone()), &tail, |_| {});
            tail.asked_for_secret()
        };
        for pieces in [
            &["Password: "][..],
            &["Password: \n"],
            &["a\nPassword: \r          \rdone\n"],
            &["Enter PIN"],
            &["Pass", "word: "],
            &["Pass", "ENTER", "word: "],
            &["Pass", "ENTER", "wo", "ENTER", "rd: \nb\n"],
            &["[sudo] Passwort für me: "],
            &["sudo: Zum Lesen des Kennworts ist ein Terminal erforderlich\n"],
            &["sudo: a password is required\n"],
            &["doas: a tty is required\n"],
        ] {
            assert!(asked(pieces), "{pieces:?}");
        }
        for pieces in [
            &["password\nmy token\npassword.txt\n"][..],
            &["Name: ", "ENTER", "City: "],
            &["pseudo: x\n"],
            &["Pass", "ENTER", "\n", "word: "],
        ] {
            assert!(!asked(pieces), "{pieces:?}");
        }

        // An answered prompt does not colour the next one on its line.
        let tail = OutputTail::default();
        tail.lock().bytes = b"Password: ".to_vec();
        assert!(tail.at_secret_prompt());
        tail.take();
        tail.lock().bytes = b"Name: ".to_vec();
        assert!(!tail.at_secret_prompt());
    }

    #[test]
    fn output_splitting_handles_partials_crlf_and_carriage_returns() {
        let tail = OutputTail::default();
        let mut events = Vec::new();
        read_output(&b"a\r\nb\n10%\r20%\rpartial"[..], &tail, |e| events.push(e));
        assert_eq!(
            events,
            [
                RunEvent::Line("a".into()),
                RunEvent::Line("b".into()),
                RunEvent::Partial,
                RunEvent::Line("partial".into()),
            ]
        );
        assert_eq!(decode_line(b"1%\r2%\r3%\r"), "3%");
    }
}
