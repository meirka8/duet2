// SPDX-License-Identifier: MIT
//! RAR headers (T-6.1.5): archives put together by hand after the format's
//! descriptions, read by Duet and, to check the descriptions were
//! understood, by the unpacking programs installed here, inside the
//! sandbox. Then hostile ones.

mod rar_support;

use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use duet_archive::ArchiveLimits;
use duet_archive::rar::{self, Encryption, Headers, Kind, Lock, Member, Method, Version};
use duet_archive::sandbox::{Arg, Limits, RunError, Tool, start_heard};
use duet_types::{ErrorKind, Timestamp, VfsError};
use rar_support::*;

fn read_with(bytes: &[u8], limits: ArchiveLimits) -> Result<Headers, Box<VfsError>> {
    rar::read(
        &mut Cursor::new(bytes),
        bytes.len() as u64,
        &limits,
        &|| Ok(()),
        &mut |_| Ok(()),
    )
}

fn read(bytes: &[u8]) -> Headers {
    read_with(bytes, ArchiveLimits::DEFAULT).unwrap_or_else(|e| panic!("{e}"))
}

fn error(bytes: &[u8]) -> Box<VfsError> {
    let e = read_with(bytes, ArchiveLimits::DEFAULT).expect_err("refused");
    assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
    e
}

fn data<'a>(bytes: &'a [u8], m: &Member) -> &'a [u8] {
    &bytes[m.data_at as usize..][..m.packed as usize]
}

const TEXT: &[u8] = b"zazolc gesla jazn\n";

fn big() -> Vec<u8> {
    (0..300_000u32).map(|i| (i * 7 / 5) as u8).collect()
}

fn sample5() -> Vec<u8> {
    rar5(&[
        Block5::file("a.txt", TEXT),
        Block5::dir("dir"),
        Block5::file("dir/za\u{17c}\u{f3}\u{142}\u{107} \u{1f600}", &big()),
        Block5::file("empty", b""),
        Block5::link("link", 1, "dir/x"),
        Block5::file("last", b"end"),
    ])
}

/// Files only, and none of them empty: bsdtar with libarchive 3.8.5 (Ubuntu
/// 26.04) prints zeros without end for an empty file in RAR 5, though not
/// every time.
fn plain5() -> Vec<u8> {
    rar5(&[
        Block5::file("a.txt", TEXT),
        Block5::file("big", &big()),
        Block5::file("last", b"end"),
    ])
}

fn plain4() -> Vec<u8> {
    rar4(&[
        Block4::file("a.txt", TEXT),
        Block4::file("big", &big()),
        Block4::file("last", b"end"),
    ])
}

fn sample4() -> Vec<u8> {
    rar4(&[
        Block4::file("a.txt", TEXT),
        Block4::dir("dir"),
        Block4::file("dir\\big", &big()),
        Block4::file("empty", b""),
        Block4::link("link", "dir/x"),
        Block4::file("last", b"end"),
    ])
}

fn names(h: &Headers) -> Vec<&str> {
    h.members
        .iter()
        .map(|m| std::str::from_utf8(&m.name).unwrap())
        .collect()
}

// --------------------------------------------------------- what is read

#[test]
fn rar_5_members() {
    let bytes = sample5();
    let h = read(&bytes);
    assert_eq!(h.version, Version::V5);
    assert!(!h.solid && !h.volume && h.locked.is_none());
    let long = "dir/za\u{17c}\u{f3}\u{142}\u{107} \u{1f600}";
    assert_eq!(names(&h), ["a.txt", "dir", long, "empty", "link", "last"]);
    let m = &h.members;
    assert_eq!(data(&bytes, &m[0]), TEXT);
    assert_eq!(m[0].crc, Some(crc32fast::hash(TEXT)));
    assert_eq!(m[0].mode, Some(0o100_640));
    assert_eq!(m[0].modified, Some(Timestamp::new(1_700_000_000, 0)));
    assert_eq!((m[0].size, m[0].method), (Some(18), Method::Stored));
    assert_eq!(m[1].kind, Kind::Dir);
    assert_eq!(data(&bytes, &m[2]), big());
    assert_eq!(m[4].kind, Kind::Symlink(Some(b"dir/x".to_vec())));
}

#[test]
fn rar_4_members() {
    let bytes = sample4();
    let h = read(&bytes);
    assert_eq!(h.version, Version::V4);
    assert_eq!(
        names(&h),
        ["a.txt", "dir", "dir/big", "empty", "link", "last"]
    );
    let m = &h.members;
    assert_eq!(data(&bytes, &m[0]), TEXT);
    assert_eq!(m[0].mode, Some(0o100_640));
    assert_eq!(m[0].modified, Some(Timestamp::new(1_700_000_000, 0)));
    assert_eq!(m[1].kind, Kind::Dir);
    assert_eq!(data(&bytes, &m[2]), big());
    assert_eq!(m[4].kind, Kind::Symlink(None));
    assert_eq!(data(&bytes, &m[4]), b"dir/x");
}

#[test]
fn rar_4_details() {
    // "Aż" by a byte and a byte with the high one, "x" as it is, "語" in
    // full, then "tail" from the plain name.
    let mut name = b"A?x?tail\0".to_vec();
    name.extend([0x01, 0b00_01_00_10, b'A', 0x7c, b'x']);
    name.extend([0x9e, 0x8a, 0b11_00_00_00, 2]);
    let large = Block4::entry(0x100, 0o100_600, b"large", &[], b"12345", None);
    // One more second and 0.5 s = 5,000,000 units, in full.
    let mut times = 0xf000u16.to_le_bytes().to_vec();
    times.extend(&5_000_000u32.to_le_bytes()[..3]);
    let bytes = rar4(&[
        Block4::entry(0x200, 0o100_600, &name, &[], b"", None),
        Block4::entry(0x200, 0o100_600, "\u{f3}".as_bytes(), &[], b"", None),
        large,
        Block4::entry(0x1000, 0o100_600, b"times", &times, b"", None),
        Block4::entry(0x10, 0o100_600, b"solid", &[], b"", None),
        // A service block, laid out like a file.
        Block4 {
            kind: 0x7a,
            ..Block4::file("CMT", b"a comment")
        },
        // An unknown one with data.
        Block4 {
            kind: 0x7e,
            flags: 0x8000,
            fields: 4u32.to_le_bytes().to_vec(),
            data: vec![0; 4],
        },
        Block4::file("after", b"x"),
    ]);
    let h = read(&bytes);
    let tail = "A\u{17c}x\u{8a9e}tail";
    assert_eq!(
        names(&h),
        [tail, "\u{f3}", "large", "times", "solid", "after"]
    );
    assert_eq!(data(&bytes, &h.members[2]), b"12345");
    assert_eq!(
        h.members[3].modified,
        Some(Timestamp::new(1_700_000_001, 500_000_000))
    );
}

#[test]
fn rar_5_details() {
    let mut key = numbers(&[0, 3]);
    key.push(15);
    key.extend([1; 16]);
    key.extend([2; 16]);
    let mut wrong_check = key.clone();
    wrong_check.extend([3; 12]);
    // The first four bytes of the SHA-256 of eight threes.
    key.extend([3; 8]);
    key.extend(first_of_sha256(&[3; 8]));
    let mut hash = numbers(&[0]);
    hash.extend([9; 32]);
    let mut unix = numbers(&[0x01 | 0x02 | 0x04 | 0x10]);
    unix.extend(1_600_000_000u32.to_le_bytes());
    unix.extend(7u32.to_le_bytes());
    unix.extend(123u32.to_le_bytes());
    let mut windows = numbers(&[0x02]);
    windows.extend(((1_600_000_000u64 + 11_644_473_600) * 10_000_000 + 5).to_le_bytes());
    let bytes = rar5(&[
        Block5::file("key", &[0; 16]).record(1, &key),
        Block5::file("bad-check", &[0; 16]).record(1, &wrong_check),
        Block5::file("newer", &[0; 16]).record(1, &numbers(&[9])),
        Block5::file("hash", b"").record(2, &hash).record(77, b"?"),
        Block5::file("unix", b"").record(3, &unix),
        Block5::file("windows", b"").record(3, &windows),
        Block5::link("same", 4, "hash"),
        // Method 3, solid, 128 KiB << 5.
        Block5::packed("packed", 3 << 7 | 0x40 | 5 << 10, 100, b"12"),
        // RAR 7: version 1, 128 KiB << 12, and a half.
        Block5::packed("newest", 1 | 1 << 7 | 12 << 10 | 16 << 15, 100, b"12"),
        Block5 {
            kind: 3,
            ..Block5::file("CMT", b"a comment")
        },
        Block5 {
            kind: 99,
            data: vec![1; 100],
            ..Block5::default()
        },
        Block5::file("after", b"x"),
    ]);
    let h = read(&bytes);
    let m = &h.members;
    assert_eq!(m.len(), 10);
    let encryption = |check| {
        Some(Encryption::V5 {
            rounds: 15,
            salt: [1; 16],
            iv: [2; 16],
            check,
            keyed_sums: true,
        })
    };
    assert_eq!(m[0].encryption, encryption(Some([3; 8])));
    assert_eq!(m[1].encryption, encryption(None));
    assert_eq!(m[2].encryption, Some(Encryption::Unknown));
    assert_eq!(m[3].blake2, Some([9; 32]));
    assert_eq!(m[4].modified, Some(Timestamp::new(1_600_000_000, 123)));
    assert_eq!(m[5].modified, Some(Timestamp::new(1_600_000_000, 500)));
    assert_eq!(m[6].kind, Kind::SameAs(b"hash".to_vec()));
    let packed = |solid, dictionary| Method::Packed { solid, dictionary };
    assert_eq!(m[7].method, packed(true, 4 << 20));
    assert_eq!(m[8].method, packed(false, (512 << 20) + (256 << 20)));
    assert_eq!(data(&bytes, &m[9]), b"x");
}

fn first_of_sha256(data: &[u8]) -> [u8; 4] {
    use sha2::Digest;
    let sum = sha2::Sha256::digest(data);
    [sum[0], sum[1], sum[2], sum[3]]
}

#[test]
fn encrypted_headers_are_seen_and_not_guessed_at() {
    let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
    let mut fields = numbers(&[0, 0]);
    fields.push(15);
    fields.extend([7; 16]);
    Block5 {
        kind: 4,
        fields: fields.clone(),
        ..Block5::default()
    }
    .write(&mut out);
    let at = out.len() as u64;
    out.extend([0x55; 100]);
    let h = read(&out);
    let lock = Lock::V5 {
        at,
        rounds: 15,
        salt: [7; 16],
        check: None,
    };
    assert_eq!((h.locked, h.members.len()), (Some(lock), 0));

    // 2^40 rounds would keep a thread busy for weeks.
    let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
    fields[2] = 40;
    Block5 {
        kind: 4,
        fields,
        ..Block5::default()
    }
    .write(&mut out);
    assert!(error(&out).message().contains("too much work"));

    let mut out = b"Rar!\x1a\x07\x00".to_vec();
    Block4::main(0x80).write(&mut out);
    let at = out.len() as u64;
    out.extend([0x55; 100]);
    assert_eq!(read(&out).locked, Some(Lock::V4 { at }));
}

// ------------------------------------------- what other programs read

/// What a program said and did.
struct Answer {
    /// Which program, asked what.
    asked: String,
    out: Vec<u8>,
    /// How the run ended, exit status included.
    end: RunError,
    /// The start of its standard error.
    said: Vec<u8>,
}

/// More than any archive here holds. A program that goes on printing is
/// ended there: one did on GitHub's machine, until that had no memory left.
const PLENTY: u64 = 1 << 20;

/// What `tool` prints for `archive`, confined; `None` if not installed.
fn ask(tools: &[&str], args: &[Arg], archive: &[u8]) -> Option<Answer> {
    let tool = Tool::find(tools).ok()?;
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(archive).unwrap();
    Some(ask_tool(&tool, args, &file))
}

fn ask_tool(tool: &Tool, args: &[Arg], file: &File) -> Answer {
    let limits = Limits {
        silence: Duration::from_secs(20),
        cpu: Duration::from_secs(20),
        ..Limits::default()
    };
    let (heard, says) = std::io::pipe().unwrap();
    let mut o = start_heard(tool, args, file, PLENTY, limits, Some(says)).unwrap();
    // Until it ends; what is kept is the start.
    let hearing = std::thread::spawn(move || {
        let mut said = Vec::new();
        (&heard).take(8 << 10).read_to_end(&mut said).unwrap();
        // Read on: a program that cannot get rid of its messages stops.
        std::io::copy(&mut &heard, &mut std::io::sink()).unwrap();
        said
    });
    // For one that is slow, but not so slow that the driver ends it.
    let (stopper, (done, waits)) = (o.stopper(), mpsc::channel::<()>());
    std::thread::spawn(move || {
        if waits.recv_timeout(Duration::from_secs(30)) == Err(mpsc::RecvTimeoutError::Timeout) {
            stopper.stop();
        }
    });
    let mut out = Vec::new();
    let e = o.read_to_end(&mut out).unwrap_err();
    drop(done);
    drop(o);
    Answer {
        asked: format!("{} {args:?}", tool.path().display()),
        out,
        end: RunError::of(&e).unwrap_or_else(|| panic!("{e}")),
        said: hearing.join().unwrap(),
    }
}

impl Answer {
    fn ok(&self) -> bool {
        matches!(self.end, RunError::TooLittle { status, .. } if status.success())
    }

    fn lines(&self) -> Vec<String> {
        let out = String::from_utf8_lossy(&self.out);
        out.lines().map(str::to_owned).collect()
    }
}

/// What programs did otherwise than expected. All of it is told at the end:
/// where they can only be tried in CI, each round has to tell much.
#[derive(Default)]
struct Differences(Vec<String>);

impl Differences {
    /// Whether it went well, and `same` as expected.
    fn check(&mut self, a: &Answer, same: bool, more: impl FnOnce() -> String) {
        if a.ok() && same {
            return;
        }
        let (head, tail) = (a.out.len().min(200), a.out.len().saturating_sub(200));
        self.0.push(format!(
            "{}\n  ended: {} ({:?})\n  stderr: {}\n  stdout: {} bytes, first \"{}\", last \"{}\"\n  {}",
            a.asked,
            a.end,
            a.end,
            a.said.escape_ascii(),
            a.out.len(),
            a.out[..head].escape_ascii(),
            a.out[tail..].escape_ascii(),
            more(),
        ));
    }

    /// It printed `expected` and nothing else.
    fn printed(&mut self, a: &Answer, expected: &[u8]) {
        self.check(a, a.out == expected, || {
            let at = a.out.iter().zip(expected).take_while(|(a, b)| a == b);
            let at = at.count();
            let part = |b: &[u8]| b[at..b.len().min(at + 120)].escape_ascii().to_string();
            format!(
                "{} bytes expected; different from byte {at} on: \"{}\" instead of \"{}\"",
                expected.len(),
                part(&a.out),
                part(expected)
            )
        });
    }

    fn listed(&mut self, a: &Answer, theirs: &[String], expected: &[&str]) {
        self.check(a, theirs == expected, || {
            format!("listed {theirs:?}\n  instead of {expected:?}")
        });
    }

    fn none(self) {
        assert!(self.0.is_empty(), "\n{}", self.0.join("\n"));
    }
}

fn text(s: &'static str) -> Arg {
    Arg::Text(s)
}

/// All files of an archive one after another, as unpackers print them.
fn contents(bytes: &[u8]) -> Vec<u8> {
    let h = read(bytes);
    let files = h.members.iter().filter(|m| m.kind == Kind::File);
    files.flat_map(|m| data(bytes, m).to_vec()).collect()
}

/// `DUET_REQUIRE_RAR_TOOLS=1` (set in CI) turns "not installed here" from a
/// skip into a failure.
fn missing(tool: &str) {
    assert!(
        std::env::var_os("DUET_REQUIRE_RAR_TOOLS").is_none_or(|v| v != "1"),
        "DUET_REQUIRE_RAR_TOOLS=1 but {tool} is not installed"
    );
    eprintln!("{tool} is not installed: not compared");
}

#[test]
fn unrar_agrees() {
    let mut differences = Differences::default();
    for bytes in [sample5(), sample4()] {
        let list = [text("lb"), text("-p-"), text("--"), Arg::Archive];
        let Some(a) = ask(&["unrar"], &list, &bytes) else {
            return missing("unrar");
        };
        let h = read(&bytes);
        let (mut theirs, mut ours) = (a.lines(), names(&h));
        theirs.sort_unstable();
        ours.sort_unstable();
        differences.listed(&a, &theirs, &ours);
        // Threads are not to be had.
        let print = |quiet| {
            let args = [text("p"), text("-mt1"), text(quiet), text("-p-")];
            [&args[..], &[text("--"), Arg::Archive]].concat()
        };
        let a = ask(&["unrar"], &print("-inul"), &bytes).unwrap();
        differences.printed(&a, &contents(&bytes));
        if !a.ok() {
            // Once more, for its messages.
            let a = ask(&["unrar"], &print("-idp"), &bytes).unwrap();
            differences.check(&a, false, || "(with messages)".into());
        }
    }
    differences.none();
}

#[test]
fn bsdtar_agrees() {
    let mut differences = Differences::default();
    for (bytes, plain) in [(sample5(), plain5()), (sample4(), plain4())] {
        let list = [text("-tf"), Arg::Archive];
        let Some(a) = ask(&["bsdtar"], &list, &bytes) else {
            return missing("bsdtar");
        };
        let theirs = a.lines();
        let theirs: Vec<_> = theirs
            .iter()
            .map(|l| l.trim_end_matches('/').to_owned())
            .collect();
        differences.listed(&a, &theirs, &names(&read(&bytes)));
        // Only files: when it writes to standard output, libarchive 3.7 and
        // 3.8 give up at the first directory of a RAR 5 archive, and 3.7
        // (Ubuntu 24.04) at the first link of a RAR 4 one ("Seek error").
        let print = [text("-xOf"), Arg::Archive];
        let a = ask(&["bsdtar"], &print, &plain).unwrap();
        differences.printed(&a, &contents(&plain));
    }
    differences.none();
}

#[test]
fn seven_zip_agrees() {
    let tools = ["/usr/lib/7zip/7z", "/usr/lib/p7zip/7z", "7zz"];
    let mut differences = Differences::default();
    for bytes in [sample5(), sample4()] {
        let print = [
            text("x"),
            text("-so"),
            // Messages apart from the data: it is not shown its directory
            // of codecs, where there is one, and says so.
            text("-bso2"),
            text("-p-"),
            text("--"),
            Arg::Archive,
        ];
        let Some(a) = ask(&tools, &print, &bytes) else {
            return missing("7z");
        };
        // It prints a link's target too, where that is data.
        let h = read(&bytes);
        let ours: Vec<u8> = h
            .members
            .iter()
            .flat_map(|m| data(&bytes, m).to_vec())
            .collect();
        differences.printed(&a, &ours);
    }
    differences.none();
}

/// Three versions of a file, the newest last.
fn versions() -> [Vec<u8>; 2] {
    let old5 = |n: u64, data| Block5::file("a.txt", data).record(4, &numbers(&[0, n]));
    let old4 = |name: &[u8], data| Block4::entry(0x800, 0o100_640, name, &[], data, None);
    [
        rar5(&[
            old5(1, b"first"),
            old5(2, b"second"),
            Block5::file("a.txt", b"third"),
        ]),
        rar4(&[
            old4(b"a.txt;1", b"first"),
            old4(b"a.txt;2", b"second"),
            Block4::file("a.txt", b"third"),
        ]),
    ]
}

#[test]
fn older_versions_are_told_apart() {
    let mut differences = Differences::default();
    for bytes in versions() {
        let h = read(&bytes);
        assert_eq!(names(&h), ["a.txt;1", "a.txt;2", "a.txt"]);
        let old: Vec<_> = h.members.iter().map(|m| m.version).collect();
        assert_eq!(old, [Some(1), Some(2), None]);

        let all = [text("lb"), text("-ver"), text("--"), Arg::Archive];
        let Some(a) = ask(&["unrar"], &all, &bytes) else {
            return missing("unrar");
        };
        differences.listed(&a, &a.lines(), &names(&h));
    }
    differences.none();
    // Said to be one, without a number; and a number that means none.
    let odd = Block4::entry(0x800, 0o100_640, b"a;b", &[], b"", None);
    let h = read(&rar4(&[odd]));
    assert_eq!((names(&h), h.members[0].version), (vec!["a;b"], Some(0)));
    let none = Block5::file("a", b"").record(4, &numbers(&[0, 0]));
    let h = read(&rar5(&[none]));
    assert_eq!((names(&h), h.members[0].version), (vec!["a"], None));
}

/// Counts how often it is read.
struct Counting<'a>(Cursor<&'a [u8]>, usize);

impl Read for Counting<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.1 += 1;
        self.0.read(buf)
    }
}

impl std::io::Seek for Counting<'_> {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.seek(to)
    }
}

#[test]
fn few_reads_are_enough() {
    let reads = |bytes: &[u8]| {
        let mut input = Counting(Cursor::new(bytes), 0);
        let all = ArchiveLimits::DEFAULT;
        let h = rar::read(
            &mut input,
            bytes.len() as u64,
            &all,
            &|| Ok(()),
            &mut |_| Ok(()),
        )
        .unwrap();
        (h.members.len(), input.1)
    };
    let names: Vec<_> = (0..500).map(|i| format!("file {i}")).collect();
    let archives = |data: &[u8]| {
        [
            rar5(
                &names
                    .iter()
                    .map(|n| Block5::file(n, data))
                    .collect::<Vec<_>>(),
            ),
            rar4(
                &names
                    .iter()
                    .map(|n| Block4::file(n, data))
                    .collect::<Vec<_>>(),
            ),
        ]
    };
    for bytes in archives(&[0; 10_000]) {
        let (members, reads) = reads(&bytes);
        assert_eq!(members, 500);
        // One each, and the beginning.
        assert!(reads <= 502, "{reads}");
    }
    for bytes in archives(b"small") {
        let (members, reads) = reads(&bytes);
        assert_eq!(members, 500);
        // A header at a window's end is read again with the next.
        assert!(reads <= bytes.len() / 4000 + 2, "{reads}");
    }
    // A header longer than that is read whole.
    let long = "n".repeat(60_000);
    for bytes in [
        rar5(&[Block5::file(&long, b"x"), Block5::file("b", b"y")]),
        rar4(&[Block4::file(&long, b"x"), Block4::file("b", b"y")]),
    ] {
        let h = read(&bytes);
        assert_eq!(h.members[0].name.len(), 60_000);
        assert_eq!(data(&bytes, &h.members[1]), b"y");
        assert!(reads(&bytes).1 < 6);
    }
}

// ------------------------------------------------------------- hostile

#[test]
fn every_cut_is_noticed_or_harmless() {
    for bytes in [sample5(), sample4()] {
        let whole = read(&bytes);
        for n in 0..bytes.len() {
            // The middle of the big member is all alike.
            if (2000..bytes.len() - 2000).contains(&n) && !n.is_multiple_of(997) {
                continue;
            }
            // At a block's end it looks like an archive without an end
            // block; what is listed is whole then.
            if let Ok(h) = read_with(&bytes[..n], ArchiveLimits::DEFAULT) {
                assert_eq!(h.members, whole.members[..h.members.len()], "{n}");
            }
        }
    }
}

#[test]
fn every_changed_header_byte_is_noticed() {
    for bytes in [sample5(), sample4()] {
        let whole = read(&bytes);
        let covered: Vec<_> = whole
            .members
            .iter()
            .map(|m| m.data_at..m.data_at + m.packed)
            .collect();
        let end = whole.members.last().unwrap();
        for at in 0..(end.data_at + end.packed) as usize {
            if covered.iter().any(|r| r.contains(&(at as u64))) {
                continue;
            }
            for bit in 0..8 {
                let mut b = bytes.clone();
                b[at] ^= 1 << bit;
                error(&b);
            }
        }
    }
}

/// Any fields, with a right checksum: errors, never a panic, and nothing
/// outside the file.
#[test]
fn headers_that_lie_are_refused_or_harmless() {
    let inside = |bytes: &[u8]| {
        if let Ok(h) = read_with(bytes, ArchiveLimits::DEFAULT) {
            for m in &h.members {
                assert!(m.data_at + m.packed <= bytes.len() as u64);
            }
        }
    };
    for value in [0u8, 0x7f, 0x80, 0xff] {
        let whole = Block5::link("a/name", 1, "target").record(3, &[2, 1, 2, 3, 4, 5, 6, 7, 8]);
        for at in 0..whole.fields.len() + whole.extra.len() {
            for n in [1, 4, 12] {
                let mut b = whole.clone();
                let part = if at < b.fields.len() {
                    &mut b.fields[at..]
                } else {
                    &mut b.extra[at - whole.fields.len()..]
                };
                let n = n.min(part.len());
                part[..n].fill(value);
                inside(&rar5(&[b, Block5::file("x", b"y")]));
            }
        }
        let whole = Block4::entry(
            0x1700,
            0o100_600,
            b"ab\0\x01\xe4abcdefgh",
            &[1; 20],
            b"x",
            None,
        );
        for at in 0..whole.fields.len() {
            for flags in [0x9700, 0x8000, 0xffff, 0] {
                let mut b = whole.clone();
                b.flags = flags;
                let n = 4.min(b.fields.len() - at);
                b.fields[at..at + n].fill(value);
                inside(&rar4(&[b, Block4::file("x", b"y")]));
            }
        }
    }
}

#[test]
fn hostile_sizes() {
    // Data past the end, in small numbers and in ones that wrap around.
    for claims in [100, u64::MAX, u64::MAX - 30, 1 << 63] {
        let mut b = Block5::packed("a", 1 << 7, 5, b"12345");
        b.claims = Some(claims);
        let e = error(&rar5(&[b]));
        assert!(e.message().contains("its end is missing"), "{e}");
    }
    let mut b = Block4::entry(0x100, 0o100_600, b"a", &[], b"12345", None);
    b.fields[25..29].fill(0xff);
    assert!(error(&rar4(&[b])).message().contains("end is missing"));

    // Stored, and yet of another size.
    let mut b = Block5::file("a", b"12345");
    b.fields = Block5::file("a", b"123456").fields;
    assert!(error(&rar5(&[b])).message().contains("sizes disagree"));
    let b = Block4::entry(0, 0o100_600, b"a", &[], b"12345", Some((5, 1 << 30)));
    assert!(error(&rar4(&[b])).message().contains("sizes disagree"));

    // A header of no size, which would be read forever, and one too large.
    let mut out = b"Rar!\x1a\x07\x00".to_vec();
    out.extend([0; 40]);
    assert!(error(&out).message().contains("impossible size"));
    for size in [0u64, 1 << 21, u64::MAX] {
        let mut out = b"Rar!\x1a\x07\x01\x00\0\0\0\0".to_vec();
        number(&mut out, size);
        out.extend([0; 40]);
        error(&out);
    }
    // An extra area larger than its header.
    let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
    seal5(&numbers(&[1, 1, u64::MAX, 0]), &mut out);
    assert!(error(&out).message().contains("too short"));
}

#[test]
fn too_much_of_anything_is_refused() {
    let limits = ArchiveLimits {
        max_members: 10,
        ..ArchiveLimits::DEFAULT
    };
    // Members, and blocks that are none.
    let ten = |b: Block5| read_with(&rar5(&vec![b; 10]), limits).expect_err("refused");
    assert!(ten(Block5::file("a", b"")).message().contains("10 entries"));
    let other = Block5 {
        kind: 99,
        ..Block5::default()
    };
    assert!(ten(other).message().contains("10 entries"));
    let b = vec![Block4::file("a", b""); 10];
    assert!(read_with(&rar4(&b), limits).is_err());

    let limits = ArchiveLimits {
        max_name_bytes: 1000,
        ..ArchiveLimits::DEFAULT
    };
    let b = vec![Block5::file(&"n".repeat(300), b""); 4];
    assert!(read_with(&rar5(&b), limits).is_err());
    let b = vec![Block5::link("n", 1, &"t".repeat(300)); 4];
    assert!(read_with(&rar5(&b), limits).is_err());
}

#[test]
fn declared_sizes_are_capped() {
    let one = |b: Block5| read_with(&rar5(&[b]), ArchiveLimits::DEFAULT);
    for size in [1 << 30, 1 << 63, u64::MAX] {
        let e = one(Block5::packed("a", 1 << 7, size, b"12")).unwrap_err();
        assert!(e.message().contains("archive_max_ratio"), "{e}");
    }
    let b = Block4::entry(0, 0o100_600, b"a", &[], b"12", Some((2, 1 << 30)));
    let mut b = [b];
    b[0].fields[18] = 0x33;
    let e = error(&rar4(&b));
    assert!(e.message().contains("archive_max_ratio"), "{e}");

    // Copies in a solid archive cost next to nothing: no bomb, unless all
    // of it is.
    let solid = |n: usize| {
        let mut all = vec![Block5::packed("a", 1 << 7, 100 << 20, &[0; 1 << 20])];
        all.extend((0..n).map(|_| Block5::packed("b", 1 << 7 | 0x40, 100 << 20, b"12")));
        read_with(&rar5(&all), ArchiveLimits::DEFAULT)
    };
    assert_eq!(solid(5).unwrap().members.len(), 6);
    assert!(solid(20).is_err());
}

#[test]
fn unknown_packing_is_told_apart() {
    let h = read(&rar5(&[
        // 504 TiB.
        Block5::packed("a", 1 | 1 << 7 | 31 << 10 | 31 << 15, 9, b"1"),
        Block5::packed("b", 1 << 7 | 13 << 10, 9, b"1"),
        Block5::packed("c", 1 << 7 | 14 << 10, 9, b"1"),
        Block5::packed("d", 2 | 1 << 7, 9, b"1"),
        Block5::packed("e", 2, 9, b"1"),
        Block5::packed("f", 6 << 7, 9, b"1"),
    ]));
    let methods: Vec<_> = h.members.iter().map(|m| m.method).collect();
    let most = Method::Packed {
        solid: false,
        dictionary: rar::MAX_DICTIONARY,
    };
    assert!(matches!(methods[0], Method::TooLarge(n) if n > 500 << 40));
    assert_eq!(methods[1..3], [most, Method::TooLarge(2 << 30)]);
    assert_eq!(methods[3..], [Method::Unknown; 3]);

    for (version, method) in [(29, 0x36), (29, 0x2f), (37, 0x33), (12, 0x33)] {
        let mut b = Block4::entry(0, 0o100_600, b"a", &[], b"1", Some((1, 9)));
        b.fields[17..19].copy_from_slice(&[version, method]);
        assert_eq!(read(&rar4(&[b])).members[0].method, Method::Unknown);
    }
}

/// What would let two readers see two archives.
#[test]
fn an_archive_begins_once() {
    let mut key = numbers(&[0, 0]);
    key.push(15);
    key.extend([7; 16]);
    let lock = Block5 {
        kind: 4,
        fields: key,
        ..Block5::default()
    };
    let e = error(&rar5(&[Block5::file("a", b"x"), lock.clone()]));
    assert!(e.message().contains("in the middle"), "{e}");
    assert!(error(&rar5(&[lock])).message().contains("in the middle"));
    let e = error(&rar5(&[Block5::file("a", b"x"), Block5::main(0)]));
    assert!(e.message().contains("begins twice"), "{e}");
    for flags in [0, 0x80] {
        let e = error(&rar4(&[Block4::file("a", b"x"), Block4::main(flags)]));
        assert!(e.message().contains("begins twice"), "{e}");
    }
}

#[test]
fn what_is_no_archive_says_so() {
    for bytes in [
        &b""[..],
        b"Rar!",
        b"PK\x03\x04 something else",
        b"Rar!\x1a\x07\x02\x00",
    ] {
        assert!(error(bytes).message().contains("not a RAR archive"));
    }
    assert!(error(b"RE~^ and more").message().contains("1.4"));
    // Nothing but the first bytes, and no main header.
    error(rar::MAGIC_V5);
    error(rar::MAGIC_V4);
    let mut out = rar::MAGIC_V5.to_vec();
    Block5::file("a", b"x").write(&mut out);
    error(&out);
}

#[test]
fn reading_can_be_cancelled() {
    let bytes = rar5(&vec![Block5::file("a", b""); 3000]);
    let stop = || Err(Box::new(VfsError::new(ErrorKind::Retryable, "cancelled")));
    let size = bytes.len() as u64;
    let e = rar::read(
        &mut Cursor::new(&bytes),
        size,
        &ArchiveLimits::DEFAULT,
        &stop,
        &mut |_| Ok(()),
    );
    assert_eq!(e.unwrap_err().kind(), ErrorKind::Retryable);
}

/// The sandbox takes an archive no path leads to, as the mount table's
/// copies are, and one that Duet has open for writing.
#[test]
fn an_unlinked_archive_is_readable() {
    let Ok(tool) = Tool::find(&["bsdtar"]) else {
        return missing("bsdtar");
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.rar");
    std::fs::write(&path, plain5()).unwrap();
    let file = File::options().read(true).write(true).open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(!Path::new(&path).exists());
    let a = ask_tool(&tool, &[text("-xOf"), Arg::Archive], &file);
    let mut differences = Differences::default();
    differences.printed(&a, &contents(&plain5()));
    differences.none();
}

/// This program, confined, called before `main` as in `sandbox.rs`: prints
/// without end, or complains and fails.
#[used]
#[unsafe(link_section = ".init_array")]
static PROGRAM: extern "C" fn() = {
    extern "C" fn before_main() {
        match std::env::args().nth(1).as_deref() {
            Some("do:flood") => while std::io::stdout().write_all(b"y\n").is_ok() {},
            Some("do:chatter") => {
                for _ in 0..100_000 {
                    eprintln!("still at it");
                }
                print!("done");
            }
            Some("do:complain") => {
                eprintln!("no such thing");
                std::process::exit(3);
            }
            _ => return,
        }
        std::process::exit(0);
    }
    before_main
};

/// The comparisons themselves must not hang or fill the memory, whatever a
/// program does; and what it did has to be told.
#[test]
fn an_endless_answer_ends() {
    let tool = Tool::at(&std::env::current_exe().unwrap()).unwrap();
    let file = tempfile::tempfile().unwrap();
    let a = ask_tool(&tool, &[text("do:flood")], &file);
    assert_eq!((a.end, a.out.len() as u64), (RunError::TooMuch, PLENTY));
    let mut d = Differences::default();
    d.printed(&a, b"y\ny\nn");
    assert!(d.0[0].contains("different from byte 4 on"), "{}", d.0[0]);

    let a = ask_tool(&tool, &[text("do:complain")], &file);
    let mut d = Differences::default();
    d.printed(&a, b"");
    assert!(!a.ok() && d.0[0].contains("exit status: 3"), "{}", d.0[0]);
    assert!(d.0[0].contains("stderr: no such thing"), "{}", d.0[0]);

    // More messages than are kept, and than a pipe holds.
    let a = ask_tool(&tool, &[text("do:chatter")], &file);
    assert!(a.ok(), "{:?}", a.end);
    assert_eq!((a.out, a.said.len()), (b"done".to_vec(), 8 << 10));
}

/// The members are paid for before they are kept, and not all at the end.
#[test]
fn the_memory_for_the_members_is_asked_for() {
    let name = "n".repeat(500);
    let blocks: Vec<_> = (0..20_000)
        .map(|i| Block5::file(&format!("{name}{i}"), b""))
        .collect();
    let bytes = rar5(&blocks);
    let read = |most: u64| {
        let mut asked = Vec::new();
        let h = rar::read(
            &mut Cursor::new(&bytes),
            bytes.len() as u64,
            &ArchiveLimits::DEFAULT,
            &|| Ok(()),
            &mut |n| {
                asked.push(n);
                if n <= most {
                    return Ok(());
                }
                Err(Box::new(VfsError::new(ErrorKind::Memory, "no more")))
            },
        );
        (h, asked)
    };
    let (h, asked) = read(u64::MAX);
    let h = h.unwrap();
    let kept: usize = h.members.iter().map(|m| m.name.capacity()).sum();
    let kept = (kept + h.members.capacity() * size_of::<Member>()) as u64;
    let last = *asked.last().unwrap();
    assert!(last <= kept && last + (1 << 20) > kept, "{last} of {kept}");
    assert!(asked.len() > 10, "{asked:?}");

    let (h, asked) = read(5 << 20);
    assert_eq!(h.unwrap_err().kind(), ErrorKind::Memory);
    assert!(asked.iter().filter(|&&n| n > 5 << 20).count() == 1);
}
