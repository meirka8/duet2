// SPDX-License-Identifier: MIT
//! What went wrong, in plain words. The engine's errors say which system call
//! failed ("not found: statx: No such file or directory (os error 2)
//! (file:///home/me/a.txt)"), which is right for the log and says little to
//! the user.

use duet_types::{ErrorKind, VPath, VfsError};

use crate::location::escape_for_display;

/// What the engine calls a file while it writes it. The user never named one.
const PARTIAL: &str = ".duet-partial-";

const KINDS: [ErrorKind; 10] = [
    ErrorKind::Retryable,
    ErrorKind::Permission,
    ErrorKind::Space,
    ErrorKind::NotFound,
    ErrorKind::Conflict,
    ErrorKind::Fatal,
    ErrorKind::NeedsPassword,
    ErrorKind::BadPassword,
    ErrorKind::CrossMount,
    ErrorKind::Memory,
];

/// `message` with what the system said in it put in plain words; as it is if
/// there is nothing of the kind. `path` is what it is about, unless it names a
/// path itself. No full stop at the end.
pub(crate) fn in_plain_words(message: &str, path: Option<&VPath>) -> String {
    let Some(said) = Said::find(message) else {
        return message.to_string();
    };
    let named = said.path.as_ref().or(path);
    let plain = plain(said.errno, said.text, named);
    let Said { before, after, .. } = said;
    if before.is_empty() {
        format!("{plain}{after}")
    } else {
        format!("{before}: {plain}{after}")
    }
}

/// Why a step of a job failed: [`in_plain_words`], and if that is a sentence that
/// says it all, without the engine's kind before it and the path after it.
pub(crate) fn why_it_failed(failure: &duet_ops::StepFailure) -> String {
    let said = failure.message.as_str();
    let plain = in_plain_words(said, failure.path.as_ref());
    if plain != said || failure.kind != ErrorKind::CrossMount {
        return plain;
    }
    let said = said
        .strip_prefix(&format!("{}: ", failure.kind))
        .unwrap_or(said);
    let path = failure.path.as_ref().map(|path| format!(" ({path})"));
    path.and_then(|path| said.strip_suffix(&path))
        .unwrap_or(said)
        .to_string()
}

/// Why nothing was begun. What the engine says itself has no kind before it, and
/// the item's name, not its path, before that.
pub(crate) fn why_not_begun(e: &VfsError) -> String {
    let whole = e.to_string();
    let plain = in_plain_words(&whole, None);
    if plain != whole {
        return plain;
    }
    // (Some of it names the item itself.)
    let path = e
        .path()
        .filter(|path| !e.message().contains(&path.to_string()));
    match path.and_then(|path| path.inner().file_name()) {
        Some(name) => format!(
            "\u{201c}{}\u{201d}: {}",
            escape_for_display(name),
            e.message()
        ),
        None => e.message().to_string(),
    }
}

/// The system's error in a message.
struct Said<'a> {
    before: &'a str,
    text: &'a str,
    errno: i32,
    path: Option<VPath>,
    /// What the engine adds in brackets, with the space before it.
    after: &'a str,
}

impl<'a> Said<'a> {
    fn find(message: &'a str) -> Option<Self> {
        let (head, tail) = message.rsplit_once(" (os error ")?;
        let (errno, rest) = tail.split_once(')')?;
        let errno = errno.parse().ok()?;
        // (A path has its spaces written out.)
        let end = rest.get(1..).and_then(|rest| rest.find(' '));
        let (first, after) = rest.split_at(end.map_or(rest.len(), |end| end + 1));
        let path = first
            .strip_prefix(" (")
            .and_then(|path| path.strip_suffix(')')?.parse().ok());
        let after = if path.is_some() { after } else { rest };
        if !after.is_empty() && !after.starts_with(" (") {
            return None;
        }
        let (before, text) = head.rsplit_once(": ").unwrap_or(("", head));
        // The system call, and the engine's name for this kind of error.
        let (before, call) = before.rsplit_once(": ").unwrap_or(("", before));
        let is_call = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
        let named = call.split(['(', ' ']).next().unwrap_or_default();
        if named.is_empty() || !named.chars().all(is_call) {
            return None;
        }
        let kind = |before: &'a str| {
            KINDS.iter().find_map(|kind| {
                let rest = before.strip_suffix(&kind.to_string())?;
                rest.is_empty()
                    .then_some(rest)
                    .or_else(|| rest.strip_suffix(": "))
            })
        };
        Some(Self {
            before: kind(before).unwrap_or(before),
            text,
            errno,
            path,
            after,
        })
    }
}

fn plain(errno: i32, text: &str, path: Option<&VPath>) -> String {
    let Some(path) = path else {
        return text.to_string();
    };
    // For a file that was about to be written, its folder.
    let partial = path
        .inner()
        .file_name()
        .is_some_and(|name| name.starts_with(PARTIAL));
    let folder = path.parent().filter(|_| partial);
    let shown = folder.as_ref().unwrap_or(path).inner();
    let name = escape_for_display(shown.as_str());
    // The numbers are Linux's.
    match errno {
        2 if folder.is_some() => format!("The folder \u{201c}{name}\u{201d} isn\u{2019}t there"),
        2 => format!("\u{201c}{name}\u{201d} isn\u{2019}t there"),
        1 | 13 if folder.is_some() => {
            format!("Duet isn\u{2019}t allowed to write in \u{201c}{name}\u{201d}")
        }
        1 | 13 => format!("Duet isn\u{2019}t allowed to use \u{201c}{name}\u{201d}"),
        30 => format!("\u{201c}{name}\u{201d} is on a drive that can only be read"),
        28 => format!("The drive with \u{201c}{name}\u{201d} is full"),
        122 => format!("Your share of the drive with \u{201c}{name}\u{201d} is used up"),
        17 => format!("\u{201c}{name}\u{201d} is there already"),
        39 => format!("The folder \u{201c}{name}\u{201d} isn\u{2019}t empty"),
        20 => format!("Part of \u{201c}{name}\u{201d} is a file, not a folder"),
        21 => format!("\u{201c}{name}\u{201d} is a folder"),
        36 => format!("The name of \u{201c}{name}\u{201d} is too long"),
        16 | 26 => format!("\u{201c}{name}\u{201d} is in use"),
        27 => format!("\u{201c}{name}\u{201d} is too big for this drive"),
        40 => format!("The links on the way to \u{201c}{name}\u{201d} lead in a circle"),
        5 => format!("The drive with \u{201c}{name}\u{201d} reports an error"),
        6 | 19 | 107 | 116 => {
            format!("The drive with \u{201c}{name}\u{201d} isn\u{2019}t connected any more")
        }
        _ => format!("\u{201c}{name}\u{201d}: {text}"),
    }
}

#[cfg(test)]
mod tests {
    use duet_types::{UnixPathBuf, VfsError};

    use super::*;

    fn at(path: &str) -> VPath {
        VPath::local(UnixPathBuf::new(path).unwrap())
    }

    /// As the engine makes them.
    fn error(errno: i32, call: &str, path: &str) -> String {
        let system = std::io::Error::from_raw_os_error(errno);
        VfsError::new(ErrorKind::from_errno(errno), format!("{call}: {system}"))
            .with_path(at(path))
            .to_string()
    }

    #[test]
    fn the_system_calls_are_gone() {
        for (errno, call, path, said) in [
            (
                2,
                "statx",
                "/a b/c.txt",
                "\u{201c}/a b/c.txt\u{201d} isn\u{2019}t there",
            ),
            (
                2,
                "openat(root)",
                "/new/.duet-partial-1f-a.txt",
                "The folder \u{201c}/new\u{201d} isn\u{2019}t there",
            ),
            (
                13,
                "openat(temp create)",
                "/etc/.duet-partial-1f-a.txt",
                "Duet isn\u{2019}t allowed to write in \u{201c}/etc\u{201d}",
            ),
            (
                20,
                "remove_recursive (descendant)",
                "/x/(1)/y",
                "Part of \u{201c}/x/(1)/y\u{201d} is a file, not a folder",
            ),
            (
                22,
                "renameat(commit)",
                "/x",
                "\u{201c}/x\u{201d}: Invalid argument",
            ),
        ] {
            assert_eq!(in_plain_words(&error(errno, call, path), None), said);
        }
    }

    #[test]
    fn what_the_message_says_besides_stays() {
        let end = error(28, "fsync", "/d");
        assert_eq!(
            in_plain_words(&format!("couldn't write the job's record: {end}"), None),
            "couldn't write the job's record: The drive with \u{201c}/d\u{201d} is full"
        );
        for other in [
            "not found: /x is not there, so the \"..\" after it leads nowhere (file:///x)",
            "fatal error: the archive ends early",
            "sub/deep: Something else (os error 2)",
        ] {
            assert_eq!(in_plain_words(other, None), other);
        }
    }

    #[test]
    fn what_the_engine_adds_stays() {
        let end = "(this needs other permissions)";
        assert_eq!(
            in_plain_words(
                &format!("{} {end}", error(13, "unlinkat", "/a b/c (1)")),
                None
            ),
            format!("Duet isn\u{2019}t allowed to use \u{201c}/a b/c (1)\u{201d} {end}")
        );
        let bare = format!("unlinkat: Permission denied (os error 13) {end}");
        assert_eq!(
            in_plain_words(&bare, Some(&at("/x"))),
            format!("Duet isn\u{2019}t allowed to use \u{201c}/x\u{201d} {end}")
        );
    }

    #[test]
    fn what_the_engine_says_itself_has_no_engine_words() {
        let why = "another file is mounted on this one. Unmount it first; nothing was changed";
        let e = VfsError::new(ErrorKind::Conflict, why).with_path(at("/a b/c"));
        assert_eq!(why_not_begun(&e), format!("\u{201c}c\u{201d}: {why}"));
        // It names the item itself.
        let why = format!("{} is a file, not a folder", at("/a b/c"));
        let e = VfsError::new(ErrorKind::Conflict, why.clone()).with_path(at("/a b/c"));
        assert_eq!(why_not_begun(&e), why);
        let why = "it can't be told whether a drive is mounted inside what is to go, so it stays";
        assert_eq!(why_not_begun(&VfsError::new(ErrorKind::Fatal, why)), why);
        // What the system said is as everywhere.
        let system = "openat: Permission denied (os error 13)";
        let e = VfsError::new(ErrorKind::Permission, system).with_path(at("/x"));
        assert_eq!(why_not_begun(&e), in_plain_words(&e.to_string(), None));
        assert!(why_not_begun(&e).contains("isn\u{2019}t allowed"));
    }

    #[test]
    fn the_path_can_be_given() {
        let bare = "statx: No such file or directory (os error 2)";
        assert_eq!(
            in_plain_words(bare, Some(&at("/x"))),
            "\u{201c}/x\u{201d} isn\u{2019}t there"
        );
        assert_eq!(in_plain_words(bare, None), "No such file or directory");
    }
}
