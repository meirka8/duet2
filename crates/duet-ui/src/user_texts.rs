// SPDX-License-Identifier: MIT
//! No text of the program names our own papers: a task (`T-` and its number),
//! a requirement, or a file of the documentation. What only a developer can
//! meet is held to it too, which is simpler than to tell the two apart.

use std::path::{Path, PathBuf};

/// The failure of the check on I/O in the UI thread; only in debug builds.
const FOR_DEVELOPERS: [&str; 1] = ["duet-vfs/src/local/guard.rs"];

/// The string literals of the Rust file `source`, up to its tests, with the
/// lines they start on.
fn literals(source: &str) -> Vec<(usize, String)> {
    let source = source.split("mod tests {").next().unwrap_or(source);
    let mut found = Vec::new();
    let (mut rest, mut line) = (source, 1);
    while let Some(first) = rest.chars().next() {
        let before = rest.as_bytes();
        let hashes = before[1..].iter().take_while(|b| **b == b'#').count();
        let (length, text) = if rest.starts_with("//") {
            (rest.find('\n').unwrap_or(rest.len()), None)
        } else if rest.starts_with("/*") {
            (rest.find("*/").map_or(rest.len(), |at| at + 2), None)
        } else if rest.starts_with("'\"'") || rest.starts_with("'\\\"'") {
            (rest[1..].find("'").map_or(1, |at| at + 2), None)
        } else if first == 'r' && before.get(1 + hashes) == Some(&b'"') {
            let end = format!("\"{}", "#".repeat(hashes));
            let start = 2 + hashes;
            let text = rest[start..].split(&end).next().unwrap_or("");
            (start + text.len() + end.len(), Some(text))
        } else if first == '"' {
            let mut escaped = false;
            let end = rest[1..].find(|c| {
                let ends = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                ends
            });
            let text = &rest[1..1 + end.expect("the literal ends")];
            (text.len() + 2, Some(text))
        } else if first.is_alphanumeric() || first == '_' {
            // A word whole: its end is not the `r` of a raw string.
            let word = rest.find(|c: char| !c.is_alphanumeric() && c != '_');
            (word.unwrap_or(rest.len()), None)
        } else {
            (first.len_utf8(), None)
        };
        found.extend(text.map(|text| (line, text.to_string())));
        let (passed, next) = rest.split_at(length.min(rest.len()));
        line += passed.matches('\n').count();
        rest = next;
    }
    found
}

fn names_our_papers(text: &str) -> bool {
    let numbered = |prefix: &str| {
        let after = text.match_indices(prefix).map(|(at, _)| {
            let starts = !text[..at].ends_with(|c: char| c.is_alphanumeric());
            starts && text[at + prefix.len()..].starts_with(|c: char| c.is_ascii_digit())
        });
        after.into_iter().any(|found| found)
    };
    let task = text.split("T-").skip(1).any(|after| {
        let number = after.split(|c: char| !c.is_ascii_digit() && c != '.');
        let number = number.into_iter().next().unwrap_or("");
        number.trim_end_matches('.').split('.').count() == 3
    });
    task || ["NFR-", "ADR-"].into_iter().any(numbered)
        || [
            "FR-NAV-", "FR-SEL-", "FR-OPS-", "FR-CFG-", "FR-TOOL-", "FR-VFS-",
        ]
        .into_iter()
        .any(numbered)
        || ["design.md", "task.md", "known_issues"]
            .into_iter()
            .any(|paper| text.contains(paper))
}

fn rust_files(dir: &Path, into: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if !path.ends_with("tests") {
                rust_files(&path, into);
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") && !path.ends_with("tests.rs") {
            into.push(path);
        }
    }
}

#[test]
fn literals_are_found() {
    let source = "// \"no\"\nlet a = r#\"T-1.2.3\"#; '\"'; /* \"no\" */ \"x\\\"y\";\nfor\"z\"\nmod tests {\"no\"";
    let texts = [(2, "T-1.2.3"), (2, "x\\\"y"), (3, "z")];
    assert_eq!(
        literals(source),
        texts.map(|(line, text)| (line, text.to_string()))
    );
    for bad in [
        "tracked as T-9.1.13)",
        "FR-OPS-07",
        "see design.md",
        "ADR-002",
    ] {
        assert!(names_our_papers(bad), "{bad}");
    }
    for good in ["T-shirt", "xNFR-1", "T-1.2", "NFR-"] {
        assert!(!names_our_papers(good), "{good}");
    }
}

#[test]
fn no_text_names_our_papers() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates).unwrap() {
        let source = entry.unwrap().path().join("src");
        if source.is_dir() {
            rust_files(&source, &mut files);
        }
    }
    assert!(files.len() > 100, "{}", files.len());
    let mut bad = Vec::new();
    for file in files {
        if file.ends_with("user_texts.rs") || FOR_DEVELOPERS.iter().any(|f| file.ends_with(f)) {
            continue;
        }
        let source = std::fs::read_to_string(&file).unwrap();
        for (line, text) in literals(&source) {
            if names_our_papers(&text) {
                bad.push(format!("{}:{line}: {text}", file.display()));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Texts that say to delete a file without a word about a check, and may: their
/// drive has a journal, or answered just before and two names of one file, or two
/// files of the job, were seen there. None is about what a cut can leave.
const NOT_AFTER_A_CUT: [&str; 6] = [
    "Delete that copy and",
    "a second hard link; delete one of the two",
    "look before you delete either name",
    "another program saved it again; compare",
    // Another deletion, by Duet.
    "not deleted (delete it again to be asked",
    // Of what a first run left alone (`duet_ops`' `chosen`); a run that goes on after
    // an interruption asks for the check.
    "Select it and delete it again if you don't need it.",
];

/// Whether `text` advises to delete a file, and names no check before that. (Also
/// `{check}` is one: what `DriveCheck::asked_for` says.)
fn deletes_unchecked(text: &str) -> bool {
    // (What Duet won't do is no advice.)
    let text = text.to_lowercase().replace("don't delete", "keep");
    let text = text.replace("won't delete", "keeps");
    let advice = [
        "delete it",
        "delete them",
        "delete one",
        "delete the one",
        "delete either",
        "delete that",
        "delete the file",
        "delete this",
        "delete both",
        "can be deleted",
        "can be removed",
        "can delete",
        "can remove",
        "by hand",
    ];
    let first = advice.iter().filter_map(|advice| text.find(advice)).min();
    first.is_some_and(|at| {
        let mut words = text[..at].split(|c: char| !c.is_alphanumeric());
        !words.any(|word| word == "check" || word == "checked")
    })
}

/// Whether `text` advises to mount a drive again, and names no check before that:
/// mounted again it takes writes as if nothing had been.
fn mounts_unchecked(text: &str) -> bool {
    let text = text.to_lowercase();
    text.find("mount it again").is_some_and(|at| {
        let mut words = text[..at].split(|c: char| !c.is_alphanumeric());
        !words.any(|word| word == "check" || word == "checked")
    })
}

/// On a drive that lost its power or was pulled out, deleting what a job left
/// can destroy a finished file, and so can a new copy
/// (`duet_ops::DriveCheck`): what a job or its recovery says has to name the
/// check, and before the deletion.
#[test]
fn no_text_of_a_job_says_to_delete_leftovers_without_a_check() {
    for bad in [
        "you can delete them.",
        "look at it, then rename or delete it",
        "Delete it. If it was unplugged, check the drive first.",
        "Its checksum is wrong: delete it",
        "Don't delete it now; you can delete it later",
        "Duet won't delete it by itself. Delete it if you don't need it.",
    ] {
        assert!(deletes_unchecked(bad), "{bad}");
    }
    for good in [
        "Check the drive before you delete it.",
        "It was kept. {check} Then delete it.",
        "Don't delete it yet.",
        "Duet won't delete it by itself.{check} Then delete it.",
    ] {
        assert!(!deletes_unchecked(good), "{good}");
    }
    for (text, is_bad) in [
        ("Unmount the drive and mount it again, then try again", true),
        ("Mount it again and check it", true),
        (
            "Check it for errors: {}. Unplug it before you mount it again",
            false,
        ),
    ] {
        assert_eq!(mounts_unchecked(text), is_bad, "{text}");
    }
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = vec![crates.join("duet-ui/src/recovery_dialog.rs")];
    rust_files(&crates.join("duet-ops/src"), &mut files);
    let (mut bad, mut excepted) = (Vec::new(), 0);
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        for (line, text) in literals(&source) {
            // (As it is shown: without the breaks of its lines in the source.)
            let lines = text.split("\\\n").map(str::trim_start);
            let text = lines.collect::<String>();
            // (The steps of the check itself are there.)
            if mounts_unchecked(&text) && !file.ends_with("drives/check.rs") {
                bad.push(format!("{}:{line}: {text}", file.display()));
            }
            if !deletes_unchecked(&text) {
                continue;
            }
            if NOT_AFTER_A_CUT.iter().any(|known| text.contains(known)) {
                excepted += 1;
            } else {
                bad.push(format!("{}:{line}: {text}", file.display()));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert_eq!(excepted, NOT_AFTER_A_CUT.len());
}
