// SPDX-License-Identifier: MIT
//! T-5.3.5: the command line at the bottom of the window (FR-TOOL-06).
//!
//! What it does, in Total Commander's terms:
//!
//! - **Enter** runs the line in the user's shell (`terminal.shell`,
//!   `$SHELL` expanded, `/bin/sh` fallback) with the *active panel's
//!   directory* as cwd. Output is captured line by line, off the UI
//!   thread, into a collapsible pane above the input that shows the last
//!   [`OUTPUT_CAP`] lines, the exit status and the elapsed time. Both
//!   panels reread when the command exits, since commands change
//!   directories. A `cd [dir]` line never reaches the shell: it navigates
//!   the active panel, as TC does. The process half is
//!   `duet_meta::run`: its own session (no controlling terminal), one
//!   pipe for stdout+stderr, stdin a pipe kept open.
//! - **While it runs** (G3 UAT fix: an interactive command used to get
//!   end-of-file at its first prompt, stdin being `/dev/null`): the
//!   prompt shows as the pane's last line, **Enter** sends the field's
//!   text to the command's stdin (echoed after the prompt, never added
//!   to the history), **Ctrl+D** ends its input and **Ctrl+C** with no
//!   text selected interrupts it (SIGINT to its process group; a second
//!   Ctrl+C sends SIGKILL). With text selected Ctrl+C is the text copy.
//! - **While a `cd` is on its way**, and until the lines entered after it
//!   are through, Enter queues whole lines (`Waiting`). They run one by
//!   one, in order, in the folder the `cd` led to, or not at all: then they
//!   are listed above the field and Up recalls them. Enter always empties
//!   the field, whatever becomes of the line, so that what is typed next
//!   can never be joined to it.
//! - **How text gets into the field**, and why it stays one line, for the
//!   folder it was meant for. The field takes no line break, whoever brings
//!   it ([`has_line_break`]), so nothing drops one and joins two lines.
//!   - Typing and input methods: only into the line being typed; text with
//!     a line break is not taken at all.
//!   - Paste (key and menu): [`pasted_line`]; several lines are refused.
//!     There is no middle-click paste and nothing can be dropped here.
//!   - Tab, Shift+Tab: only if the field still holds the line the key was
//!     pressed on, and not while a `cd` or lines wait: the names would be
//!     the old folder's. Further presses change the same line's last word;
//!     Enter and every edit end that.
//!   - Up, Down, Alt+F8, Undo, Redo: whole lines, as [`Draft`]s, which know when
//!     they were begun for a `cd` that failed. Undo is not the widget's,
//!     which mixes up lines; it ends at the last Enter.
//!   - Ctrl+Enter, Ctrl+Shift+Enter, `cmdline.insert_current_path`: one
//!     quoted name at the end of the line being typed, with a space between;
//!     a name with a line break is refused.
//!   - Nothing else: after an error no line is put back.
//! - **Shift+Enter** runs the same line in a terminal window instead
//!   (`duet_meta::TerminalLauncher`, held open until a key, surviving a
//!   Ctrl+C aimed at the command), for commands that need a real
//!   terminal: password prompts, full-screen programs.
//! - **Ctrl+Enter / Ctrl+Shift+Enter** insert the cursor entry's name /
//!   full path, shell-quoted, both from the panel and from inside the
//!   input (`cmdline.insert_name` / `insert_path`).
//! - **Up / Down** recall history; the unsent draft is kept and comes back
//!   at the end. History lives in `$XDG_STATE_HOME/duet/history/cmdline`
//!   (design.md §10), newest last, deduplicated, capped at
//!   [`HISTORY_CAP`], written atomically off the UI thread.
//! - **Tab / Shift+Tab** complete the last token as a path relative to
//!   cwd (files and directories; directories get a `/`), and the first
//!   token also against `$PATH` executables. An ambiguous match extends
//!   to the common prefix and lists candidates under the input; further
//!   Tabs cycle through them, exactly like the path bar.
//! - **Esc** peels one layer: the completion hint, then the text, then
//!   the output pane, then focus goes back to the panel.
//! - **Alt+F8** (TC's `cmdline.history`) focuses the command line and
//!   recalls the last entry -- TC has no dedicated "focus the command
//!   line" key because typed letters go there by default, and here typed
//!   letters are quick-search (FR-NAV-13).
//!
//! Everything that touches the filesystem or a process runs on the core
//! Tokio runtime; the UI thread only formats and renders.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use duet_widgets::compat::cut_with_ellipsis;
use duet_widgets::cut;
use duet_widgets::input::{
    Copy, Cut, Escape, IndentInline, Input, InputEvent, InputState, OutdentInline, Paste, Position,
    Redo, Undo,
};
use duet_widgets::layout::{h_flex, v_flex};
use duet_widgets::theme::{ActiveTheme as _, TokenPalette};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, ClipboardItem, Context, Entity, EntityInputHandler as _, FocusHandle,
    Focusable, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyBinding,
    ParentElement as _, Pixels, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, actions, div,
    px,
};

use duet_meta::run::{Interrupt, OutputTail, RunControl, RunEvent, is_secret_prompt};

use crate::location::{LocalAction, PanelLocation, escape_for_display};
use crate::path_bar::{HINT_VISIBLE, common_prefix, cycle_index, scroll_hint_window};
use crate::workspace::{PanelSide, Workspace};

/// History entries kept (and persisted).
pub(crate) const HISTORY_CAP: usize = 500;
/// Output lines kept for the pane.
pub(crate) const OUTPUT_CAP: usize = 2000;
/// Longest output line kept, in bytes; longer ones are cut with `…`.
pub(crate) const LINE_CAP: usize = 4096;
/// The field's placeholder when no command runs.
const PLACEHOLDER: &str = "Enter: run here \u{b7} Shift+Enter: in a terminal";
/// An answer typed this recently before the command exits is kept as
/// "not sent" instead of dropped, so the rest of the keystrokes can't
/// land in the command field and run (`AnswerField::ended`).
const LATE_TYPING: Duration = Duration::from_secs(1);
/// Edits closer together than this are undone together.
const UNDO_GROUP: Duration = Duration::from_secs(1);
/// Undo steps kept for the line being typed.
const UNDO_CAP: usize = 200;
/// Height of the output pane.
const OUTPUT_PANE_HEIGHT: f32 = 180.0;

actions!(
    duet_command_line,
    [
        RunInTerminal,
        HistoryPrev,
        HistoryNext,
        InsertPath,
        InterruptCommand,
        EndInput
    ]
);

/// The command line's own bindings. `Enter`, `Escape`, `Tab`/`Shift+Tab`
/// are the `Input` widget's own actions, which it propagates for a
/// single-line field, so the `CommandLine` wrapper handles them with
/// `on_action`. `Up`/`Down` are different: the widget consumes `MoveUp`
/// / `MoveDown` without propagating, so history recall binds the keys
/// itself in the `CommandLine > Input` context -- same node, bound after
/// the widget's own bindings, so it takes precedence.
pub(crate) fn bind_command_line_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", HistoryPrev, Some("CommandLine > Input")),
        KeyBinding::new("down", HistoryNext, Some("CommandLine > Input")),
        // While a command runs: Ctrl+C interrupts it unless text is
        // selected, Ctrl+D ends its input. Otherwise both propagate and
        // the widget's own binding (text copy) runs -- GPUI tries the
        // next binding for the same keystroke when a handler propagates.
        KeyBinding::new("ctrl-c", InterruptCommand, Some("CommandLine > Input")),
        // The answer field (a running command's input) has its own
        // context: none of the command line's keys (history, Shift+Enter,
        // insert path) reach it.
        KeyBinding::new("ctrl-c", InterruptCommand, Some("CommandAnswer > Input")),
        KeyBinding::new("ctrl-d", EndInput, Some("CommandAnswer > Input")),
        KeyBinding::new("shift-enter", RunInTerminal, Some("CommandLine")),
        KeyBinding::new("ctrl-shift-enter", InsertPath, Some("CommandLine")),
    ]);
}

// ---------------------------------------------------------------------
// Pure helpers (unit-tested without GPUI)
// ---------------------------------------------------------------------

/// `text` cut to at most `max` characters, with `…` when it was longer.
pub(crate) fn ellipsize(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

/// Whether the command field, which holds one line, must refuse `text`.
fn has_line_break(text: &str) -> bool {
    text.contains(['\n', '\r'])
}

/// What pasting `text` puts into a field for one line: the line, without the
/// line breaks around it. `Err`: how many lines there are.
fn pasted_line(text: &str) -> Result<&str, usize> {
    let text = text.trim_matches(['\n', '\r']);
    if has_line_break(text) {
        Err(text.lines().flat_map(|line| line.split('\r')).count())
    } else {
        Ok(text)
    }
}

/// POSIX single-quoting, only when `s` needs it: a bare word of letters,
/// digits and `-_./+=:@~%,` is left alone, anything else is wrapped in
/// `'...'` with embedded `'` as `'\''`. Empty becomes `''`.
pub(crate) fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./+=:@~%,".contains(c))
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Strips one layer of simple shell quoting from a token the user typed
/// (`'a b'`, `"a b"`, `a\ b`), for completion against real names.
pub(crate) fn shell_unquote(token: &str) -> String {
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
            (Some(_), c) => out.push(c),
            (None, '\'' | '"') => quote = Some(c),
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
            (None, c) => out.push(c),
        }
    }
    out
}

/// `cd`, `cd <dir>` or `cd ~`: the directory to navigate to (`None` for
/// any other line). A bare `cd` goes home. Tolerates surrounding
/// whitespace and a quoted argument.
pub(crate) fn parse_cd(line: &str) -> Option<Option<String>> {
    let trimmed = line.trim();
    if trimmed == "cd" {
        return Some(None);
    }
    let rest = trimmed.strip_prefix("cd")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let arg = rest.trim();
    if arg.is_empty() || arg == "~" {
        return Some(None);
    }
    Some(Some(shell_unquote(arg)))
}

/// Resolves a `cd` target the way a shell would: `~`/`~/x` to home,
/// relative to `cwd`, `.`/`..` folded.
pub(crate) fn resolve_cd_target(
    arg: Option<&str>,
    cwd: &Path,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let raw = match arg {
        None => return home.map(Path::to_path_buf),
        Some(a) => a,
    };
    let joined = if raw == "~" {
        home?.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home?.join(rest)
    } else if raw.starts_with('/') {
        PathBuf::from(raw)
    } else {
        cwd.join(raw)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Some(out)
}

/// Splits a line into the text before the token being completed and the
/// token itself: the last whitespace-separated word, or an empty token
/// when the line ends in whitespace. Returns `(head, token, is_first)`.
pub(crate) fn split_last_token(line: &str) -> (&str, &str, bool) {
    let trimmed_len = line.trim_end().len();
    if trimmed_len < line.len() {
        // Trailing whitespace: completing a fresh, empty token.
        let is_first = line.trim().is_empty();
        return (line, "", is_first);
    }
    let start = line
        .rfind(char::is_whitespace)
        .map(|ix| ix + line[ix..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    let token = &line[start..];
    let is_first = line[..start].trim().is_empty();
    (&line[..start], token, is_first)
}

/// Where a path token's completion looks: the directory to list, the
/// part of the token to keep verbatim in front of the completed name
/// (`~/Doc` -> `~/`, `src/ma` -> `src/`, `ma` -> ``), and the name prefix.
pub(crate) fn split_token_path(
    token: &str,
    cwd: &Path,
    home: Option<&Path>,
) -> (PathBuf, String, String) {
    let (dir_text, prefix) = match token.rfind('/') {
        Some(ix) => (&token[..=ix], &token[ix + 1..]),
        None => ("", token),
    };
    let dir = if dir_text.is_empty() {
        cwd.to_path_buf()
    } else {
        resolve_cd_target(
            Some(
                dir_text
                    .trim_end_matches('/')
                    .max(if dir_text == "/" { "/" } else { "" }),
            ),
            cwd,
            home,
        )
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| cwd.to_path_buf())
    };
    let dir = if dir_text == "/" {
        PathBuf::from("/")
    } else {
        dir
    };
    (dir, dir_text.to_string(), prefix.to_string())
}

/// One completion candidate: the name and whether it is a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) name: String,
    pub(crate) is_dir: bool,
}

/// Completes `prefix` against `candidates` (already filtered to the
/// directory being completed). Returns the text to replace the token
/// with (if anything can be filled in) and the ambiguous matches to
/// show. A unique match is quoted and finished with `/` for a directory
/// or a space for a file; an ambiguous one extends to the common prefix.
pub(crate) fn complete_token(
    dir_text: &str,
    prefix: &str,
    candidates: &[Candidate],
) -> (Option<String>, Vec<Candidate>) {
    let mut matches: Vec<Candidate> = candidates
        .iter()
        .filter(|c| c.name.starts_with(prefix))
        .filter(|c| !c.name.starts_with('.') || prefix.starts_with('.'))
        .cloned()
        .collect();
    matches.sort_by(|a, b| a.name.cmp(&b.name));
    match matches.len() {
        0 => (None, Vec::new()),
        1 => {
            let m = &matches[0];
            let mut text = shell_quote(&format!("{dir_text}{}", m.name));
            text.push(if m.is_dir { '/' } else { ' ' });
            (Some(text), Vec::new())
        }
        _ => {
            let names: Vec<String> = matches.iter().map(|c| c.name.clone()).collect();
            let shared = common_prefix(&names);
            let value = (shared.chars().count() > prefix.chars().count())
                .then(|| format!("{dir_text}{shared}"));
            (value, matches)
        }
    }
}

/// The text a chosen candidate puts into the token position.
pub(crate) fn candidate_text(dir_text: &str, candidate: &Candidate) -> String {
    let mut text = shell_quote(&format!("{dir_text}{}", candidate.name));
    text.push(if candidate.is_dir { '/' } else { ' ' });
    text
}

/// The command history: newest last, no duplicates, capped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct History {
    entries: VecDeque<String>,
}

impl History {
    pub(crate) fn from_lines(text: &str) -> Self {
        let mut history = Self::default();
        for line in text.lines() {
            history.push(line);
        }
        history
    }

    /// Adds `line` as the newest entry, dropping an earlier identical one
    /// and the oldest entries beyond [`HISTORY_CAP`]. Blank lines are
    /// ignored.
    pub(crate) fn push(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        self.entries.retain(|e| e != line);
        self.entries.push_back(line.to_string());
        while self.entries.len() > HISTORY_CAP {
            self.entries.pop_front();
        }
    }

    pub(crate) fn to_text(&self) -> String {
        let mut out = String::new();
        for e in &self.entries {
            out.push_str(e);
            out.push('\n');
        }
        out
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn get(&self, ix: usize) -> Option<&str> {
        self.entries.get(ix).map(String::as_str)
    }

    /// Reads the file, and makes it private if it is not: a command may hold
    /// a secret, and earlier versions left it readable to everybody.
    pub(crate) fn load(path: &Path) -> Self {
        use std::io::Read as _;
        use std::os::unix::fs::PermissionsExt as _;
        let read = || -> std::io::Result<String> {
            let mut file = std::fs::File::open(path)?;
            let meta = file.metadata()?;
            // Not a device: a link to /dev/null keeps no history.
            if meta.is_file()
                && meta.permissions().mode() & 0o077 != 0
                && let Err(err) = file.set_permissions(std::fs::Permissions::from_mode(0o600))
            {
                tracing::warn!(target: "duet_ui::command_line", "the command history stays readable to others: {err}");
            }
            let mut text = String::new();
            file.read_to_string(&mut text)?;
            Ok(text)
        };
        read()
            .map(|text| Self::from_lines(&text))
            .unwrap_or_default()
    }

    pub(crate) fn save(&self, path: &Path) -> duet_config::Result<()> {
        duet_config::atomic_write_private(path, &self.to_text())
    }
}

/// A line not entered yet, wherever it is kept: field, recall, undo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Draft {
    text: String,
    /// It was begun for the folder of this `cd`, which failed.
    for_cd: Option<String>,
}

impl From<&str> for Draft {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_string(),
            for_cd: None,
        }
    }
}

impl Draft {
    /// The `cd` it was begun for failed.
    fn strand(&mut self, cd: &str) {
        if !self.text.trim().is_empty() {
            self.for_cd = Some(cd.to_string());
        }
    }
}

/// Undo for the line being typed: whole drafts, so that no step can mix two
/// lines, as the widget's own steps do. Cleared by Enter.
#[derive(Default)]
struct Edits {
    undos: Vec<Draft>,
    redos: Vec<Draft>,
    last: Option<Instant>,
}

impl Edits {
    /// `before` was changed, by typing if `typed`.
    fn push(&mut self, before: Draft, typed: bool) {
        let same = typed && self.last.is_some_and(|at| at.elapsed() < UNDO_GROUP);
        if !same || self.undos.is_empty() {
            if self.undos.len() >= UNDO_CAP {
                self.undos.remove(0);
            }
            self.undos.push(before);
        }
        self.redos.clear();
        self.last = typed.then(Instant::now);
    }

    fn step(&mut self, back: bool, current: Draft) -> Option<Draft> {
        let (from, to) = match back {
            true => (&mut self.undos, &mut self.redos),
            false => (&mut self.redos, &mut self.undos),
        };
        let draft = from.pop()?;
        to.push(current);
        self.last = None;
        Some(draft)
    }
}

/// Up/Down recall cursor over a [`History`]: `None` = on the draft.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Recall {
    position: Option<usize>,
    draft: Draft,
}

impl Recall {
    /// Moves one entry back (`Up`). `current` is what the field holds now
    /// (saved as the draft on leaving it). Returns the text to show.
    pub(crate) fn prev<'a>(&mut self, history: &'a History, current: &Draft) -> Option<&'a str> {
        let next = match self.position {
            None => {
                if history.len() == 0 {
                    return None;
                }
                self.draft = current.clone();
                history.len() - 1
            }
            Some(0) => return history.get(0),
            Some(ix) => ix - 1,
        };
        self.position = Some(next);
        history.get(next)
    }

    /// Moves one entry forward (`Down`); past the newest, the draft comes
    /// back. Returns the text to show, `None` when nothing changes.
    pub(crate) fn next(&mut self, history: &History) -> Option<Draft> {
        let ix = self.position?;
        if ix + 1 < history.len() {
            self.position = Some(ix + 1);
            history.get(ix + 1).map(Draft::from)
        } else {
            self.position = None;
            Some(std::mem::take(&mut self.draft))
        }
    }

    pub(crate) fn reset(&mut self) {
        self.position = None;
        self.draft = Draft::default();
    }

    #[cfg(test)]
    pub(crate) fn position(&self) -> Option<usize> {
        self.position
    }
}

/// `terminal.shell` resolved to a program: `$VAR`/`${VAR}` expanded, and
/// `/bin/sh` when the result is empty or not an executable.
pub(crate) fn resolve_shell(setting: &str) -> String {
    let trimmed = setting.trim();
    let expanded = if let Some(var) = trimmed
        .strip_prefix("${")
        .and_then(|v| v.strip_suffix('}'))
        .or_else(|| trimmed.strip_prefix('$'))
    {
        std::env::var(var).unwrap_or_default()
    } else {
        trimmed.to_string()
    };
    if !expanded.is_empty() && duet_meta::desktop::program_exists(&expanded) {
        expanded
    } else {
        "/bin/sh".to_string()
    }
}

// ---------------------------------------------------------------------
// Running a command
// ---------------------------------------------------------------------

/// How a command ended (`duet_meta::run`, where the process half lives).
pub(crate) use duet_meta::run::RunStatus as ExitStatus;

// ---------------------------------------------------------------------
// The entity
// ---------------------------------------------------------------------

/// A finished or running command, for the output pane's header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunInfo {
    pub(crate) line: String,
    pub(crate) cwd: PathBuf,
    pub(crate) status: Option<(ExitStatus, Duration)>,
}

pub(crate) struct CommandLineState {
    input: Entity<InputState>,
    workspace: WeakEntity<Workspace>,
    /// See [`Self::set_covered`].
    covered: bool,
    tokio_handle: tokio::runtime::Handle,
    shell: String,
    history_path: Option<PathBuf>,
    history: History,
    recall: Recall,
    /// Completion: the directory text kept in front of the candidate, the
    /// head of the line before the token, the candidates, the selection
    /// and the hint window -- see `path_bar.rs` for the same shape.
    completion: Option<CompletionSession>,
    /// A `cd` on its way: until the panel is there, nothing else runs.
    pending_cd: Option<PendingCd>,
    /// Lines entered since, in order, each to run once those before it are
    /// through ([`Self::advance`]).
    waiting: VecDeque<Waiting>,
    /// Where the lines in `waiting` belong: the panel and folder the last
    /// `cd` led to. Anywhere else they don't run.
    waiting_place: Option<(PanelSide, PanelLocation)>,
    /// Something was typed since the last Enter, and may have been taken
    /// back again. A waiting line then starts on Enter only: a command takes
    /// the keyboard, and the line typed next would become its input.
    typed: bool,
    /// A waiting command ran since the last line that ran straight from the
    /// field: the next waiting one adds to its output.
    chained: bool,
    /// What waits, for a row above the field.
    waiting_text: Option<SharedString>,
    /// Lines that were entered and did not run, for a row above the field.
    not_run_text: Option<SharedString>,
    /// Those of them that Up has not brought back yet.
    not_recalled: Vec<String>,
    /// How wide the operation tray has been since it came up. It only grows,
    /// so that the field's end does not move with every new number.
    tray_width: Pixels,
    tray_is_narrow: bool,
    /// What the field holds, as far as its events have told.
    draft: Draft,
    edits: Edits,
    /// Bumped per `cd`, so a late end of an earlier one is told apart.
    cd_seq: u64,
    /// Finished output lines; `SharedString` so a frame clones no text.
    output: VecDeque<SharedString>,
    /// The unterminated tail: a prompt waiting for an answer. Rendered
    /// from `tail` (the runner's shared copy) whenever it changes, so an
    /// answered prompt can't come back from a stale notification.
    partial: Option<SharedString>,
    /// The current run's unterminated output (kept after the exit: a
    /// background job may still be writing).
    tail: Option<OutputTail>,
    run: Option<RunInfo>,
    /// Input and signals for the running command; `None` once it exited
    /// (dropping it closes the command's stdin and hangs up the group).
    control: Option<RunControl>,
    /// Ctrl+C was sent during this run: its non-zero exit is expected.
    interrupted: bool,
    /// While a command runs, its input goes here, never into `input`.
    answer: Option<AnswerField>,
    /// From the first frame of an answer field on: no Enter is for it yet if it
    /// is empty.
    answer_pause: crate::pause::Pause,
    /// Ctrl+C copied a selection during a run; the footer says the next
    /// press stops the command.
    copy_hint: bool,
    /// The pane's footer line, rebuilt on state changes, not per frame.
    footer: Option<SharedString>,
    /// What the answer field's placeholder says.
    placeholder: SharedString,
    /// Bumped per run, so a previous run's late output (a background job
    /// still writing) never lands in the next run's pane.
    run_generation: u64,
    output_visible: bool,
    output_scroll: ScrollHandle,
    _subscription: Subscription,
    /// Hangs up a running command when the application quits (quitting
    /// drops nothing, so `RunControl`'s own `Drop` wouldn't run).
    _quit: Subscription,
}

/// The input of a running command (security review of the G3 fix): a
/// separate `InputState` in the command field's slot, created fresh when
/// the run starts and again after every answer sent, and dropped when
/// the command exits. A typed answer (a password) therefore never enters
/// the command field, its history, completion or undo stack, and the
/// answer's own undo history goes with the field. Wired only to sending
/// (Enter), Ctrl+D and Ctrl+C; while masked, copy and cut are refused.
struct AnswerField {
    input: Entity<InputState>,
    /// The prompt asks for a secret: the field is masked, the echo is
    /// `••••`. Never turned off: the next answer gets a new field.
    masked: bool,
    /// The command ended while this field held text or was being typed
    /// in: it stays, as "not sent", until Enter or Esc discards it, so
    /// the rest of the keystrokes can't run as a command.
    ended: bool,
    last_edit: Option<Instant>,
    _subscription: Subscription,
}

/// A `cd` whose folder the panel does not show yet: it is looked up off the
/// UI thread, and an archive has to be opened. Run at once, a line entered
/// meanwhile would run in the old folder.
struct PendingCd {
    seq: u64,
    /// The `cd` itself, for the notices.
    line: String,
    side: PanelSide,
}

/// A line entered while an earlier one was on its way. Never the answer to
/// a running command: that has a field of its own.
struct Waiting {
    line: String,
    in_terminal: bool,
}

/// `lines` for one row: whole ones, each shortened, the rest counted.
fn list_lines<'a>(lines: impl ExactSizeIterator<Item = &'a str>) -> String {
    const SHOWN: usize = 4;
    let more = lines.len().saturating_sub(SHOWN);
    let shown: Vec<String> = lines
        .take(SHOWN)
        .map(|line| {
            let line = ellipsize(&escape_for_display(line), 48);
            format!("\u{201c}{line}\u{201d}")
        })
        .collect();
    let shown = shown.join(", ");
    match more {
        0 => shown,
        more => format!("{shown} (+{more})"),
    }
}

struct CompletionSession {
    head: String,
    dir_text: String,
    candidates: Vec<Candidate>,
    selected: Option<usize>,
    window_start: usize,
}

impl CommandLineState {
    pub(crate) fn new(
        workspace: WeakEntity<Workspace>,
        tokio_handle: tokio::runtime::Handle,
        shell: String,
        history_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(PLACEHOLDER)
                .validate(|text, _| !has_line_break(text))
        });
        let subscription = cx.subscribe_in(&input, window, Self::on_input_event);
        let quit = cx.on_app_quit(|this: &mut Self, _| {
            if let Some(control) = this.control.as_ref() {
                control.hang_up();
            }
            async {}
        });
        let this = Self {
            input,
            workspace,
            covered: false,
            tokio_handle,
            shell,
            history_path: history_path.clone(),
            history: History::default(),
            recall: Recall::default(),
            completion: None,
            pending_cd: None,
            waiting: VecDeque::new(),
            waiting_place: None,
            typed: false,
            chained: false,
            waiting_text: None,
            not_run_text: None,
            not_recalled: Vec::new(),
            tray_width: Pixels::ZERO,
            tray_is_narrow: false,
            draft: Draft::default(),
            edits: Edits::default(),
            cd_seq: 0,
            output: VecDeque::new(),
            partial: None,
            tail: None,
            run: None,
            control: None,
            interrupted: false,
            answer: None,
            answer_pause: Default::default(),
            copy_hint: false,
            footer: None,
            placeholder: SharedString::new_static(PLACEHOLDER),
            run_generation: 0,
            output_visible: false,
            output_scroll: ScrollHandle::new(),
            _subscription: subscription,
            _quit: quit,
        };
        // History is read off the UI thread and lands whenever it lands;
        // a recall before that just sees an empty history.
        if let Some(path) = history_path {
            let (tx, rx) = tokio::sync::oneshot::channel::<History>();
            this.tokio_handle.spawn_blocking(move || {
                let _ = tx.send(History::load(&path));
            });
            cx.spawn(async move |this, cx| {
                if let Ok(history) = rx.await {
                    let _ = this.update(cx, |this, cx| {
                        // Entries typed before the file arrived win.
                        let mut merged = history;
                        for ix in 0..this.history.len() {
                            if let Some(e) = this.history.get(ix) {
                                merged.push(e);
                            }
                        }
                        this.history = merged;
                        cx.notify();
                    });
                }
            })
            .detach();
        }
        this
    }

    pub(crate) fn value(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    #[cfg(test)]
    pub(crate) fn output_lines(&self) -> impl Iterator<Item = &str> {
        self.output.iter().map(SharedString::as_ref)
    }

    #[cfg(test)]
    pub(crate) fn footer_text(&self) -> Option<&str> {
        self.footer.as_ref().map(SharedString::as_ref)
    }

    /// The lines waiting, and what is said of those that didn't run.
    #[cfg(test)]
    pub(crate) fn waiting_lines(&self) -> Vec<&str> {
        self.waiting.iter().map(|w| w.line.as_str()).collect()
    }

    #[cfg(test)]
    pub(crate) fn waiting_text(&self) -> &str {
        self.waiting_text.as_ref().map_or("", SharedString::as_ref)
    }

    #[cfg(test)]
    pub(crate) fn not_run_text(&self) -> &str {
        self.not_run_text.as_ref().map_or("", SharedString::as_ref)
    }

    #[cfg(test)]
    pub(crate) fn is_masked(&self) -> bool {
        self.answer.as_ref().is_some_and(|a| a.masked)
    }

    /// The answer field's text, if one is shown.
    #[cfg(test)]
    pub(crate) fn answer_value(&self, cx: &App) -> Option<String> {
        self.answer
            .as_ref()
            .map(|a| a.input.read(cx).value().to_string())
    }

    /// An answer field is shown in its "command ended, not sent" state.
    #[cfg(test)]
    pub(crate) fn answer_ended(&self) -> bool {
        self.answer.as_ref().is_some_and(|a| a.ended)
    }

    #[cfg(test)]
    pub(crate) fn placeholder_text(&self) -> &str {
        &self.placeholder
    }

    #[cfg(test)]
    pub(crate) fn partial_line(&self) -> Option<&str> {
        self.partial.as_ref().map(SharedString::as_ref)
    }

    #[cfg(test)]
    pub(crate) fn output_visible(&self) -> bool {
        self.output_visible
    }

    /// A command started with Enter is still running.
    #[cfg(test)]
    pub(crate) fn is_running(&self) -> bool {
        self.control.is_some()
    }

    #[cfg(test)]
    pub(crate) fn run_info(&self) -> Option<&RunInfo> {
        self.run.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn history(&self) -> &History {
        &self.history
    }

    #[cfg(test)]
    pub(crate) fn completion_candidates(&self) -> Vec<String> {
        self.completion
            .as_ref()
            .map(|c| c.candidates.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn history_len(&self) -> usize {
        self.history.len()
    }

    /// Whether something lies over the panels: the field takes no keys then,
    /// though the focus may be in it.
    pub(crate) fn set_covered(&mut self, covered: bool, cx: &mut Context<Self>) {
        if self.covered != covered {
            self.covered = covered;
            cx.notify();
        }
    }

    /// The same for a key that came before that was drawn.
    fn is_covered(&self, cx: &App) -> bool {
        self.covered
            || (self.workspace.upgrade()).is_some_and(|workspace| workspace.read(cx).is_covered())
    }

    pub(crate) fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.answer.as_ref() {
            Some(answer) => answer.input.update(cx, |state, cx| state.focus(window, cx)),
            None => self.input.update(cx, |state, cx| state.focus(window, cx)),
        }
    }

    /// Whether keyboard focus is in the command line (either field).
    pub(crate) fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.input.read(cx).focus_handle(cx).is_focused(window)
            || self
                .answer
                .as_ref()
                .is_some_and(|a| a.input.read(cx).focus_handle(cx).is_focused(window))
    }

    /// Whether the keyboard is here with nothing typed since the Enter after a
    /// `cd` that is still on its way.
    pub(crate) fn only_waits_for_cd(&self, window: &Window, cx: &App) -> bool {
        self.pending_cd.is_some() && self.has_focus(window, cx) && self.value(cx).is_empty()
    }

    /// Shows a fresh, empty answer field (dropping any previous one and
    /// its undo history), focused when the command line had the focus.
    fn new_answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.has_focus(window, cx);
        let placeholder = self.placeholder.clone();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .validate(|text, _| !has_line_break(text))
        });
        let subscription = cx.subscribe_in(&input, window, Self::on_answer_event);
        if focused {
            input.update(cx, |state, cx| state.focus(window, cx));
        }
        self.release_answer(window, cx);
        self.answer = Some(AnswerField {
            input,
            masked: false,
            ended: false,
            last_edit: None,
            _subscription: subscription,
        });
        self.answer_pause = crate::pause::Pause::begun();
        cx.notify();
    }

    /// Drops the answer field (unsent text and undo history with it) and
    /// gives the focus back to the command field if the answer had it.
    fn discard_answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.has_focus(window, cx);
        self.release_answer(window, cx);
        if focused {
            self.input.update(cx, |state, cx| state.focus(window, cx));
        }
        self.refresh_footer();
        cx.notify();
    }

    /// Takes the answer field away, emptied first. gpui-component's
    /// `InputState` and its right-click menu hold each other, so a
    /// dropped field is never freed; emptying it keeps its text out of
    /// what lingers. (Its undo history can't be cleared from outside the
    /// widget and lingers too, unreachable from the UI: `known_issues.md`.)
    fn release_answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(answer) = self.answer.take() {
            answer
                .input
                .update(cx, |state, cx| state.set_value("", window, cx));
        }
    }

    /// The time in which an empty answer is none is over.
    #[cfg(test)]
    pub(crate) fn answer_was_seen(&mut self) {
        self.answer_pause = Default::default();
    }

    #[cfg(test)]
    pub(crate) fn answer_entity(&self) -> Option<gpui::WeakEntity<InputState>> {
        self.answer.as_ref().map(|a| a.input.downgrade())
    }

    fn answer_text(&self, cx: &App) -> String {
        self.answer
            .as_ref()
            .map(|a| a.input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn on_answer_event(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Events from a field already replaced are ignored.
        if self.answer.as_ref().is_none_or(|a| &a.input != input) {
            return;
        }
        match event {
            InputEvent::PressEnter { .. } if self.is_covered(cx) => {}
            // The Enter that started the command, or sent the last answer, may
            // come twice. One after something was typed is none of those.
            InputEvent::PressEnter { .. } if duet_widgets::compat::key_is_held(cx) => {}
            InputEvent::PressEnter { .. }
                if !self.answer_pause.is_over(cx) && self.answer_text(cx).trim().is_empty() => {}
            InputEvent::PressEnter { secondary: false } => self.answer_enter(window, cx),
            InputEvent::Change => {
                if let Some(answer) = self.answer.as_mut() {
                    answer.last_edit = Some(Instant::now());
                }
            }
            _ => {}
        }
    }

    /// Enter in the answer field: send it, or discard it when the command
    /// already ended (nothing runs).
    fn answer_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.answer.as_ref().is_some_and(|a| a.ended) {
            // Those keys may have been meant as a command line.
            self.typed = true;
            self.discard_answer(window, cx);
            self.refresh_waiting(cx);
        } else {
            self.send_input(window, cx);
        }
    }

    /// Writes the field and puts the cursor at the end. The widget's
    /// `set_cursor_position` focuses the input as a side effect; when the
    /// text came from the panel (Ctrl+Enter while browsing) the panel must
    /// keep the focus, so whatever had it before gets it back.
    fn write_field(&mut self, draft: Draft, window: &mut Window, cx: &mut Context<Self>) {
        let had_focus = self.input.read(cx).focus_handle(cx).is_focused(window);
        let previous = window.focused(cx);
        self.typed |= !draft.text.is_empty();
        self.draft = draft;
        self.input.update(cx, |state, cx| {
            state.set_value(self.draft.text.clone(), window, cx);
            state.set_cursor_position(Position::new(0, u32::MAX), window, cx);
        });
        if !had_focus && let Some(previous) = previous {
            window.focus(&previous);
        }
        cx.notify();
    }

    /// Shows `draft` instead of what the field holds; Undo brings that back.
    fn show(&mut self, draft: Draft, window: &mut Window, cx: &mut Context<Self>) {
        if has_line_break(&draft.text) {
            self.push_notice(
                "A name with a line break can\u{2019}t go into the command line.",
                cx,
            );
            return;
        }
        let before = self.current(cx);
        if before != draft {
            self.edits.push(before, false);
        }
        self.write_field(draft, window, cx);
    }

    /// Empties the field for good: neither Undo nor Down brings its text back.
    fn clear_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.write_field(Draft::default(), window, cx);
        self.edits = Edits::default();
        self.recall.reset();
        self.completion = None;
    }

    /// The field's content. Its last change may not have been told yet.
    fn current(&self, cx: &App) -> Draft {
        Draft {
            text: self.value(cx),
            for_cd: self.draft.for_cd.clone(),
        }
    }

    /// Changes the line in the field: it stays the same line.
    fn set_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let for_cd = self.draft.for_cd.clone();
        self.show(Draft { text, for_cd }, window, cx);
    }

    /// Ctrl+Z, Ctrl+Y in the command field. `false`: not shown.
    fn undo(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.answer.is_some() {
            return false;
        }
        let current = self.current(cx);
        if let Some(draft) = self.edits.step(back, current) {
            self.recall.reset();
            self.completion = None;
            self.write_field(draft, window, cx);
        }
        true
    }

    /// Paste into the field shown. The widget would drop the line breaks,
    /// and with them the difference between two commands and one.
    fn paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        match pasted_line(&text) {
            Ok("") => {}
            Ok(line) => {
                let line = line.to_string();
                let field = match self.answer.as_ref() {
                    Some(answer) => answer.input.clone(),
                    None => self.input.clone(),
                };
                field.update(cx, |state, cx| state.replace(line, window, cx));
            }
            Err(lines) if self.answer.is_some() => self.push_notice(
                &format!("{lines} lines can\u{2019}t be pasted as one answer; paste them one by one."),
                cx,
            ),
            Err(lines) => self.push_notice(
                &format!(
                    "{lines} lines can\u{2019}t be pasted into the command line; paste them one by one."
                ),
                cx,
            ),
        }
    }

    /// Whether the line being typed is for a folder the panel may not show
    /// yet: a `cd`, or lines that can hold one, come first.
    pub(crate) fn may_run_elsewhere(&self) -> bool {
        self.pending_cd.is_some() || !self.waiting.is_empty()
    }

    /// Appends `text` (already quoted) plus a separating space, keeping
    /// whatever was typed. Used by the insert-name/path keys.
    pub(crate) fn append_token(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut line = self.value(cx);
        if !line.is_empty() && !line.ends_with(char::is_whitespace) {
            line.push(' ');
        }
        line.push_str(text);
        line.push(' ');
        self.set_text(line, window, cx);
        self.completion = None;
        cx.notify();
    }

    /// Replaces the field's text (palette `cmdline.clear`, tests).
    pub(crate) fn replace_text(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show(text.as_str().into(), window, cx);
        self.completion = None;
        cx.notify();
    }

    fn on_input_event(
        &mut self,
        _input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } if self.is_covered(cx) => {}
            InputEvent::PressEnter { secondary: false } => self.execute(false, window, cx),
            // Ctrl+Enter inside the field: TC's "insert the name under the
            // cursor" works while typing, not only from the panel.
            InputEvent::PressEnter { secondary: true } => {
                self.insert_cursor_name(false, window, cx);
            }
            InputEvent::Change => {
                if !self.waiting.is_empty() {
                    self.refresh_waiting(cx);
                }
                let current = self.value(cx);
                // Written by the command line itself.
                if current == self.draft.text {
                    return;
                }
                self.typed |= !current.is_empty();
                let before = self.draft.clone();
                self.edits.push(before, true);
                if current.trim().is_empty() {
                    self.draft.for_cd = None;
                }
                self.draft.text = current;
                if self.completion.take().is_some() {
                    cx.notify();
                }
                self.recall.reset();
            }
            _ => {}
        }
    }

    /// Ctrl+Enter, Ctrl+Shift+Enter in the field. Once this update is over:
    /// the workspace updates the command line in turn.
    fn insert_cursor_name(&self, full_path: bool, window: &Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            let _ = workspace.update(cx, |ws, cx| {
                ws.insert_cursor_name_into_command_line(full_path, window, cx);
            });
        });
    }

    /// The active panel's location and cursor entry, from the workspace.
    fn panel_context(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<(PanelSide, PanelLocation, Option<String>)> {
        self.workspace
            .update(cx, |ws, cx| ws.command_line_context(cx))
            .ok()
    }

    /// Enter (or Shift+Enter with `in_terminal`): see the module doc.
    pub(crate) fn execute(
        &mut self,
        in_terminal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // While an answer field is shown nothing runs from the command
        // line: plain Enter (palette `cmdline.execute`) goes to the
        // answer, Shift+Enter does nothing.
        if self.answer.is_some() {
            if !in_terminal {
                self.answer_enter(window, cx);
            }
            return;
        }
        let line = self.value(cx).trim().to_string();
        if line.is_empty() {
            if !self.value(cx).is_empty() {
                self.clear_field(window, cx);
            }
            if !in_terminal && !self.waiting.is_empty() {
                self.typed = false;
                self.advance(window, cx);
            }
            return;
        }
        let for_cd = self.draft.for_cd.take();
        self.not_run_text = None;
        self.typed = false;
        self.clear_field(window, cx);
        if let Some(cd) = for_cd {
            self.refuse(vec![line], &cd, cx);
            return;
        }
        if self.pending_cd.is_some() || !self.waiting.is_empty() {
            self.waiting.push_back(Waiting { line, in_terminal });
            self.advance(window, cx);
            return;
        }
        self.chained = false;
        if !self.run_line(line.clone(), in_terminal, window, cx) {
            self.not_run(vec![line], cx);
        }
    }

    /// Runs the first waiting line if nothing is before it any more, and so
    /// on. Not while a line is being typed, nor after one was taken back:
    /// see `typed`.
    fn advance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while self.pending_cd.is_none()
            && self.answer.is_none()
            && !self.typed
            && self.value(cx).trim().is_empty()
            && !self.waiting.is_empty()
        {
            let here = self.panel_context(cx).map(|(side, at, _)| (side, at));
            if here.is_none() || here != self.waiting_place {
                let message = match self.waiting.len() {
                    1 => "The command wasn\u{2019}t run: the panel has gone to another folder."
                        .to_string(),
                    n => format!(
                        "{n} commands weren\u{2019}t run: the panel has gone to another folder."
                    ),
                };
                self.give_up_waiting(cx);
                self.push_notice(&message, cx);
                break;
            }
            let Some(next) = self.waiting.pop_front() else {
                break;
            };
            if !self.run_line(next.line.clone(), next.in_terminal, window, cx) {
                self.waiting.push_front(next);
                self.give_up_waiting(cx);
            }
            // A `cd` prints nothing.
            self.chained |= self.answer.is_some();
        }
        if let Some(pending) = &self.pending_cd
            && !self.waiting.is_empty()
        {
            let side = pending.side;
            let _ = self.workspace.update(cx, |ws, cx| {
                let table = ws.table_on(side, cx);
                table.update(cx, |table, _| table.hold_commands());
            });
        }
        self.refresh_waiting(cx);
    }

    fn refresh_waiting(&mut self, cx: &mut Context<Self>) {
        self.waiting_text = (!self.waiting.is_empty()).then(|| {
            let lines = list_lines(self.waiting.iter().map(|w| w.line.as_str()));
            // The keys first: a long list is cut at its end.
            if self.pending_cd.is_some() || self.answer.is_some() {
                format!("Next (Esc cancels): {lines}").into()
            } else if self.value(cx).trim().is_empty() {
                format!("Enter runs next (Esc cancels): {lines}").into()
            } else {
                format!("Enter: these run first, then your line (Esc cancels): {lines}").into()
            }
        });
        cx.notify();
    }

    /// None of the waiting lines will run.
    fn give_up_waiting(&mut self, cx: &mut Context<Self>) {
        let lines: Vec<String> = self.waiting.drain(..).map(|w| w.line).collect();
        self.refresh_waiting(cx);
        self.not_run(lines, cx);
    }

    /// [`Self::forget_waiting`] if the running command has asked for a
    /// secret, whether or not its prompt was ever shown.
    fn forget_if_asked(&mut self, cx: &mut Context<Self>) {
        if self.control.is_some() && self.tail.as_ref().is_some_and(OutputTail::asked_for_secret) {
            self.forget_waiting(cx);
        }
    }

    /// The running command asks, or asked, for a secret: a line waiting
    /// behind it may be the answer, typed ahead. It is not run, and its text
    /// is neither recorded nor shown any more.
    fn forget_waiting(&mut self, cx: &mut Context<Self>) {
        let count = self.waiting.len();
        if count == 0 {
            return;
        }
        self.waiting.clear();
        self.refresh_waiting(cx);
        self.not_recalled.clear();
        self.not_run_text = Some(match count {
            1 => SharedString::new_static(
                "1 line was not run: it may have been the password the command asks for.",
            ),
            n => format!(
                "{n} lines were not run: the password the command asks for may have been among them."
            )
            .into(),
        });
    }

    /// Shows `lines` as entered but not run, and lets Up recall them. They
    /// don't go back into the field: the user may be typing the next one.
    fn not_run(&mut self, lines: Vec<String>, cx: &mut Context<Self>) {
        if lines.is_empty() {
            return;
        }
        for line in &lines {
            self.history.push(line);
        }
        self.persist_history();
        let count = lines.len();
        self.not_recalled = lines;
        let lines = list_lines(self.not_recalled.iter().map(String::as_str));
        let text = match count {
            1 => format!("Not run (Up recalls): {lines}"),
            n => format!("Not run ({n}, Up recalls): {lines}"),
        };
        self.not_run_text = Some(text.into());
        cx.notify();
    }

    /// [`Self::not_run`] because `cd` led nowhere.
    fn refuse(&mut self, lines: Vec<String>, cd: &str, cx: &mut Context<Self>) {
        let count = lines.len();
        self.not_run(lines, cx);
        let cd = ellipsize(&escape_for_display(cd), 48);
        let message = match count {
            1 => format!(
                "The command wasn\u{2019}t run: the panel isn\u{2019}t where \u{201c}{cd}\u{201d} leads."
            ),
            n => format!(
                "{n} commands weren\u{2019}t run: the panel isn\u{2019}t where \u{201c}{cd}\u{201d} leads."
            ),
        };
        self.push_notice(&message, cx);
    }

    /// Runs `line` in the active panel's folder. `false`: it can't run there.
    fn run_line(
        &mut self,
        line: String,
        in_terminal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((side, location, _)) = self.panel_context(cx) else {
            return false;
        };
        let cd = parse_cd(&line);
        // A command needs a folder on disk to run in. Inside an archive
        // there is none, and running it in the archive's own folder could
        // hit a different file of the same name: only `cd` goes ahead.
        let cwd = location.local_dir().map(Path::to_path_buf);
        if cwd.is_none() && cd.is_none() {
            let _ = self.workspace.update(cx, |ws, cx| {
                ws.require_local(side, LocalAction::RunCommand, window, cx)
            });
            return false;
        }
        self.history.push(&line);
        self.persist_history();

        if let Some(arg) = cd {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let base = location.typed_base();
            match resolve_cd_target(arg.as_deref(), &base, home.as_deref()) {
                Some(target) => {
                    self.cd_seq += 1;
                    let seq = self.cd_seq;
                    self.pending_cd = Some(PendingCd { seq, line, side });
                    let this = cx.weak_entity();
                    let then = move |there, window: &mut Window, cx: &mut App| {
                        let _ = this.update(cx, |this, cx| this.cd_ended(seq, there, window, cx));
                    };
                    let _ = self.workspace.update(cx, |ws, cx| {
                        ws.go_to_typed_path(side, target, then, window, cx);
                    });
                }
                None => {
                    self.push_notice("cd: no home directory", cx);
                    self.give_up_waiting(cx);
                }
            }
            cx.notify();
            return true;
        }

        let Some(cwd) = cwd else {
            return false;
        };
        if in_terminal {
            let plan = duet_meta::LaunchPlan {
                argv: vec![self.shell.clone(), "-c".to_string(), line.clone()],
                cwd: Some(cwd.clone()),
                terminal: true,
                label: line.clone(),
            };
            let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
            self.tokio_handle.spawn_blocking(move || {
                let result = crate::launcher::start(&plan).map_err(|e| e.to_string());
                let _ = tx.send(result);
            });
            cx.spawn(async move |this, cx| {
                if let Ok(Err(message)) = rx.await {
                    let _ = this.update(cx, |this, cx| {
                        this.push_notice(&format!("Couldn't open a terminal: {message}"), cx);
                    });
                }
            })
            .detach();
            cx.notify();
            return true;
        }

        if self.chained {
            // What the lines before it said stays.
            if let Some(partial) = self.partial.take() {
                self.push_output_line(partial);
            }
            if let Some((ExitStatus::Code(code), _)) = self.run.as_ref().and_then(|r| r.status)
                && code != 0
            {
                self.push_output_line(format!("exit {code}").into());
            }
            self.push_output_line(format!("$ {line}").into());
        } else {
            self.output.clear();
        }
        self.partial = None;
        self.output_visible = true;
        self.interrupted = false;
        self.copy_hint = false;
        self.run = Some(RunInfo {
            line: line.clone(),
            cwd: cwd.clone(),
            status: None,
        });
        self.run_generation += 1;
        let generation = self.run_generation;
        let (control, start) = duet_meta::run::run_channel();
        self.tail = Some(control.tail());
        self.control = Some(control);
        self.placeholder =
            format!("Enter sends input, Ctrl+C stops “{}”", ellipsize(&line, 48)).into();
        self.new_answer(window, cx);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<RunEvent>();
        let shell = self.shell.clone();
        // What a test types runs, but reaches no desktop to open a window on.
        #[cfg(test)]
        let line = format!(
            "export DISPLAY= WAYLAND_DISPLAY= DBUS_SESSION_BUS_ADDRESS= XDG_RUNTIME_DIR=; {line}"
        );
        // Spawning resolves the shell and enters `cwd`: off the UI thread.
        // The process then runs on its own threads (`duet_meta::run`).
        self.tokio_handle.spawn_blocking(move || {
            start.run(&shell, &line, &cwd, move |event| {
                let _ = tx.send(event);
            });
        });
        cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = rx.recv().await {
                let keep_going = this
                    .update_in(cx, |this, window, cx| {
                        if this.run_generation == generation {
                            this.apply_run_event(event, window, cx);
                        }
                    })
                    .is_ok();
                if !keep_going {
                    return;
                }
                crate::workspace::yield_once().await;
            }
        })
        .detach();
        self.refresh_footer();
        cx.notify();
        true
    }

    /// The `cd` numbered `seq` is over. `there`: the panel in use shows the
    /// folder it led to, so what was entered for that folder runs now. If not
    /// (no such folder, Esc, another navigation, the user went to another
    /// panel or tab) it doesn't run at all, and neither does a line that was
    /// begun meanwhile.
    fn cd_ended(&mut self, seq: u64, there: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_cd.take_if(|p| p.seq == seq) else {
            return;
        };
        if there {
            self.waiting_place = self.panel_context(cx).map(|(side, at, _)| (side, at));
            self.advance(window, cx);
            return;
        }
        self.draft = self.current(cx);
        self.draft.strand(&pending.line);
        self.recall.draft.strand(&pending.line);
        for draft in self.edits.undos.iter_mut().chain(&mut self.edits.redos) {
            draft.strand(&pending.line);
        }
        let lines: Vec<String> = self.waiting.drain(..).map(|w| w.line).collect();
        self.refresh_waiting(cx);
        if !lines.is_empty() {
            self.refuse(lines, &pending.line, cx);
        }
    }

    /// Masks the answer field when the prompt asks for a secret. Only
    /// ever turns masking on: a sent answer gets a new field, an ended
    /// one is discarded.
    fn mask_answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(answer) = self.answer.as_mut()
            && !answer.masked
            && !answer.ended
        {
            answer.masked = true;
            answer
                .input
                .update(cx, |state, cx| state.set_masked(true, window, cx));
        }
    }

    fn push_output_line(&mut self, text: SharedString) {
        if self.output.len() >= OUTPUT_CAP {
            self.output.pop_front();
        }
        let text = if text.len() > LINE_CAP {
            let mut cut = LINE_CAP;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            format!("{}…", &text[..cut]).into()
        } else {
            text
        };
        self.output.push_back(text);
        self.output_scroll.scroll_to_bottom();
    }

    /// Re-reads the unterminated tail (after a `Partial` or a `Line`).
    fn refresh_partial(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.tail.as_ref().and_then(OutputTail::text);
        let secret = self.control.is_some()
            && text.is_some()
            && self.tail.as_ref().is_some_and(OutputTail::at_secret_prompt);
        self.partial = text.map(|t| {
            if t.len() > LINE_CAP {
                SharedString::from(ellipsize(&t, LINE_CAP))
            } else {
                t.into()
            }
        });
        if secret {
            self.mask_answer(window, cx);
        }
        self.output_scroll.scroll_to_bottom();
    }

    fn apply_run_event(&mut self, event: RunEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Before anything else: at the exit the next line would run.
        self.forget_if_asked(cx);
        match event {
            RunEvent::Line(text) => {
                self.push_output_line(text.into());
                self.refresh_partial(window, cx);
            }
            RunEvent::Partial => self.refresh_partial(window, cx),
            RunEvent::Exited {
                status,
                elapsed,
                output_open,
                group_alive,
            } => {
                if let Some(run) = self.run.as_mut() {
                    run.status = Some((status, elapsed));
                }
                // Never claimed killed when something survived (`duet_meta::run`'s
                // limits): say what is still there.
                if output_open {
                    self.push_output_line(SharedString::new_static(
                        "The command exited; something it started is still running and writing here.",
                    ));
                } else if group_alive {
                    self.push_output_line(SharedString::new_static(
                        "The command exited; something it started is still running in the background.",
                    ));
                }
                // Closes its stdin; nothing more to send or signal.
                self.control = None;
                self.copy_hint = false;
                self.end_answer(window, cx);
                self.refresh_partial(window, cx);
                let stopped = self.interrupted || status == ExitStatus::Unknown;
                // Commands change directories: reread both panels, the
                // way a finished job does.
                let _ = self
                    .workspace
                    .update(cx, |ws, cx| ws.request_panel_refresh(cx));
                if stopped {
                    self.give_up_waiting(cx);
                } else {
                    self.advance(window, cx);
                }
            }
            RunEvent::OutputClosed => {}
        }
        self.refresh_footer();
        cx.notify();
    }

    /// The command exited: drop the answer field, unless it holds text or
    /// was typed in during the last `LATE_TYPING` -- then it stays, masked
    /// if it was, as "not sent", until Enter or Esc discards it, so the
    /// rest of a password typed across the exit never reaches the command
    /// field.
    fn end_answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.has_focus(window, cx);
        let secret_showing = self.partial.as_ref().is_some_and(|p| is_secret_prompt(p));
        let Some(answer) = self.answer.as_mut() else {
            return;
        };
        // A masked field (or a focused one under a secret prompt) always
        // stays: a prompt that timed out before anything was typed must
        // not hand the password typed next to the command field.
        let typing = answer.masked
            || (focused && secret_showing)
            || !answer.input.read(cx).value().is_empty()
            || answer
                .last_edit
                .is_some_and(|at| at.elapsed() < LATE_TYPING);
        if typing {
            answer.ended = true;
            let placeholder = SharedString::new_static(
                "The command ended before this was sent (Esc discards it)",
            );
            self.placeholder = placeholder.clone();
            answer.input.update(cx, |state, cx| {
                state.set_placeholder(placeholder, window, cx)
            });
            cx.notify();
        } else {
            self.discard_answer(window, cx);
        }
    }

    /// The footer under the output: the keys while a command runs, a
    /// hint after a failure that may have needed a terminal. Built here,
    /// on changes, so a frame allocates nothing for it.
    fn refresh_footer(&mut self) {
        self.footer = match self.run.as_ref().and_then(|r| r.status) {
            None if self.run.is_none() => None,
            None if self.copy_hint => Some(SharedString::new_static(
                "Copied. Ctrl+C again stops the command.",
            )),
            None => Some(SharedString::new_static(
                "Enter: send input · Ctrl+D: end input · Ctrl+C: stop (twice: kill)",
            )),
            Some(_) if self.answer.as_ref().is_some_and(|a| a.ended) => {
                Some(SharedString::new_static(
                    "The command ended before this input was sent. Enter or Esc discards it.",
                ))
            }
            Some((ExitStatus::Code(code), _)) if code != 0 && code != 130 && !self.interrupted => {
                Some(
                    format!(
                        "Exit {code}. Needs a terminal? Up, then Shift+Enter runs it in a window."
                    )
                    .into(),
                )
            }
            Some(_) => None,
        };
    }

    /// Enter while a command runs: the field's text (empty is fine, for
    /// "press Enter to continue") goes to the command's stdin, and the
    /// pane shows it after the prompt it answers, as a terminal would --
    /// `••••` instead when the prompt asks for a password. Not recorded
    /// in the history: it may be a reply, not a command. Re-shows the
    /// pane if Esc had hidden it.
    fn send_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(control) = self.control.as_ref() else {
            return;
        };
        // The widget propagates Enter for a single-line field, so the
        // key's own "\n" can already be in the text when `PressEnter`
        // arrives: drop it.
        let value = self.answer_text(cx);
        let text = value.trim_end_matches(['\r', '\n']);
        let at_secret = self.tail.as_ref().is_some_and(OutputTail::at_secret_prompt);
        let prompt = control.send_line(text);
        let secret = at_secret || is_secret_prompt(&prompt);
        let masked = self.answer.as_ref().is_some_and(|a| a.masked);
        let echo = if masked || secret {
            format!("{prompt}••••")
        } else {
            format!("{prompt}{text}")
        };
        // Enter may come before the prompt was heard of; it takes it away.
        if secret {
            self.forget_waiting(cx);
        }
        self.partial = None;
        self.push_output_line(echo.into());
        self.output_visible = true;
        self.copy_hint = false;
        // A new field for the next answer: the sent one's text and undo
        // history go with the old.
        self.new_answer(window, cx);
        self.refresh_footer();
        cx.notify();
    }

    /// Moves the unterminated tail into the output as a finished line,
    /// before a `^C`/`^D` marker.
    fn finish_partial(&mut self) {
        if let Some(text) = self.tail.as_ref().and_then(OutputTail::take_text) {
            self.push_output_line(text.into());
        }
        self.partial = None;
    }

    /// Ctrl+C in the field while a command runs: interrupt it (SIGINT to
    /// its process group, SIGKILL the second time). Returns whether a
    /// command was running (the key was used). The lines waiting behind it
    /// are given up in any case, also when it has just ended by itself: the
    /// key was meant for what the user saw running.
    pub(crate) fn interrupt(&mut self, cx: &mut Context<Self>) -> bool {
        self.forget_if_asked(cx);
        let Some(control) = self.control.as_ref() else {
            return false;
        };
        let marker = match control.interrupt() {
            Interrupt::Interrupted => Some("^C"),
            // Sent, not necessarily done: the exit line says what's left.
            Interrupt::KillSent => Some("^C (kill sent)"),
            Interrupt::NotRunning => None,
        };
        self.interrupted = true;
        self.copy_hint = false;
        self.give_up_waiting(cx);
        if let Some(marker) = marker {
            self.finish_partial();
            self.push_output_line(SharedString::new_static(marker));
        }
        self.output_visible = true;
        self.refresh_footer();
        cx.notify();
        true
    }

    /// Ctrl+C with no command running and no text selected: gives up what
    /// waits, as Esc does. Returns whether there was anything.
    pub(crate) fn interrupt_waiting(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let field = match self.answer.as_ref() {
            Some(answer) => &answer.input,
            None => &self.input,
        };
        let selected = field.clone().update(cx, |state, cx| {
            state
                .selected_text_range(false, window, cx)
                .is_some_and(|sel| !sel.range.is_empty())
        });
        !selected && self.give_up_all(window, cx)
    }

    /// Ctrl+C while a command runs with text selected: copy it (as the
    /// widget would), clear the selection and say that the next press
    /// stops the command. Returns whether it copied.
    fn copy_selection_during_run(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(answer) = self.answer.as_ref().filter(|a| !a.masked && !a.ended) else {
            return false;
        };
        if self.control.is_none() {
            return false;
        }
        let selected = answer.input.clone().update(cx, |state, cx| {
            let range = state
                .selected_text_range(false, window, cx)
                .map(|sel| sel.range)
                .filter(|range| !range.is_empty())?;
            let mut adjusted = None;
            let text = state.text_for_range(range, &mut adjusted, window, cx)?;
            state.set_cursor_position(Position::new(0, u32::MAX), window, cx);
            Some(text)
        });
        let Some(text) = selected else {
            return false;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copy_hint = true;
        self.refresh_footer();
        cx.notify();
        true
    }

    /// Ctrl+D in the field while a command runs: end of its input.
    pub(crate) fn end_input(&mut self, cx: &mut Context<Self>) -> bool {
        if self.control.is_none() {
            return false;
        }
        // First the prompt: a quick command's next output would join it.
        self.finish_partial();
        self.push_output_line(SharedString::new_static("^D"));
        if let Some(control) = self.control.as_ref() {
            control.close_input();
        }
        cx.notify();
        true
    }

    fn persist_history(&self) {
        let Some(path) = self.history_path.clone() else {
            return;
        };
        let history = self.history.clone();
        self.tokio_handle.spawn_blocking(move || {
            if let Err(err) = history.save(&path) {
                tracing::warn!(target: "duet_ui::command_line", "failed to save command history: {err}");
            }
        });
    }

    fn push_notice(&self, message: &str, cx: &mut Context<Self>) {
        let (workspace, message) = (self.workspace.clone(), message.to_string());
        // The workspace may be what is updating the command line.
        cx.defer(move |cx| {
            let _ = workspace.update(cx, |ws, cx| {
                ws.push_pending_notice(crate::workspace::NoticeLevel::Warning, message, cx);
            });
        });
    }

    /// Up: previous history entry (the draft is kept).
    pub(crate) fn history_prev(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.answer.is_some() {
            return;
        }
        let current = self.current(cx);
        if let Some(text) = self.recall.prev(&self.history, &current) {
            // Once all of them were brought back there is nothing to tell.
            if !self.not_recalled.is_empty() {
                self.not_recalled.retain(|line| *line != text);
                if self.not_recalled.is_empty() {
                    self.not_run_text = None;
                }
            }
            let entry = Draft::from(text);
            self.show(entry, window, cx);
            self.completion = None;
            cx.notify();
        }
    }

    /// Down: next history entry, or the draft past the newest.
    pub(crate) fn history_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.answer.is_some() {
            return;
        }
        if let Some(draft) = self.recall.next(&self.history) {
            self.show(draft, window, cx);
            self.completion = None;
            cx.notify();
        }
    }

    /// Whether the panel says that it is opening what the `cd` on its way
    /// leads to; `None` when nothing is being opened there.
    fn cd_is_shown(&self, cx: &App) -> Option<bool> {
        let (pending, ws) = self.pending_cd.as_ref().zip(self.workspace.upgrade())?;
        ws.read(cx).opening_is_shown(pending.side, cx)
    }

    /// Gives up a `cd` on its way and the lines waiting, the one being typed
    /// included. Returns whether there were any.
    fn give_up_all(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let opening = self.cd_is_shown(cx);
        let pending = self.pending_cd.take();
        if pending.is_none() && self.waiting.is_empty() {
            return false;
        }
        self.forget_if_asked(cx);
        let mut lines: Vec<String> = self.waiting.drain(..).map(|w| w.line).collect();
        let draft = self.value(cx).trim().to_string();
        if !draft.is_empty() {
            lines.push(draft);
        }
        self.clear_field(window, cx);
        self.refresh_waiting(cx);
        self.not_run(lines, cx);
        if let Some(pending) = pending {
            if opening.is_some() {
                let message = format!(
                    "\u{201c}{}\u{201d} was given up.",
                    ellipsize(&escape_for_display(&pending.line), 48)
                );
                self.push_notice(&message, cx);
            }
            let _ = self
                .workspace
                .update(cx, |ws, cx| ws.cancel_opening(pending.side, cx));
        }
        true
    }

    /// Esc: one layer at a time -- a `cd` on its way with what waits for it,
    /// hint, text, output pane, then focus back to the panel.
    pub(crate) fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Esc right after `cd` is the way back to the panel: a `cd` that has
        // only just been entered goes on, unless something was entered or
        // begun after it.
        let cd_goes_on = self.pending_cd.is_some()
            && self.waiting.is_empty()
            && self.value(cx).trim().is_empty()
            && self.cd_is_shown(cx) != Some(true);
        if !cd_goes_on && self.give_up_all(window, cx) {
            return;
        }
        // The answer field: an ended one is discarded; typed text is
        // dropped with a fresh field (no undo of it).
        if let Some(answer) = self.answer.as_ref() {
            if answer.ended {
                self.discard_answer(window, cx);
                return;
            }
            if !answer.input.read(cx).value().is_empty() {
                self.new_answer(window, cx);
                return;
            }
        } else if self.completion.take().is_some() {
            cx.notify();
            return;
        }
        if self.answer.is_none() && !self.value(cx).is_empty() {
            self.clear_field(window, cx);
            self.not_run_text = None;
            cx.notify();
            return;
        }
        if self.not_run_text.take().is_some() {
            cx.notify();
            return;
        }
        if self.output_visible {
            self.output_visible = false;
            cx.notify();
            return;
        }
        let _ = self
            .workspace
            .update(cx, |ws, cx| ws.focus_active_panel(window, cx));
    }

    /// Tab: complete the last token, or cycle an existing candidate list.
    pub(crate) fn complete(
        &mut self,
        backwards: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Never on the answer field: a reply (a password) is not a path.
        if self.answer.is_some() {
            return;
        }
        if self.may_run_elsewhere() {
            return;
        }
        if self.completion.is_some() {
            self.cycle(backwards, window, cx);
            return;
        }
        let line = self.value(cx);
        let Some((_, location, _)) = self.panel_context(cx) else {
            return;
        };
        // Names are completed from folders on disk; inside an archive
        // there is nothing to complete against.
        let Some(cwd) = location.local_dir() else {
            return;
        };
        let (head, token, is_first) = split_last_token(&line);
        let head = head.to_string();
        let token = shell_unquote(token);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let (dir, dir_text, prefix) = split_token_path(&token, cwd, home.as_deref());
        let want_commands = is_first && !token.contains('/');
        let command_prefix = prefix.clone();
        #[cfg(test)]
        let gate = Path::new("complete").join(dir.strip_prefix("/").unwrap_or(&dir));
        let (tx, rx) = tokio::sync::oneshot::channel::<Vec<Candidate>>();
        self.tokio_handle.spawn_blocking(move || {
            let mut candidates: Vec<Candidate> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let Ok(name) = entry.file_name().into_string() else {
                        continue;
                    };
                    if duet_vfs::unfinished::is_in_use(&name) {
                        continue;
                    }
                    let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                        || std::fs::metadata(entry.path())
                            .map(|m| m.is_dir())
                            .unwrap_or(false);
                    candidates.push(Candidate { name, is_dir });
                }
            }
            if want_commands && let Some(paths) = std::env::var_os("PATH") {
                for path_dir in std::env::split_paths(&paths) {
                    let Ok(entries) = std::fs::read_dir(&path_dir) else {
                        continue;
                    };
                    for entry in entries.flatten() {
                        let Ok(name) = entry.file_name().into_string() else {
                            continue;
                        };
                        if !name.starts_with(&command_prefix)
                            || candidates.iter().any(|c| c.name == name)
                        {
                            continue;
                        }
                        candidates.push(Candidate {
                            name,
                            is_dir: false,
                        });
                    }
                }
            }
            let _ = tx.send(candidates);
        });
        cx.spawn_in(window, async move |this, cx| {
            let candidates = rx.await.unwrap_or_default();
            #[cfg(test)]
            crate::file_table::listing_gate::pass(&gate).await;
            let _ = this.update_in(cx, |this, window, cx| {
                // Entered or changed meanwhile: this is for another line.
                if this.answer.is_some() || this.value(cx) != line {
                    return;
                }
                let (filled, matches) = complete_token(&dir_text, &prefix, &candidates);
                if let Some(text) = filled {
                    this.set_text(format!("{head}{text}"), window, cx);
                }
                this.completion = if matches.is_empty() {
                    None
                } else {
                    Some(CompletionSession {
                        head,
                        dir_text,
                        candidates: matches,
                        selected: None,
                        window_start: 0,
                    })
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn cycle(&mut self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.completion.as_mut() else {
            return;
        };
        let ix = cycle_index(session.selected, session.candidates.len(), backwards);
        session.selected = Some(ix);
        session.window_start = scroll_hint_window(session.window_start, ix, HINT_VISIBLE);
        let text = format!(
            "{}{}",
            session.head,
            candidate_text(&session.dir_text, &session.candidates[ix])
        );
        self.set_text(text, window, cx);
        cx.notify();
    }

    fn toggle_output(&mut self, cx: &mut Context<Self>) {
        self.output_visible = !self.output_visible;
        cx.notify();
    }
}

impl Focusable for CommandLineState {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.answer.as_ref() {
            Some(answer) => answer.input.read(cx).focus_handle(cx),
            None => self.input.read(cx).focus_handle(cx),
        }
    }
}

/// A line above the field.
fn told_row(
    selector: &'static str,
    text: SharedString,
    color: Hsla,
    tokens: &TokenPalette,
) -> impl IntoElement {
    div()
        .debug_selector(move || selector.into())
        .w_full()
        .px_2()
        .py_0p5()
        .text_size(px(11.))
        .bg(tokens.color.panel_bg_inactive)
        .text_color(color)
        .child(cut_with_ellipsis(div().w_full()).child(text))
}

/// Of the operation tray's text.
const TRAY_TEXT_SIZE: Pixels = px(11.);
/// In a window narrower than this the tray leaves out the speed.
const NARROW_WINDOW: Pixels = px(800.);

impl CommandLineState {
    /// The operation tray (T-5.2.2, FR-OPS-02): nothing while no job is
    /// active. A click opens the manager, as `Ctrl+O` does.
    fn tray(&mut self, window: &Window, cx: &App) -> Option<impl IntoElement + use<>> {
        let narrow = window.viewport_size().width < NARROW_WINDOW;
        if self.tray_is_narrow != narrow {
            self.tray_is_narrow = narrow;
            self.tray_width = Pixels::ZERO;
        }
        let text = self
            .workspace
            .upgrade()
            .and_then(|ws| ws.read(cx).operations_tray_text(!narrow));
        let Some(text) = text.map(SharedString::from) else {
            self.tray_width = Pixels::ZERO;
            return None;
        };
        let font = window.text_style().font();
        let width = cut::width(&text, &font, TRAY_TEXT_SIZE, window).ceil();
        self.tray_width = self.tray_width.max(width);
        let workspace = self.workspace.clone();
        Some(
            div()
                .id("operations-tray")
                .debug_selector(|| "operations-tray".into())
                .flex_none()
                .min_w(self.tray_width)
                .whitespace_nowrap()
                .cursor_pointer()
                .text_size(TRAY_TEXT_SIZE)
                .text_color(TokenPalette::current(cx).color.accent)
                .child(text)
                .on_click(move |_, window, cx| {
                    let _ = workspace.update(cx, |ws, cx| ws.open_operation_manager(window, cx));
                }),
        )
    }
}

impl Render for CommandLineState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::pause::Pause::drawn(self, |this| &mut this.answer_pause, cx);
        let tray = self.tray(window, cx);
        let tokens = TokenPalette::current(cx);
        let hint = self.completion.as_ref().map(|session| {
            let start = session.window_start.min(session.candidates.len());
            let end = (start + HINT_VISIBLE).min(session.candidates.len());
            let before = start;
            let after = session.candidates.len() - end;
            let mut row = h_flex()
                .px_2()
                .gap_2()
                .text_size(px(10.))
                .text_color(tokens.color.statusbar_fg)
                .overflow_hidden();
            if before > 0 {
                row = row.child(SharedString::from(format!("+{before} …")));
            }
            for (ix, c) in session.candidates[start..end].iter().enumerate() {
                let label = if c.is_dir {
                    format!("{}/", c.name)
                } else {
                    c.name.clone()
                };
                let mut item = div().child(SharedString::from(label));
                if Some(start + ix) == session.selected {
                    item = item
                        .font_weight(FontWeight::BOLD)
                        .text_color(tokens.color.panel_fg_active);
                }
                row = row.child(item);
            }
            if after > 0 {
                row = row.child(SharedString::from(format!("… +{after}")));
            }
            row
        });

        let output = (self.output_visible && self.run.is_some()).then(|| {
            let run = self.run.as_ref().expect("checked");
            let (status_text, status_color) = match run.status {
                None => ("running…".to_string(), tokens.color.info),
                Some((status, elapsed)) => {
                    let text = match status {
                        ExitStatus::Code(code) => format!("exit {code}"),
                        ExitStatus::Signal(sig) => format!("killed by signal {sig}"),
                        ExitStatus::Unknown => "failed to start".to_string(),
                    };
                    (
                        format!("{text} · {:.1} s", elapsed.as_secs_f64()),
                        if status.is_success() {
                            tokens.color.success
                        } else {
                            tokens.color.error
                        },
                    )
                }
            };
            let header = h_flex()
                .w_full()
                .px_2()
                .py_0p5()
                .gap_2()
                .items_center()
                .bg(tokens.color.header_bg)
                .text_color(tokens.color.header_fg)
                .text_size(px(11.))
                .child(
                    cut_with_ellipsis(div().flex_1().min_w_0())
                        .debug_selector(|| "cmdline-output-title".into())
                        .child(SharedString::from(format!(
                            "$ {}   ({})",
                            run.line,
                            run.cwd.display()
                        ))),
                )
                .child(
                    div()
                        .flex_none()
                        .text_color(status_color)
                        .child(SharedString::from(status_text)),
                )
                .child(
                    div()
                        .id("cmdline-output-close")
                        .flex_none()
                        .px_1()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_output(cx)))
                        .child("×"),
                );
            // Cheap `Arc` clones, no text copied.
            let lines = self.output.iter().chain(self.partial.iter()).cloned();
            let footer = self.footer.clone();
            v_flex()
                .w_full()
                .border_t_1()
                .border_color(tokens.color.border_default)
                .child(header)
                .child(
                    div()
                        .id("cmdline-output")
                        .w_full()
                        .max_h(px(OUTPUT_PANE_HEIGHT))
                        .overflow_y_scroll()
                        .track_scroll(&self.output_scroll)
                        .px_2()
                        .py_1()
                        .font_family("monospace")
                        .text_size(px(12.))
                        .bg(tokens.color.panel_bg_inactive)
                        .children(lines.map(|l| div().whitespace_nowrap().child(l))),
                )
                .when_some(footer, |this, footer| {
                    this.child(
                        div()
                            .w_full()
                            .px_2()
                            .py_0p5()
                            .text_size(px(10.))
                            .bg(tokens.color.panel_bg_inactive)
                            .text_color(tokens.color.statusbar_fg)
                            .child(footer),
                    )
                })
        });

        let answer = self.answer.as_ref();
        let masked = answer.is_some_and(|a| a.masked);
        let (prefix, field) = match answer {
            Some(a) if a.ended => (SharedString::new_static("not sent ›"), &a.input),
            Some(a) => (SharedString::new_static("input ›"), &a.input),
            None => (SharedString::new_static("$"), &self.input),
        };
        let field = Input::new(field)
            .disabled(self.covered)
            // Not greyed: what lies over it dims it.
            .bg(cx.theme().background);
        v_flex()
            .w_full()
            .key_context(if answer.is_some() {
                "CommandAnswer"
            } else {
                "CommandLine"
            })
            // A masked answer can't be copied or cut, by key or by the
            // widget's context menu: stopped on the way down, before the
            // widget's own handler.
            .when(masked, |this| {
                this.capture_action(|_: &Copy, _, cx| cx.stop_propagation())
                    .capture_action(|_: &Cut, _, cx| cx.stop_propagation())
            })
            .when(!self.covered, |this| {
                // Before the widget's own handlers: see the module doc.
                this.capture_action(cx.listener(|this, _: &Paste, window, cx| {
                    cx.stop_propagation();
                    this.paste(window, cx);
                }))
                .capture_action(cx.listener(|this, _: &Undo, window, cx| {
                    if this.undo(true, window, cx) {
                        cx.stop_propagation();
                    }
                }))
                .capture_action(cx.listener(|this, _: &Redo, window, cx| {
                    if this.undo(false, window, cx) {
                        cx.stop_propagation();
                    }
                }))
                .on_action(cx.listener(|this, _: &Escape, window, cx| this.escape(window, cx)))
                .on_action(cx.listener(|this, _: &IndentInline, window, cx| {
                    this.complete(false, window, cx);
                }))
                .on_action(cx.listener(|this, _: &OutdentInline, window, cx| {
                    this.complete(true, window, cx);
                }))
                .on_action(cx.listener(|this, _: &HistoryPrev, window, cx| {
                    this.history_prev(window, cx);
                }))
                .on_action(cx.listener(|this, _: &HistoryNext, window, cx| {
                    this.history_next(window, cx);
                }))
                .on_action(cx.listener(|this, _: &InterruptCommand, window, cx| {
                    // Not running: propagate to the widget's own Copy.
                    if !this.copy_selection_during_run(window, cx)
                        && !this.interrupt(cx)
                        && !this.interrupt_waiting(window, cx)
                    {
                        cx.propagate();
                    }
                }))
                .on_action(cx.listener(|this, _: &EndInput, _, cx| {
                    if !this.end_input(cx) {
                        cx.propagate();
                    }
                }))
                .on_action(cx.listener(|this, _: &RunInTerminal, window, cx| {
                    this.execute(true, window, cx);
                }))
                .on_action(cx.listener(|this, _: &InsertPath, window, cx| {
                    this.insert_cursor_name(true, window, cx);
                }))
            })
            .when_some(output, |this, output| this.child(output))
            .when_some(self.not_run_text.clone(), |this, text| {
                this.child(told_row(
                    "cmdline-not-run",
                    text,
                    tokens.color.warning_fg,
                    tokens,
                ))
            })
            // Not beside the field: with the tray there, neither had room.
            .when_some(self.waiting_text.clone(), |this, text| {
                this.child(told_row(
                    "cmdline-waiting",
                    text,
                    tokens.color.statusbar_fg,
                    tokens,
                ))
            })
            .child(
                h_flex()
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .bg(tokens.color.panel_bg_active)
                    .border_t_1()
                    .border_color(tokens.color.border_default)
                    .items_center()
                    .child(
                        div()
                            .text_color(tokens.color.accent)
                            .font_weight(FontWeight::BOLD)
                            // Input mode says so in words, not only colour.
                            .child(prefix),
                    )
                    .child(
                        div()
                            .debug_selector(|| "cmdline-field".into())
                            .flex_1()
                            .min_w_0()
                            .child(field),
                    )
                    .children(tray)
                    .when(self.run.is_some() && !self.output_visible, |this| {
                        this.child(
                            div()
                                .id("cmdline-output-show")
                                .flex_none()
                                .text_size(px(11.))
                                .text_color(tokens.color.statusbar_fg)
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_output(cx)))
                                .child("output ▴"),
                        )
                    }),
            )
            .when_some(hint, |this, hint| this.child(hint))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paste_is_one_line_or_none() {
        for one in ["ls", "ls\n", "ls\r\n", "ls\r", "\n\nls\n\n"] {
            assert_eq!(pasted_line(one), Ok("ls"), "{one:?}");
        }
        for two in ["ls\npwd", "ls\r\npwd\r\n", "ls\rpwd", "\nls\npwd\n"] {
            assert_eq!(pasted_line(two), Err(2), "{two:?}");
        }
        assert_eq!(pasted_line("a\n\nb"), Err(3));
        assert_eq!(pasted_line("\r\n"), Ok(""));
    }

    #[test]
    fn undo_goes_back_and_forth_by_whole_drafts() {
        let mut edits = Edits::default();
        edits.push("".into(), true);
        edits.push("l".into(), true);
        edits.push("ls".into(), false);
        assert_eq!(edits.step(true, "ls -a ".into()), Some("ls".into()));
        assert_eq!(edits.step(true, "ls".into()), Some("".into()));
        assert_eq!(edits.step(true, "".into()), None);
        assert_eq!(edits.step(false, "".into()), Some("ls".into()));
        assert_eq!(edits.step(false, "ls".into()), Some("ls -a ".into()));
        assert_eq!(edits.step(false, "ls -a ".into()), None);
    }

    #[test]
    fn secret_prompts_are_recognised_and_long_text_is_ellipsized() {
        for prompt in [
            "Password:",
            "Enter password: ",
            "[sudo] password for me: ",
            "Enter passphrase for key '/home/me/.ssh/id':",
            "PIN: ",
            "API token",
            "New Password :  ",
            "\u{1b}[1mPassword:\u{1b}[0m ",
            "\u{1b}[1;33mEnter PIN\u{1b}[m",
            "\u{1b}]0;title\u{7}\u{1b}(B[sudo] Kennwort f\u{fc}r ich:\u{1b}[K",
            "\u{1b}]8;;http://x\u{1b}\\API\u{1b}]8;;\u{1b}\\ token",
            "\u{1b}]8;;http://x\u{9c}Password\u{1b}]8;;\u{9c}:",
            "Pass\u{1b}[1mword:\u{1b}[",
            // A sequence that never ends, or stands where a blank would.
            "\u{1b}]0;title Password:",
            "\u{1b}]0;title \u{1b}[1mPassword:",
            "done\u{7}Password:",
            "ok\u{1b}[1GPassword:",
            // Bold by overstriking, 8-bit sequences, one cut off by the next.
            "P\u{8}Pa\u{8}as\u{8}ss\u{8}sw\u{8}wo\u{8}or\u{8}rd\u{8}d:",
            "\u{9b}1mPassword:\u{9b}m",
            "\u{1b}\u{1b}[1mPassword:",
            "\u{1b}[1\u{1b}[1mPassword:",
        ] {
            assert!(is_secret_prompt(prompt), "{prompt:?}");
        }
        for prompt in [
            "Name? ",
            "spin:",
            "Continue? [y/N] ",
            "passwords.txt exists",
            "Remove the token file? [y/N] ",
            "\u{1b}[31mspin:\u{1b}[0m",
            // Cut off in the middle of a sequence.
            "\u{1b}[1",
            "\u{1b}",
            "",
        ] {
            assert!(!is_secret_prompt(prompt), "{prompt:?}");
        }
        assert_eq!(ellipsize("abcdef", 3), "abc…");
        assert_eq!(ellipsize("abc", 3), "abc");
        assert_eq!(ellipsize("äöüß", 2), "äö…");
    }

    #[test]
    fn shell_quote_leaves_safe_words_and_quotes_the_rest() {
        assert_eq!(shell_quote("Makefile"), "Makefile");
        assert_eq!(shell_quote("~/src/a-b_c.txt"), "~/src/a-b_c.txt");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("$HOME"), "'$HOME'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_unquote("'a b'"), "a b");
        assert_eq!(shell_unquote("\"a b\""), "a b");
        assert_eq!(shell_unquote("a\\ b"), "a b");
        assert_eq!(shell_unquote("'it'\\''s'"), "it's");
    }

    #[test]
    fn cd_lines_are_recognised_and_resolved() {
        assert_eq!(parse_cd("cd"), Some(None));
        assert_eq!(parse_cd("  cd  "), Some(None));
        assert_eq!(parse_cd("cd ~"), Some(None));
        assert_eq!(parse_cd("cd src"), Some(Some("src".into())));
        assert_eq!(parse_cd("cd 'a b'"), Some(Some("a b".into())));
        assert_eq!(parse_cd("cdx"), None);
        assert_eq!(parse_cd("ls"), None);
        let cwd = Path::new("/home/u/proj");
        let home = Path::new("/home/u");
        assert_eq!(
            resolve_cd_target(None, cwd, Some(home)),
            Some(home.to_path_buf())
        );
        assert_eq!(
            resolve_cd_target(Some("src"), cwd, Some(home)),
            Some("/home/u/proj/src".into())
        );
        assert_eq!(
            resolve_cd_target(Some(".."), cwd, Some(home)),
            Some("/home/u".into())
        );
        assert_eq!(
            resolve_cd_target(Some("~/x"), cwd, Some(home)),
            Some("/home/u/x".into())
        );
        assert_eq!(
            resolve_cd_target(Some("/etc/./x/../y"), cwd, None),
            Some("/etc/y".into())
        );
        assert_eq!(resolve_cd_target(None, cwd, None), None);
    }

    #[test]
    fn last_token_and_its_path_parts_are_split_like_a_shell() {
        assert_eq!(split_last_token("make"), ("", "make", true));
        assert_eq!(split_last_token("cat src/ma"), ("cat ", "src/ma", false));
        assert_eq!(split_last_token("ls "), ("ls ", "", false));
        assert_eq!(split_last_token(""), ("", "", true));
        let cwd = Path::new("/w");
        let home = Path::new("/h");
        assert_eq!(
            split_token_path("ma", cwd, Some(home)),
            (PathBuf::from("/w"), "".into(), "ma".into())
        );
        assert_eq!(
            split_token_path("src/ma", cwd, Some(home)),
            (PathBuf::from("/w/src"), "src/".into(), "ma".into())
        );
        assert_eq!(
            split_token_path("~/Doc", cwd, Some(home)),
            (PathBuf::from("/h"), "~/".into(), "Doc".into())
        );
        assert_eq!(
            split_token_path("/et", cwd, Some(home)),
            (PathBuf::from("/"), "/".into(), "et".into())
        );
        assert_eq!(
            split_token_path("/etc/ho", cwd, None),
            (PathBuf::from("/etc"), "/etc/".into(), "ho".into())
        );
    }

    #[test]
    fn complete_token_handles_unique_ambiguous_hidden_and_quoting() {
        let c = |name: &str, is_dir: bool| Candidate {
            name: name.into(),
            is_dir,
        };
        let names = vec![
            c("Makefile", false),
            c("main.rs", false),
            c("my dir", true),
            c(".hidden", false),
        ];
        assert_eq!(
            complete_token("", "Mak", &names),
            (Some("Makefile ".into()), vec![])
        );
        assert_eq!(
            complete_token("src/", "my", &names),
            (Some("'src/my dir'/".into()), vec![])
        );
        let (filled, matches) = complete_token("", "m", &names);
        assert_eq!(filled, None, "'main.rs' and 'my dir' share only 'm'");
        assert_eq!(matches.len(), 2);
        assert_eq!(
            complete_token("", "ma", &names),
            (Some("main.rs ".into()), vec![]),
            "only main.rs starts with 'ma'"
        );
        assert_eq!(
            complete_token("", "", &names).1.len(),
            3,
            "dotfiles hidden unless asked"
        );
        assert_eq!(complete_token("", ".", &names).0, Some(".hidden ".into()));
        assert_eq!(candidate_text("", &c("a b", true)), "'a b'/");
    }

    #[test]
    fn history_dedups_caps_and_round_trips_and_recall_keeps_the_draft() {
        let mut h = History::default();
        h.push("ls");
        h.push("make");
        h.push("  ");
        h.push("ls");
        assert_eq!(
            h.to_text(),
            "make\nls\n",
            "re-run moves to the end, blanks dropped"
        );
        for i in 0..(HISTORY_CAP + 10) {
            h.push(&format!("cmd{i}"));
        }
        assert_eq!(h.len(), HISTORY_CAP);
        assert_eq!(h.get(0), Some("cmd10"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history").join("cmdline");
        let mut small = History::default();
        small.push("echo one");
        small.push("echo two");
        small.save(&path).unwrap();
        assert_eq!(History::load(&path), small);
        assert_eq!(
            History::load(&dir.path().join("missing")),
            History::default()
        );
        // A command may hold a secret: nobody else reads the file.
        let mode = || {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777
        };
        let open = || {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        };
        assert_eq!(mode(), 0o600, "new");
        open();
        small.save(&path).unwrap();
        assert_eq!(mode(), 0o600, "saved over");
        open();
        assert_eq!(History::load(&path), small);
        assert_eq!(mode(), 0o600, "loaded");

        let mut r = Recall::default();
        assert_eq!(r.prev(&small, &"draft".into()), Some("echo two"));
        assert_eq!(r.prev(&small, &"echo two".into()), Some("echo one"));
        assert_eq!(
            r.prev(&small, &"echo one".into()),
            Some("echo one"),
            "stays at the oldest"
        );
        assert_eq!(r.next(&small), Some("echo two".into()));
        assert_eq!(r.next(&small), Some("draft".into()), "the draft comes back");
        assert_eq!(r.position(), None);
        assert_eq!(r.next(&small), None);
        assert_eq!(
            Recall::default().prev(&History::default(), &"x".into()),
            None
        );
    }

    #[test]
    fn shell_setting_resolves_variables_and_falls_back() {
        assert_eq!(resolve_shell("/bin/sh"), "/bin/sh");
        assert_eq!(resolve_shell("  "), "/bin/sh");
        assert_eq!(resolve_shell("/definitely/not/a/shell"), "/bin/sh");
        let shell = resolve_shell("$SHELL");
        assert!(duet_meta::desktop::program_exists(&shell));
        assert_eq!(resolve_shell("${DUET_TEST_UNSET_VAR_XYZ}"), "/bin/sh");
    }
}
