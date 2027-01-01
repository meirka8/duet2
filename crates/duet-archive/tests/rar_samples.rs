// SPDX-License-Identifier: MIT
//! RAR archives made by RAR itself (T-6.1.5): ten small ones from
//! libarchive's test suite, in `tests/fixtures/rar/` (its `README.md` says
//! where from, under which licence, and what is in them). Their headers are
//! read, then they are opened through the mount table, and what is
//! compressed is unpacked by `unrar` and 7-Zip in the sandbox, each program
//! by itself. A test that needs a program says so and skips when none is
//! installed; `DUET_REQUIRE_RAR_TOOLS=1` (set in CI) makes that a failure.
//!
//! The archives are untrusted input like any other. What the sandbox does
//! with them when a program misbehaves is in `rar_unpack.rs`.

mod common;

use std::io::{Cursor, Read, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use common::*;
use duet_archive::rar::{self, Encryption, Headers, Kind, Method, Program, RarFormat, Version};
use duet_archive::sandbox::{Arg, Limits, Tool, start};
use duet_archive::{ArchiveLimits, ArchiveProvider};
use duet_types::{Caps, EntryKind, ErrorKind, UnixPathBuf, VPath, VfsError};
use duet_vfs::ListOpts;
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::MountLease;
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

// ------------------------------------------------------------- samples

/// `tests/fixtures/rar/test_read_format_<name>.rar`.
fn sample(name: &str) -> Vec<u8> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rar")
        .join(format!("test_read_format_{name}.rar"));
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// The text of the RAR 2.0 archives.
const DOCUMENT: &[u8] = b"test text document\r\n";

/// The files of the encrypted archives, `a.txt` to `d.txt`.
fn from(file: char) -> Vec<u8> {
    format!("This is from {file}.txt").into_bytes()
}

fn all_four() -> Vec<u8> {
    ['a', 'b', 'c', 'd'].into_iter().flat_map(from).collect()
}

/// The `.bin` files, as libarchive's `verify_data` makes them: 32-bit
/// words, `k² - 3k + 1 + magic` for the `k`th, none below 0.
fn generated(magic: i64, len: usize) -> Vec<u8> {
    (1..=(len / 4) as i64)
        .flat_map(|k| ((k * k - 3 * k + 1 + magic).max(0) as u32).to_le_bytes())
        .collect()
}

/// `test1.bin` to `test4.bin` of the solid one.
fn solid_file(i: i64) -> Vec<u8> {
    generated(i, 4096)
}

/// The compressed file of `rar_unicode`, of which only the header tells.
const UNICODE_PACKED: &str = "abcdefghijklmnopqrs\u{30c6}\u{30b9}\u{30c8}.txt";
const UNICODE_PACKED_CRC: u32 = 0x15b6_d005;

fn headers(bytes: &[u8]) -> Result<Headers, Box<VfsError>> {
    rar::read(
        &mut Cursor::new(bytes),
        bytes.len() as u64,
        &ArchiveLimits::DEFAULT,
        &|| Ok(()),
        &mut |_| Ok(()),
    )
}

fn read_headers(bytes: &[u8]) -> Headers {
    headers(bytes).unwrap_or_else(|e| panic!("{e}"))
}

fn names(h: &Headers) -> Vec<String> {
    h.members
        .iter()
        .map(|m| String::from_utf8(m.name.clone()).unwrap())
        .collect()
}

// ------------------------------------------------------------- helpers

/// The real programs that are installed, each by itself.
fn each_program() -> Vec<Program> {
    let required = std::env::var_os("DUET_REQUIRE_RAR_TOOLS").is_some_and(|v| v == "1");
    let here: Vec<Program> = rar::programs()
        .into_iter()
        .filter(|p| {
            let names: Vec<_> = p.find.iter().map(String::as_str).collect();
            let found = Tool::find(&names).is_ok();
            assert!(
                found || !required,
                "DUET_REQUIRE_RAR_TOOLS=1 but {} is not installed",
                p.name
            );
            if !found {
                eprintln!("{} is not installed: not tried", p.name);
            }
            found
        })
        .collect();
    if here.is_empty() {
        eprintln!("SKIPPED: neither unrar nor 7-Zip is installed");
    }
    here
}

/// An archive opened as a panel would: through the mount table, as a RAR
/// archive, which the registry does not offer yet.
struct Opened {
    w: World,
    root: VPath,
    tab: MountLease,
}

impl Opened {
    /// `bytes` on this machine (a solid archive is read where it is), or on
    /// a server (it is copied first).
    async fn try_new(
        bytes: &[u8],
        programs: Vec<Program>,
        local: bool,
    ) -> Result<Opened, Box<VfsError>> {
        let limits = ArchiveLimits::DEFAULT;
        let w = World::new(MemFs::new(), limits);
        let format = RarFormat {
            programs,
            ..RarFormat::default()
        };
        let provider = ArchiveProvider::new(format, limits);
        w.table.register_provider(Arc::new(provider)).unwrap();
        let container = if local {
            let file = w.dir.path().join("t.rar");
            std::fs::write(&file, bytes).unwrap();
            VPath::local(UnixPathBuf::from_os_lossy(file.as_os_str()).unwrap())
        } else {
            w.remote.put("/t.rar", bytes);
            vp("sftp://host/t.rar")
        };
        let root = nested("rar", container);
        let tab = w.table.mount(root.mount(), "tab").await?;
        Ok(Opened { w, root, tab })
    }

    async fn new(bytes: &[u8], programs: Vec<Program>, local: bool) -> Opened {
        let opened = Opened::try_new(bytes, programs, local).await;
        opened.unwrap_or_else(|e| panic!("{e}"))
    }

    /// With no program to unpack anything.
    async fn plain(bytes: &[u8]) -> Opened {
        Opened::new(bytes, Vec::new(), false).await
    }

    fn at(&self, path: &str) -> VPath {
        if path.is_empty() {
            return self.root.clone();
        }
        path.split('/')
            .fold(self.root.clone(), |p, n| p.join(n).unwrap())
    }

    async fn read(&self, path: &str) -> std::io::Result<Vec<u8>> {
        let opened = self.w.vfs.open_read(&self.at(path)).await;
        let mut v = Vec::new();
        opened
            .map_err(std::io::Error::other)?
            .read_to_end(&mut v)
            .await?;
        Ok(v)
    }

    async fn contents(&self, path: &str) -> Vec<u8> {
        self.read(path)
            .await
            .unwrap_or_else(|e| panic!("reading {path}: {e}"))
    }

    async fn why_not(&self, path: &str) -> String {
        let e = self.w.vfs.open_read(&self.at(path)).await.err();
        let e = e.unwrap_or_else(|| panic!("{path} opened"));
        assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
        e.to_string()
    }

    /// The names in a folder, sorted.
    async fn list(&self, path: &str) -> Vec<String> {
        let mut s = self.w.vfs.read_dir(&self.at(path), ListOpts::full());
        let mut v = Vec::new();
        while let Some(chunk) = s.next().await {
            v.extend(chunk.unwrap().into_iter().map(|e| e.name));
        }
        v.sort();
        v
    }

    async fn link(&self, path: &str) -> String {
        let m = self.w.vfs.stat(&self.at(path), false).await.unwrap();
        assert_eq!(m.kind, EntryKind::Symlink, "{path}");
        m.symlink_target.clone().unwrap()
    }
}

fn sorted(all: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = all.iter().map(|s| (*s).to_owned()).collect();
    v.sort();
    v
}

/// What `program` prints of `archive` when run confined, with `memory` of
/// address space, where `size` bytes are expected: the bytes, and whether it
/// ended well.
fn print(
    program: &Program,
    args: &[Arg],
    archive: &[u8],
    size: u64,
    memory: u64,
) -> (Vec<u8>, std::io::Result<()>) {
    let names: Vec<_> = program.find.iter().map(String::as_str).collect();
    let tool = Tool::find(&names).unwrap();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(archive).unwrap();
    let limits = Limits {
        memory,
        ..Limits::default()
    };
    let mut out =
        start(&tool, args, &file, size, limits).unwrap_or_else(|e| panic!("{}: {e}", program.name));
    let mut v = Vec::new();
    let end = out.read_to_end(&mut v).map(drop);
    (v, end)
}

/// `program`'s arguments for the layout of RAR 4 (`old`) or RAR 5.
fn args_for(program: &Program, old: bool) -> &[Arg] {
    &program.args[usize::from(!old)]
}

// ------------------------------------------------------------- headers

/// What Duet reads in them by itself, and what that settles of the points
/// `src/rar/` marks as unverified.
#[test]
fn headers_of_archives_made_by_rar() {
    // RAR 2.0, stored; `\` between folders, a link's target as its data.
    let bytes = sample("rar");
    let h = read_headers(&bytes);
    assert_eq!(
        (h.version, h.solid, h.locked.is_some()),
        (Version::V4, false, false)
    );
    let all = [
        "test.txt",
        "testlink",
        "testdir/test.txt",
        "testdir",
        "testemptydir",
    ];
    assert_eq!(names(&h), all);
    let kinds: Vec<_> = h.members.iter().map(|m| m.kind.clone()).collect();
    let (file, dir) = (Kind::File, Kind::Dir);
    let link = Kind::Symlink(None);
    assert_eq!(kinds, [file.clone(), link, file, dir.clone(), dir]);
    let m = &h.members;
    assert!(m.iter().all(|m| m.method == Method::Stored));
    assert_eq!(
        (m[0].size, m[0].crc),
        (Some(20), Some(crc32fast::hash(DOCUMENT)))
    );
    assert_eq!(m[0].mode, Some(0o100_644));
    assert_eq!(
        &bytes[m[1].data_at as usize..][..m[1].packed as usize],
        b"test.txt"
    );
    assert_eq!(m[3].mode, Some(0o040_755));

    // The same, cut after its first file.
    let h = read_headers(&sample("rar_noeof"));
    assert_eq!(names(&h), ["test.txt"]);

    // RAR 2.9: names in RAR's Unicode form (the plain one is Shift-JIS),
    // then one in UTF-8 without it, which is also the compressed one.
    let h = read_headers(&sample("rar_unicode"));
    assert_eq!(h.version, Version::V4);
    let all = [
        "\u{8868}\u{3060}\u{3088}/\u{65b0}\u{3057}\u{3044}\u{30d5}\u{30a9}\u{30eb}\u{30c0}/\
         \u{65b0}\u{898f}\u{30c6}\u{30ad}\u{30b9}\u{30c8} \u{30c9}\u{30ad}\u{30e5}\u{30e1}\
         \u{30f3}\u{30c8}.txt",
        "\u{8868}\u{3060}\u{3088}/\u{6f22}\u{5b57}\u{9577}\u{3044}\u{30d5}\u{30a1}\u{30a4}\
         \u{30eb}\u{540d}long-filename-in-\u{6f22}\u{5b57}.txt",
        "\u{8868}\u{3060}\u{3088}/\u{65b0}\u{3057}\u{3044}\u{30d5}\u{30a9}\u{30eb}\u{30c0}",
        "\u{8868}\u{3060}\u{3088}",
        "\u{8868}\u{3060}\u{3088}/\u{30d5}\u{30a1}\u{30a4}\u{30eb}",
        UNICODE_PACKED,
    ];
    assert_eq!(names(&h), all);
    let kinds: Vec<_> = h.members.iter().map(|m| m.kind.clone()).collect();
    assert_eq!(kinds[2..5], [Kind::Dir, Kind::Dir, Kind::Symlink(None)]);
    let packed = &h.members[5];
    let method = Method::Packed {
        solid: false,
        dictionary: 128 << 10,
    };
    assert_eq!(
        (packed.method, packed.size, packed.packed),
        (method, Some(16), 15)
    );
    assert_eq!(packed.crc, Some(UNICODE_PACKED_CRC));

    // RAR 4, two of four files compressed and encrypted, with a salt.
    for (name, solid) in [("rar4_encrypted", false), ("rar4_solid_encrypted", true)] {
        let h = read_headers(&sample(name));
        assert_eq!((h.version, h.solid), (Version::V4, solid), "{name}");
        assert_eq!(names(&h), ["a.txt", "b.txt", "c.txt", "d.txt"]);
        for (m, file) in h.members.iter().zip(['a', 'b', 'c', 'd']) {
            let encrypted = solid || file == 'b' || file == 'd';
            let locked = matches!(m.encryption, Some(Encryption::V4 { salt: Some(_), .. }));
            assert_eq!(locked, encrypted, "{name}: {file}");
            // RAR 4 does not key its checksums.
            assert_eq!(m.crc, Some(crc32fast::hash(&from(file))), "{name}: {file}");
        }
    }

    // RAR 5, compressed.
    let h = read_headers(&sample("rar5_compressed"));
    assert_eq!((h.version, h.solid), (Version::V5, false));
    assert_eq!(names(&h), ["test.bin"]);
    let m = &h.members[0];
    let method = Method::Packed {
        solid: false,
        dictionary: 128 << 10,
    };
    assert_eq!((m.method, m.size, m.packed), (method, Some(1200), 361));
    assert_eq!(m.crc, Some(crc32fast::hash(&generated(0, 1200))));

    // RAR 5, solid: the first file builds on nothing, the others on it.
    let h = read_headers(&sample("rar5_multiple_files_solid"));
    assert_eq!((h.version, h.solid), (Version::V5, true));
    assert_eq!(
        names(&h),
        ["test1.bin", "test2.bin", "test3.bin", "test4.bin"]
    );
    for (i, m) in (1..).zip(&h.members) {
        let method = Method::Packed {
            solid: i > 1,
            dictionary: 1 << 20,
        };
        assert_eq!((m.method, m.size), (method, Some(4096)), "test{i}.bin");
        assert_eq!(m.crc, Some(crc32fast::hash(&solid_file(i))), "test{i}.bin");
    }

    // RAR 5, encrypted: each with a password check, keyed checksums but
    // for the first file of the solid one.
    for (name, solid) in [("rar5_encrypted", false), ("rar5_solid_encrypted", true)] {
        let h = read_headers(&sample(name));
        assert_eq!((h.version, h.solid), (Version::V5, solid), "{name}");
        assert!(h.locked.is_none(), "{name}");
        assert_eq!(names(&h), ["a.txt", "b.txt", "c.txt", "d.txt"]);
        for (m, file) in h.members.iter().zip(['a', 'b', 'c', 'd']) {
            let plain = Some(crc32fast::hash(&from(file)));
            match &m.encryption {
                None => {
                    assert!(!solid && (file == 'a' || file == 'c'), "{name}: {file}");
                    assert_eq!(m.crc, plain);
                }
                Some(Encryption::V5 {
                    rounds,
                    check,
                    keyed_sums,
                    ..
                }) => {
                    assert!(solid || file == 'b' || file == 'd', "{name}: {file}");
                    assert_eq!(*rounds, 15);
                    assert!(check.is_some(), "{name}: {file}");
                    assert_eq!(*keyed_sums, !(solid && file == 'a'), "{name}: {file}");
                    assert_eq!(m.crc == plain, !*keyed_sums, "{name}: {file}");
                }
                other => panic!("{name}: {file}: {other:?}"),
            }
        }
    }

    // RAR 5, names beyond 16 bits; a hard link says the size of its file
    // and a CRC-32 of 0, which Duet takes as "not given".
    let h = read_headers(&sample("rar5_unicode"));
    let (wave, hard, symbolic) = unicode5();
    assert_eq!(names(&h), [wave, hard, symbolic]);
    let m = &h.members;
    assert_eq!(
        (m[0].size, m[0].crc),
        (Some(13), Some(crc32fast::hash(b"Hello, world!")))
    );
    assert_eq!(m[1].kind, Kind::SameAs(wave.into()));
    assert_eq!((m[1].size, m[1].crc, m[1].packed), (Some(13), Some(0), 0));
    assert_eq!(m[2].kind, Kind::Symlink(Some(wave.into())));
}

/// The names of `rar5_unicode`: a file, a hard link to it, and a symbolic
/// one.
fn unicode5() -> (&'static str, &'static str, &'static str) {
    (
        "\u{1f44b}\u{1f30e}.txt",
        "\u{24bd}\u{24d0}\u{24e1}\u{24d3} \u{24c1}\u{24d8}\u{24dd}\u{24da}.txt",
        "\u{1d4ae}\u{1d4ce}\u{1d4c2}\u{1d4b7}\u{1d45c}\u{1d4c1}\u{1d4be}\u{1d4b8} \
         \u{1d43f}\u{1d4be}\u{1d4c3}\u{1d4c0}.txt",
    )
}

/// Every cut and every changed header bit of archives made by RAR:
/// refused, or what is left is whole. Never a panic.
#[test]
fn cuts_and_changed_bits_of_real_archives() {
    let all = [
        "rar",
        "rar_noeof",
        "rar_unicode",
        "rar4_encrypted",
        "rar4_solid_encrypted",
        "rar5_compressed",
        "rar5_multiple_files_solid",
        "rar5_encrypted",
        "rar5_solid_encrypted",
        "rar5_unicode",
    ];
    for name in all {
        let bytes = sample(name);
        let whole = read_headers(&bytes);
        for n in 0..bytes.len() {
            if let Ok(h) = headers(&bytes[..n]) {
                let some = &whole.members[..h.members.len()];
                assert_eq!(h.members, some, "{name} cut at {n}");
            }
        }
        // Data has no checksum of its own but the member's: the headers
        // have theirs.
        let data: Vec<_> = whole
            .members
            .iter()
            .map(|m| m.data_at..m.data_at + m.packed)
            .collect();
        let last = whole.members.last().unwrap();
        for at in 0..(last.data_at + last.packed) as usize {
            if data.iter().any(|r| r.contains(&(at as u64))) {
                continue;
            }
            for bit in 0..8 {
                let mut b = bytes.clone();
                b[at] ^= 1 << bit;
                let noticed = headers(&b).is_err();
                assert!(noticed, "{name}: bit {bit} of byte {at} changed unnoticed");
            }
        }
    }
}

// ------------------------------------------------------- through the panel

/// RAR 2.0, all stored: no program is needed.
#[tokio::test]
async fn an_archive_of_rar_2() {
    let o = Opened::plain(&sample("rar")).await;
    assert_eq!(o.tab.hidden_members(), 0);
    assert_eq!(
        o.list("").await,
        sorted(&["test.txt", "testlink", "testdir", "testemptydir"])
    );
    assert_eq!(o.list("testdir").await, ["test.txt"]);
    assert!(o.list("testemptydir").await.is_empty());
    assert_eq!(o.contents("test.txt").await, DOCUMENT);
    assert_eq!(o.contents("testdir/test.txt").await, DOCUMENT);
    assert_eq!(o.link("testlink").await, "test.txt");
    assert_eq!(o.contents("testlink").await, DOCUMENT);
    let m = o.w.vfs.stat(&o.at("test.txt"), false).await.unwrap();
    assert_eq!((m.kind, m.size, m.mode), (EntryKind::File, 20, Some(0o644)));
    let d = o.w.vfs.stat(&o.at("testdir"), false).await.unwrap();
    assert_eq!((d.kind, d.mode), (EntryKind::Directory, Some(0o755)));
}

/// `rar_noeof` is an archive of RAR 2.0 without its end, which that
/// version did not always write: what is there opens, at once.
/// Archives of RAR 5 cut in a file's data are refused, not read on.
#[tokio::test]
async fn an_archive_without_its_end() {
    let o = Opened::plain(&sample("rar_noeof")).await;
    assert_eq!(o.list("").await, ["test.txt"]);
    assert_eq!(o.contents("test.txt").await, DOCUMENT);
    assert_eq!(o.tab.hidden_members(), 0);

    let compressed = sample("rar5_compressed");
    let at = read_headers(&compressed).members[0].data_at as usize;
    let solid = sample("rar5_multiple_files_solid");
    let third = read_headers(&solid).members[2].data_at as usize;
    for (name, cut) in [
        ("rar5_compressed", &compressed[..at + 100]),
        ("rar5_multiple_files_solid", &solid[..third + 10]),
    ] {
        let e = Opened::try_new(cut, Vec::new(), false).await.err();
        let e = e.unwrap_or_else(|| panic!("{name} opened"));
        assert_eq!(e.kind(), ErrorKind::Fatal, "{name}: {e}");
        assert!(e.to_string().contains("end is missing"), "{name}: {e}");
    }
    // At the end of a file, it is as if it were the last.
    let o = Opened::plain(&solid_cut_after_the_second()).await;
    assert_eq!(o.list("").await, ["test1.bin", "test2.bin"]);
}

/// `rar5_multiple_files_solid` up to the end of its second file.
fn solid_cut_after_the_second() -> Vec<u8> {
    let solid = sample("rar5_multiple_files_solid");
    let second = &read_headers(&solid).members[1];
    solid[..(second.data_at + second.packed) as usize].to_vec()
}

#[tokio::test]
async fn names_in_unicode() {
    let o = Opened::plain(&sample("rar_unicode")).await;
    assert_eq!(o.tab.hidden_members(), 0);
    let top = "\u{8868}\u{3060}\u{3088}";
    let folder = "\u{65b0}\u{3057}\u{3044}\u{30d5}\u{30a9}\u{30eb}\u{30c0}";
    let long = "\u{6f22}\u{5b57}\u{9577}\u{3044}\u{30d5}\u{30a1}\u{30a4}\u{30eb}\u{540d}\
                long-filename-in-\u{6f22}\u{5b57}.txt";
    let link = "\u{30d5}\u{30a1}\u{30a4}\u{30eb}";
    let empty = "\u{65b0}\u{898f}\u{30c6}\u{30ad}\u{30b9}\u{30c8} \
                 \u{30c9}\u{30ad}\u{30e5}\u{30e1}\u{30f3}\u{30c8}.txt";
    assert_eq!(o.list("").await, sorted(&[top, UNICODE_PACKED]));
    assert_eq!(o.list(top).await, sorted(&[folder, long, link]));
    assert_eq!(o.list(&format!("{top}/{folder}")).await, [empty]);
    assert_eq!(o.contents(&format!("{top}/{long}")).await, b"kanji");
    assert_eq!(o.contents(&format!("{top}/{folder}/{empty}")).await, b"");
    assert_eq!(o.link(&format!("{top}/{link}")).await, long);
    assert_eq!(o.contents(&format!("{top}/{link}")).await, b"kanji");

    let o = Opened::plain(&sample("rar5_unicode")).await;
    assert_eq!(o.tab.hidden_members(), 0);
    let (wave, hard, symbolic) = unicode5();
    assert_eq!(o.list("").await, sorted(&[wave, hard, symbolic]));
    assert_eq!(o.contents(wave).await, b"Hello, world!");
    assert_eq!(o.contents(hard).await, b"Hello, world!");
    assert_eq!(o.link(symbolic).await, wave);
}

/// Duet doesn't decrypt RAR yet: encrypted files are listed, are
/// confidential, and say why they don't open; the others open.
#[tokio::test]
async fn encrypted_files_are_listed_and_refused() {
    for name in ["rar4_encrypted", "rar5_encrypted"] {
        let o = Opened::plain(&sample(name)).await;
        assert_eq!(o.list("").await, ["a.txt", "b.txt", "c.txt", "d.txt"]);
        assert_eq!(o.contents("a.txt").await, from('a'), "{name}");
        assert_eq!(o.contents("c.txt").await, from('c'), "{name}");
        for secret in ["b.txt", "d.txt"] {
            assert!(o.why_not(secret).await.contains("encrypted"), "{name}");
            let m = o.w.vfs.stat(&o.at(secret), false).await.unwrap();
            assert_eq!(m.size, 18, "{name}: {secret}");
            assert!(o.w.vfs.content_traits(&o.at(secret)).confidential);
        }
        assert!(!o.w.vfs.content_traits(&o.at("a.txt")).confidential);
    }
    for name in ["rar4_solid_encrypted", "rar5_solid_encrypted"] {
        let o = Opened::plain(&sample(name)).await;
        for secret in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            assert!(o.why_not(secret).await.contains("encrypted"), "{name}");
            assert!(o.w.vfs.content_traits(&o.at(secret)).confidential);
        }
    }
}

// ------------------------------------------------ through the programs

#[tokio::test]
async fn a_compressed_file_of_rar_5() {
    let want = generated(0, 1200);
    for program in each_program() {
        let name = program.name;
        for local in [true, false] {
            let o = Opened::new(&sample("rar5_compressed"), vec![program.clone()], local).await;
            let at = o.at("test.bin");
            assert_eq!(o.w.vfs.stat(&at, false).await.unwrap().size, 1200);
            let caps = o.w.vfs.caps_for(&at);
            assert!(caps.contains(Caps::RANDOM_READ) && !caps.contains(Caps::CHEAP_SEEK));
            assert!(o.contents("test.bin").await == want, "{name}");
            // From the middle, and back.
            let mut r = o.w.vfs.open_read(&at).await.unwrap();
            for pos in [1000usize, 4, 1196] {
                r.seek(SeekFrom::Start(pos as u64)).await.unwrap();
                let mut b = [0; 4];
                r.read_exact(&mut b).await.unwrap();
                assert_eq!(b, want[pos..pos + 4], "{name}: at {pos}");
            }
        }
    }
}

/// RAR 2.9, the layout of RAR 3 and 4: the one compressed file of
/// `rar_unicode`, unpacked from an archive of its own that Duet writes.
#[tokio::test]
async fn a_compressed_file_of_rar_3() {
    for program in each_program() {
        let o = Opened::new(&sample("rar_unicode"), vec![program.clone()], false).await;
        let got = o.contents(UNICODE_PACKED).await;
        assert_eq!(got.len(), 16, "{}", program.name);
        assert_eq!(
            crc32fast::hash(&got),
            UNICODE_PACKED_CRC,
            "{}",
            program.name
        );
        // The stored one beside it is read in place.
        let top = "\u{8868}\u{3060}\u{3088}";
        let long = "\u{6f22}\u{5b57}\u{9577}\u{3044}\u{30d5}\u{30a1}\u{30a4}\u{30eb}\u{540d}\
                    long-filename-in-\u{6f22}\u{5b57}.txt";
        assert_eq!(o.contents(&format!("{top}/{long}")).await, b"kanji");
    }
}

#[tokio::test]
async fn a_solid_archive_of_rar_5() {
    let bytes = sample("rar5_multiple_files_solid");
    for program in each_program() {
        let name = program.name;
        for local in [true, false] {
            let o = Opened::new(&bytes, vec![program.clone()], local).await;
            // Out of order, then in order.
            for i in [3, 1, 4, 2, 1, 2, 3, 4] {
                let got = o.contents(&format!("test{i}.bin")).await;
                assert!(got == solid_file(i), "{name}, local {local}: test{i}.bin");
            }
        }
        // Without its end: what is there unpacks.
        let o = Opened::new(&solid_cut_after_the_second(), vec![program.clone()], true).await;
        for i in [1, 2] {
            let got = o.contents(&format!("test{i}.bin")).await;
            assert!(got == solid_file(i), "{name}, cut: test{i}.bin");
        }
    }
}

/// With the password, the programs unpack what Duet can't yet, in the
/// sandbox; with a wrong one they fail, and print nothing of the text.
///
/// The password is given on the command line here only: that is no way for
/// Duet to pass one, as any process can read it there. The RAR 5 password
/// is confirmed by the archives' check values; the RAR 4 one is assumed.
#[test]
fn passwords_as_the_programs_take_them() {
    let with = |args: &[Arg], password: &'static str| -> Vec<Arg> {
        let swap = |a: &Arg| match a {
            Arg::Text("-p-") => Arg::Text(password),
            a => a.clone(),
        };
        args.iter().map(swap).collect()
    };
    let want = all_four();
    for program in each_program() {
        let name = program.name;
        for (archive, old) in [
            ("rar5_solid_encrypted", false),
            ("rar4_solid_encrypted", true),
        ] {
            let bytes = sample(archive);
            let args = args_for(&program, old);
            assert!(args.iter().any(|a| matches!(a, Arg::Text("-p-"))), "{name}");
            let right = with(args, "-ppassword");
            let (got, end) = print(&program, &right, &bytes, want.len() as u64, 256 << 20);
            assert!(end.is_ok(), "{name}: {archive}: {end:?}");
            assert!(got == want, "{name}: {archive}: {}", got.escape_ascii());

            let wrong = with(args, "-pwrong");
            let (got, end) = print(&program, &wrong, &bytes, want.len() as u64, 256 << 20);
            assert!(
                end.is_err(),
                "{name}: {archive}: a wrong password went through"
            );
            let shown = got.windows(12).any(|w| w == b"This is from");
            assert!(!shown, "{name}: {archive}: {}", got.escape_ascii());
        }
    }
}

/// The programs unpack real compressed data without threads (the sandbox
/// has none) and in far less address space than Duet gives them (the
/// dictionary and 128 MiB).
#[test]
fn compressed_data_needs_no_threads_and_little_memory() {
    const LITTLE: u64 = 96 << 20;
    // The compressed file of `rar_unicode` in an archive of its own: the
    // main header (13 bytes), then the file's block and the end.
    let unicode = sample("rar_unicode");
    let h = read_headers(&unicode);
    let before = &h.members[4];
    let main_end = rar::MAGIC_V4.len() + 13;
    assert_eq!(unicode[main_end + 2], 0x74, "a file's block");
    let block = (before.data_at + before.packed) as usize;
    let alone = [&unicode[..main_end], &unicode[block..]].concat();
    assert_eq!(names(&read_headers(&alone)), [UNICODE_PACKED]);

    let solid: Vec<u8> = (1..=4).flat_map(solid_file).collect();
    for program in each_program() {
        let name = program.name;
        let five = args_for(&program, false);
        let bytes = sample("rar5_compressed");
        let (got, end) = print(&program, five, &bytes, 1200, LITTLE);
        assert!(end.is_ok() && got == generated(0, 1200), "{name}: {end:?}");

        let bytes = sample("rar5_multiple_files_solid");
        let (got, end) = print(&program, five, &bytes, solid.len() as u64, LITTLE);
        assert!(end.is_ok() && got == solid, "{name}: {end:?}");

        let (got, end) = print(&program, args_for(&program, true), &alone, 16, LITTLE);
        assert!(end.is_ok(), "{name}: {end:?}");
        assert_eq!(crc32fast::hash(&got), UNICODE_PACKED_CRC, "{name}");
    }
}
