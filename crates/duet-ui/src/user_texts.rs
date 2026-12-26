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
