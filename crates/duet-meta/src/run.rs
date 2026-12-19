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
//! stdout and stderr share one pipe, so their order is kept, and the
//! reader reports complete lines plus the unterminated tail (a prompt
//! such as `Continue? [y/N] ` has no newline yet). **stdin is a pipe
//! the caller keeps open** while the command runs: [`RunControl::send_line`]
//! answers a prompt (`read`, `rm -i`, Python's `input()`),
//! [`RunControl::close_input`] sends end-of-file, and
//! [`RunControl::interrupt`] signals the whole process group, SIGINT
//! first and SIGKILL on the second call.
//!
//! Everything here blocks: [`RunStart::run`] spawns and returns at once,
//! but must itself be called off the UI thread (it forks, resolves the
//! shell and changes directory). The control calls are a channel send
//! or a `kill(2)`, neither of which waits on anything.

use std::io::Write as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};

/// How long the waiter gives the output reader, once the shell has
/// exited, to drain the pipe before reporting the exit. A background job
/// (`cmd &`) keeps the pipe open past the shell's exit; its later lines
/// still arrive, after the exit line.
const DRAIN_GRACE: Duration = Duration::from_millis(250);

/// How a captured command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Code(i32),
    Signal(i32),
    /// It never started (the error is in the output).
    Unknown,
}

impl RunStatus {
    pub fn from_std(status: std::process::ExitStatus) -> Self {
        use std::os::unix::process::ExitStatusExt as _;
        match (status.code(), status.signal()) {
            (Some(code), _) => Self::Code(code),
            (None, Some(sig)) => Self::Signal(sig),
            _ => Self::Unknown,
        }
    }

    pub fn is_success(self) -> bool {
        self == Self::Code(0)
    }
}

/// What a running command reports, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEvent {
    /// A complete output line, without its `\n` (or `\r\n`).
    Line(String),
    /// The output so far after the last newline: a prompt waiting for an
    /// answer. Replaced by the next `Partial`, or finished by a `Line`.
    Partial(String),
    Exited {
        status: RunStatus,
        elapsed: Duration,
    },
}

/// What [`RunControl::interrupt`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupt {
    /// SIGINT went to the command's process group.
    Interrupted,
    /// A second interrupt: SIGKILL went to the group.
    Killed,
    /// Nothing to signal: not started yet, or already exited.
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

/// The caller's handle on a captured command: input and signals.
/// Dropping it closes the command's stdin.
pub struct RunControl {
    input: mpsc::Sender<InputMsg>,
    state: Arc<Mutex<ProcState>>,
    pending: Arc<Mutex<Vec<u8>>>,
}

/// The other half, consumed by [`RunStart::run`] off the UI thread.
pub struct RunStart {
    input: mpsc::Receiver<InputMsg>,
    state: Arc<Mutex<ProcState>>,
    pending: Arc<Mutex<Vec<u8>>>,
}

/// A connected [`RunControl`] / [`RunStart`] pair; the control works (and
/// queues input) before the process exists.
pub fn run_channel() -> (RunControl, RunStart) {
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(Mutex::new(ProcState::default()));
    let pending = Arc::new(Mutex::new(Vec::new()));
    (
        RunControl {
            input: tx,
            state: state.clone(),
            pending: pending.clone(),
        },
        RunStart {
            input: rx,
            state,
            pending,
        },
    )
}

impl RunControl {
    /// Writes `text` plus a newline to the command's stdin, and returns
    /// the unterminated output it answers (the prompt, possibly empty).
    /// That output is consumed: the next [`RunEvent::Line`] starts after
    /// it, so the caller shows `prompt + text` as the echoed line, the
    /// way a terminal would.
    pub fn send_line(&self, text: &str) -> String {
        let prompt = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()));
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
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pgid) = state.pgid.filter(|_| !state.exited) else {
            return Interrupt::NotRunning;
        };
        state.interrupts += 1;
        let (signal, outcome) = if state.interrupts == 1 {
            (Signal::INT, Interrupt::Interrupted)
        } else {
            (Signal::KILL, Interrupt::Killed)
        };
        match rustix::process::kill_process_group(pgid, signal) {
            Ok(()) => outcome,
            Err(_) => Interrupt::NotRunning,
        }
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
        let on_event = Arc::new(on_event);
        let started = Instant::now();
        let child = match spawn_child(shell, line, cwd) {
            Ok(child) => child,
            Err(message) => {
                on_event(RunEvent::Line(message));
                on_event(RunEvent::Exited {
                    status: RunStatus::Unknown,
                    elapsed: Duration::ZERO,
                });
                return;
            }
        };
        let (mut child, output, stdin) = child;
        self.state.lock().unwrap_or_else(|e| e.into_inner()).pgid = Some(Pid::from_child(&child));

        // stdin: written by its own thread, so a command that never reads
        // can't block anyone but this thread.
        let input = self.input;
        let _ = std::thread::Builder::new()
            .name("duet-cmd-stdin".to_string())
            .spawn(move || write_input(stdin, &input));

        let (drained_tx, drained_rx) = mpsc::channel::<()>();
        let reader_events = on_event.clone();
        let pending = self.pending;
        let _ = std::thread::Builder::new()
            .name("duet-cmd-output".to_string())
            .spawn(move || {
                read_output(output, &pending, |event| reader_events(event));
                let _ = drained_tx.send(());
            });

        let state = self.state;
        let _ = std::thread::Builder::new()
            .name("duet-cmd-wait".to_string())
            .spawn(move || {
                let status = wait_child(&mut child, &state);
                let _ = drained_rx.recv_timeout(DRAIN_GRACE);
                on_event(RunEvent::Exited {
                    status,
                    elapsed: started.elapsed(),
                });
            });
    }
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
        // SAFETY: `setsid` is async-signal-safe and touches no memory
        // shared with the parent. It gives the child its own session and
        // process group and no controlling terminal (module doc).
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid().map_err(std::io::Error::from)?;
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

/// Splits the pipe into [`RunEvent::Line`]s and [`RunEvent::Partial`]s.
/// `pending` (the unterminated tail) is shared with
/// [`RunControl::send_line`], which takes it when it answers a prompt.
fn read_output(
    mut output: impl std::io::Read,
    pending: &Mutex<Vec<u8>>,
    mut emit: impl FnMut(RunEvent),
) {
    let mut buf = [0u8; 8192];
    loop {
        let n = match output.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.extend_from_slice(&buf[..n]);
        let mut start = 0;
        while let Some(off) = memchr_newline(&pending[start..]) {
            emit(RunEvent::Line(decode_line(&pending[start..start + off])));
            start += off + 1;
        }
        pending.drain(..start);
        if !pending.is_empty() {
            emit(RunEvent::Partial(decode_line(&pending)));
        }
    }
    let pending = std::mem::take(&mut *pending.lock().unwrap_or_else(|e| e.into_inner()));
    if !pending.is_empty() {
        emit(RunEvent::Line(decode_line(&pending)));
    }
}

fn memchr_newline(bytes: &[u8]) -> Option<usize> {
    bytes.iter().position(|&b| b == b'\n')
}

fn decode_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_end_matches('\r')
        .to_string()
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
    state.lock().unwrap_or_else(|e| e.into_inner()).exited = true;
    match child.wait() {
        Ok(status) => RunStatus::from_std(status),
        Err(_) => RunStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `line` in `sh`, feeding `script` to the control once the
    /// child is running, and collects every event until the exit.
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
        loop {
            let event = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the command exits");
            let done = matches!(event, RunEvent::Exited { .. });
            events.push(event);
            if done {
                break;
            }
        }
        let status = match events.last() {
            Some(RunEvent::Exited { status, .. }) => *status,
            _ => unreachable!(),
        };
        (events, status)
    }

    fn wait_for(
        rx: &mpsc::Receiver<RunEvent>,
        events: &mut Vec<RunEvent>,
        want: impl Fn(&RunEvent) -> bool,
    ) {
        loop {
            let event = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the expected output arrives");
            let hit = want(&event);
            events.push(event);
            if hit {
                return;
            }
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

    #[test]
    fn output_lines_status_and_stderr_order() {
        let (events, status) = run_sh("echo one; echo two >&2; printf three; exit 4", |_, _, _| {});
        assert_eq!(status, RunStatus::Code(4));
        assert_eq!(lines(&events), ["one", "two", "three"]);
    }

    /// The regression the owner hit: an interactive prompt. Before, stdin
    /// was /dev/null and the first `read` failed with end-of-file; now the
    /// prompt is reported unterminated and the answer reaches the command.
    #[test]
    fn a_prompt_is_shown_and_answered_through_stdin() {
        let (events, status) = run_sh(
            "printf 'Name? '; read name; echo \"hello $name\"; read again; echo \"[$again]\"",
            |control, rx, events| {
                wait_for(rx, events, |e| *e == RunEvent::Partial("Name? ".into()));
                assert_eq!(control.send_line("duet"), "Name? ", "the prompt it answers");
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
                assert_eq!(control.interrupt(), Interrupt::Interrupted);
            },
        );
        assert!(
            matches!(status, RunStatus::Signal(2) | RunStatus::Code(130)),
            "{status:?}"
        );
        assert!(!lines(&events).contains(&"not-reached"));
    }

    /// A command that ignores SIGINT is killed by the second interrupt.
    #[test]
    fn a_second_interrupt_kills_a_command_that_ignores_sigint() {
        let (_, status) = run_sh(
            "trap '' INT; echo started; sleep 30",
            |control, rx, events| {
                wait_for(rx, events, |e| *e == RunEvent::Line("started".into()));
                assert_eq!(control.interrupt(), Interrupt::Interrupted);
                std::thread::sleep(Duration::from_millis(200));
                assert_eq!(control.interrupt(), Interrupt::Killed);
            },
        );
        assert_eq!(status, RunStatus::Signal(9));
    }

    #[test]
    fn interrupt_after_exit_does_nothing_and_a_bad_shell_reports_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (control, start) = run_channel();
        assert_eq!(control.interrupt(), Interrupt::NotRunning, "not started");
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        start.run("true", "", dir.path(), move |e| {
            let _ = tx.lock().unwrap().send(e);
        });
        while !matches!(
            rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            RunEvent::Exited { .. }
        ) {}
        assert_eq!(control.interrupt(), Interrupt::NotRunning, "exited");

        let (_, start) = run_channel();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        start.run("/definitely/not/a/shell", "x", dir.path(), move |e| {
            let _ = tx.lock().unwrap().send(e);
        });
        let first = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(first, RunEvent::Line(ref m) if m.contains("/definitely/not/a/shell")));
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            RunEvent::Exited {
                status: RunStatus::Unknown,
                ..
            }
        ));
    }

    #[test]
    fn output_splitting_keeps_partials_and_crlf() {
        let mut events = Vec::new();
        read_output(&b"a\r\nb\npartial"[..], &Mutex::default(), |e| {
            events.push(e)
        });
        assert_eq!(
            events,
            [
                RunEvent::Line("a".into()),
                RunEvent::Line("b".into()),
                RunEvent::Partial("partial".into()),
                RunEvent::Line("partial".into()),
            ]
        );
    }
}
