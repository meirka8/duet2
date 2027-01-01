// SPDX-License-Identifier: MIT
//! Packed RAR members (T-6.1.5): the driver between a member and the
//! program that unpacks it.
//!
//! **Few archives here were packed by RAR**: nothing here can make one. So
//! the real programs mostly get stored members, sent through the driver all
//! the same (`stored_too`), and packed ones go to programs of our own: this
//! test program, confined ([`PROGRAM`]), which "unpacks" a format of its own
//! ([`toy`]) and misbehaves on request. The exceptions are the archives from
//! libarchive's tests in `tests/fixtures/rar/` ([`made_by_rar`]). With them,
//! a program of our own misbehaves first, and then the real one unpacks
//! real compressed data. `rar_samples.rs` reads them in the ordinary way.

mod common;
mod iso_util;
mod rar_support;
mod zip_support;

use std::io::{Read, SeekFrom, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use common::*;
use duet_archive::rar::{self, Program, RarData, RarFormat, RarState, programs};
use duet_archive::sandbox::{Arg, BACKGROUND_AT_ONCE, MOST_AT_ONCE, Tool};
use duet_archive::tar::SpillConfig;
use duet_archive::{ArchiveFormat, ArchiveIndex, ArchiveLimits, ArchiveProvider};
use duet_types::{Caps, ErrorKind, UnixPathBuf, VPath, VfsError};
use duet_vfs::conformance::{Features, Mounted, ReadOnlyBackend, Tree, TreeEntry};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{MountSource, ScratchSpace, TypedProvider};
use duet_vfs::{AsyncReadSeek, LocalFs};
use rar_support::*;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

// ------------------------------------------------- programs of our own

const MARK: &[u8] = b"\0TOY";

fn stretch(seed: u8, from: usize, len: usize) -> Vec<u8> {
    let at = |i: usize| (i as u32).wrapping_mul(2_654_435_761) >> 24;
    (from..from + len)
        .map(|i| (at(i) as u8).wrapping_add(seed))
        .collect()
}

/// Data for the program of our own, which makes `len` bytes of it. Padded:
/// Duet refuses what claims to be packed a thousand times over.
fn toy(seed: u8, len: usize) -> Vec<u8> {
    let mut v = MARK.to_vec();
    v.extend((len as u32).to_le_bytes());
    v.push(seed);
    v.resize(v.len() + len / 500, 0xee);
    v
}

fn print(data: &[u8]) {
    let mut out = std::io::stdout();
    if out.write_all(data).and_then(|()| out.flush()).is_err() {
        std::process::exit(9);
    }
}

fn print_toys(archive: &[u8], skew: isize) {
    for (i, w) in archive.windows(9).enumerate() {
        if &w[..4] != MARK {
            continue;
        }
        let len = u32::from_le_bytes(w[4..8].try_into().unwrap()) as usize;
        let len = len.saturating_add_signed(skew);
        for from in (0..len).step_by(1 << 16) {
            print(&stretch(w[8], from, (len - from).min(1 << 16)));
        }
        assert!(i < archive.len());
    }
}

fn hang() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Runs before `main`, where this program is one of those the driver
/// starts.
#[used]
#[unsafe(link_section = ".init_array")]
static PROGRAM: extern "C" fn() = {
    extern "C" fn before_main() {
        let mut args = std::env::args().skip(1);
        let Some(what) = args.next().filter(|a| a.starts_with("do:")) else {
            return;
        };
        let mut archive = Vec::new();
        let path = args.next().unwrap();
        let mut file = std::fs::File::open(path).unwrap();
        file.read_to_end(&mut archive).unwrap();
        match &what[3..] {
            "toy" => print_toys(&archive, 0),
            "short" => print_toys(&archive, -1),
            "long" => print_toys(&archive, 1),
            // What is stored, as a real one would.
            "stored" => {
                let h = rar::read(
                    &mut std::io::Cursor::new(&archive),
                    archive.len() as u64,
                    &ArchiveLimits::DEFAULT,
                    &|| Ok(()),
                    &mut |_| Ok(()),
                )
                .unwrap();
                for m in h.members.iter().filter(|m| m.kind == rar::Kind::File) {
                    print(&archive[m.data_at as usize..][..m.packed as usize]);
                }
            }
            "nothing" => std::process::exit(2),
            "checksum" => std::process::exit(3),
            // 60 times 50 ms.
            "slow" => {
                let all = stretch(1, 0, 60_000);
                for piece in all.chunks(1000) {
                    print(piece);
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            "complain" => {
                print_toys(&archive, 0);
                std::process::exit(2);
            }
            // As much as a reader asks for at once, and then no more.
            "hang" => {
                print(&stretch(1, 0, 256 << 10));
                hang();
            }
            "hang-at-once" | "hang-until-killed" => hang(),
            // As when the drive the archive is on goes away.
            "bus" => {
                print(&stretch(0, 0, 10));
                let len = archive.len().next_multiple_of(4096) + 4096;
                unsafe {
                    let (read, shared) = (libc::PROT_READ, libc::MAP_SHARED);
                    let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
                    let map = libc::mmap(std::ptr::null_mut(), len, read, shared, fd, 0);
                    assert_ne!(map, libc::MAP_FAILED);
                    map.cast::<u8>().add(len - 1).read_volatile();
                }
            }
            "close-and-hang" => {
                print_toys(&archive, 0);
                drop(unsafe { std::os::fd::OwnedFd::from_raw_fd(1) });
                hang();
            }
            _ => std::process::exit(7),
        }
        std::process::exit(0);
    }
    before_main
};

fn own(what: &'static str) -> Program {
    let me = std::env::current_exe().unwrap();
    Program {
        name: "our own program",
        find: vec![me.to_str().unwrap().into()],
        args: [(); 2].map(|()| vec![Arg::Text(what), Arg::Archive]),
        prints_links: false,
        prints_copies: false,
        bad_checksum: None,
    }
}

fn with(programs: Vec<Program>) -> RarFormat {
    RarFormat {
        programs,
        ..RarFormat::default()
    }
}

/// Without files in which members are kept that are read again.
fn no_spills(fmt: RarFormat) -> RarFormat {
    RarFormat {
        spill: SpillConfig::OFF,
        ..fmt
    }
}

/// The real ones that are here; in CI all have to be.
fn real() -> Vec<Program> {
    let here = |p: &Program| {
        let names: Vec<_> = p.find.iter().map(String::as_str).collect();
        let found = Tool::find(&names).is_ok();
        assert!(
            found || std::env::var_os("DUET_REQUIRE_RAR_TOOLS").is_none_or(|v| v != "1"),
            "{} is not installed",
            p.name
        );
        found
    };
    programs().into_iter().filter(here).collect()
}

// ------------------------------------------------------------- helpers

struct Raw {
    fmt: RarFormat,
    src: MountSource,
    index: Arc<ArchiveIndex<RarData>>,
    state: RarState,
    space: ScratchSpace,
    remote: MemFs,
    _tmp: tempfile::TempDir,
}

impl Raw {
    async fn new(bytes: &[u8], fmt: RarFormat) -> Raw {
        let remote = MemFs::new();
        remote.put("/t.rar", bytes);
        let src = source(remote.clone(), "/t.rar", "rar");
        Raw::of(src, remote, fmt).await
    }

    async fn of(mut src: MountSource, remote: MemFs, fmt: RarFormat) -> Raw {
        let tmp = tempfile::tempdir().unwrap();
        let space = ScratchSpace::standalone(tmp.path().join("mounts"), Some(256 << 20));
        src.options.scratch = Some(space.clone());
        let provider = ArchiveProvider::new(fmt.clone(), ArchiveLimits::DEFAULT);
        let index = provider.open_index(&src).await.unwrap();
        let state = fmt.mount_state(&src, &index).unwrap();
        Raw {
            fmt,
            src,
            index,
            state,
            space,
            remote,
            _tmp: tmp,
        }
    }

    /// The archive as a file on this machine.
    async fn local(bytes: &[u8], fmt: RarFormat) -> (Raw, tempfile::NamedTempFile) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(bytes).unwrap();
        let mut src = source(MemFs::new(), "/t.rar", "rar");
        src.path = VPath::local(UnixPathBuf::from_os_lossy(file.path().as_os_str()).unwrap());
        src.id = nested("rar", src.path.clone()).mount().clone();
        src.fs = Arc::new(LocalFs);
        src.size = bytes.len() as u64;
        (Raw::of(src, MemFs::new(), fmt).await, file)
    }

    async fn open(&self, name: &str) -> Result<Box<dyn AsyncReadSeek>, Box<VfsError>> {
        let path = UnixPathBuf::new(&format!("/{name}")).unwrap();
        let id = self.index.lookup(&path, true).unwrap();
        let member = self.index.file(id).unwrap();
        self.fmt.open_member(&self.src, &self.state, member).await
    }

    async fn read(&self, name: &str) -> std::io::Result<Vec<u8>> {
        let mut r = self.open(name).await.map_err(std::io::Error::other)?;
        let mut v = Vec::new();
        r.read_to_end(&mut v).await?;
        Ok(v)
    }

    async fn error(&self, name: &str) -> std::io::Error {
        self.read(name).await.expect_err(name)
    }

    async fn why_not(&self, name: &str) -> String {
        let e = self.open(name).await.err().expect(name);
        assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
        e.to_string()
    }
}

/// Waits for what other threads do.
async fn until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < end, "{what}");
        tokio::task::yield_now().await;
    }
}

/// Method 3 without anything else.
const PACKED: u64 = 3 << 7;
const SOLID: u64 = 0x40;

fn toy5(name: &str, packing: u64, seed: u8, len: usize) -> Block5 {
    let data = toy(seed, len);
    let mut b = Block5::packed(name, packing, len as u64, &data);
    // Behind a size of any length.
    let at = numbers(&[0x06, len as u64, 0o100_644]).len() + 4;
    let sum = crc32fast::hash(&stretch(seed, 0, len));
    b.fields[at..at + 4].copy_from_slice(&sum.to_le_bytes());
    b
}

fn solid5(blocks: &[Block5]) -> Vec<u8> {
    let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
    Block5::main(4).write(&mut out);
    blocks.iter().for_each(|b| b.write(&mut out));
    Block5::end().write(&mut out);
    out
}

fn solid4(blocks: &[Block4]) -> Vec<u8> {
    let mut out = b"Rar!\x1a\x07\x00".to_vec();
    Block4::main(8).write(&mut out);
    blocks.iter().for_each(|b| b.write(&mut out));
    Block4::end().write(&mut out);
    out
}

/// Members f0, f1, ... of one solid archive.
fn toys(n: u8, len: usize) -> Vec<u8> {
    let member = |i| toy5(&format!("f{i}"), PACKED | SOLID, i, len);
    solid5(&(0..n).map(member).collect::<Vec<_>>())
}

// --------------------------------------------------- the real programs

fn stored(program: Program) -> RarFormat {
    RarFormat {
        stored_too: true,
        ..with(vec![program])
    }
}

#[tokio::test]
async fn members_by_themselves() {
    // In memory, and too large for that.
    let small = stretch(1, 0, 300_000);
    let large = stretch(2, 0, 17 << 20);
    let mut hash = numbers(&[0]);
    let of_data = "fd3ba98f134ab71e08052c5c8804e4f6064e62bb1382daf89afca6a8a143f056";
    hash.extend((0..32).map(|i| u8::from_str_radix(&of_data[2 * i..2 * i + 2], 16).unwrap()));
    let five = rar5(&[
        Block5::dir("d"),
        Block5::file("d/small", &small),
        Block5::file("-odd name\n", b"dashed"),
        Block5::packed("blake", 0, 4, b"data")
            .no_crc()
            .record(2, &hash),
        Block5::file("empty", b""),
        Block5::file("large", &large),
        Block5::file("one", b"1"),
    ]);
    let four = rar4(&[
        Block4::file("d\\small", &small),
        Block4::link("link", "one"),
        Block4::file("large", &large),
        Block4::file("one", b"1"),
    ]);
    for program in real() {
        let name = program.name;
        let raw = Raw::new(&five, stored(program.clone())).await;
        assert!(raw.read("d/small").await.unwrap() == small, "{name}");
        assert_eq!(raw.space.bytes_in_use(), 0);
        assert_eq!(raw.read("-odd name\n").await.unwrap(), b"dashed");
        assert_eq!(raw.read("blake").await.unwrap(), b"data");
        assert_eq!(raw.read("empty").await.unwrap(), b"");
        let mut r = raw.open("large").await.unwrap();
        let mut b = vec![0; 1000];
        r.read_exact(&mut b).await.unwrap();
        assert!(raw.space.bytes_in_use() > 17 << 20, "a copy on the disk");
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).await.unwrap();
        assert!([b, rest].concat() == large, "{name}");
        assert_eq!(raw.space.bytes_in_use(), 0, "{name}: and gone");
        assert_eq!(raw.state.started(), 4, "{name}");
        assert_eq!((raw.state.waiting(), raw.state.memory()), ((0, 0), 0));

        let raw = Raw::new(&four, stored(program)).await;
        assert!(raw.read("d/small").await.unwrap() == small, "{name}");
        assert!(raw.read("large").await.unwrap() == large, "{name}");
        assert_eq!(raw.read("one").await.unwrap(), b"1", "{name}");
    }
}

/// Everything that could make a program print something else than Duet
/// expects, in one solid archive for each layout.
#[tokio::test]
async fn members_of_a_solid_archive() {
    let old5 = Block5::file("v", b"<old>").record(4, &numbers(&[0, 1]));
    let five = solid5(&[
        Block5::file("first", b"<first>"),
        Block5::dir("dir"),
        Block5::link("soft", 1, "first"),
        Block5::link("hard", 4, "first"),
        Block5::file("empty", b""),
        old5,
        Block5::file("v", b"<new>"),
        Block5::file("twice", b"<1>"),
        Block5::file("twice", b"<2>"),
        Block5::file("../out", b"<out>"),
        Block5::file("/abs", b"<abs>"),
        Block5::file("-x", b"<x>"),
        Block5::file("@list", b"<list>"),
        Block5::file("big", &stretch(3, 0, 200_000)),
        Block5 {
            kind: 3,
            ..Block5::file("CMT", b"a comment")
        },
        Block5::file("last", b"<last>"),
    ]);
    let four = solid4(&[
        Block4::file("first", b"<first>"),
        Block4::dir("dir"),
        Block4::link("soft", "first"),
        Block4::file("empty", b""),
        Block4::entry(0x800, 0o100_600, b"v;1", &[], b"<old>", None),
        Block4::file("v", b"<new>"),
        Block4::file("twice", b"<1>"),
        Block4::file("twice", b"<2>"),
        Block4::file("..\\out", b"<out>"),
        Block4::entry(0, 0o010_600, b"pipe", &[], b"<pipe>", None),
        Block4::file("big", &stretch(3, 0, 200_000)),
        Block4::file("last", b"<last>"),
    ]);
    for (program, bytes) in real().iter().flat_map(|p| [(p, &five), (p, &four)]) {
        let name = program.name;
        let raw = Raw::new(bytes, stored(program.clone())).await;
        for (member, want) in [
            ("first", &b"<first>"[..]),
            ("v;1", b"<old>"),
            ("v", b"<new>"),
            ("twice", b"<2>"),
            ("last", b"<last>"),
        ] {
            assert_eq!(raw.read(member).await.unwrap(), want, "{name}: {member}");
        }
        assert_eq!(raw.state.started(), 1, "{name}: one after another");
        assert!(raw.read("big").await.unwrap() == stretch(3, 0, 200_000));
        assert_eq!(raw.state.started(), 2, "{name}: back");
    }
}

/// Read where it is.
#[tokio::test]
async fn a_solid_archive_on_this_machine() {
    let files: Vec<_> = (0..5u8)
        .map(|i| (format!("f{i}"), stretch(i, 0, 70_000)))
        .collect();
    let five: Vec<_> = files.iter().map(|(n, d)| Block5::file(n, d)).collect();
    let four: Vec<_> = files.iter().map(|(n, d)| Block4::file(n, d)).collect();
    for program in real() {
        for bytes in [solid5(&five), solid4(&four)] {
            let (raw, _file) = Raw::local(&bytes, stored(program.clone())).await;
            for (name, data) in &files {
                assert!(raw.read(name).await.unwrap() == *data, "{}", program.name);
            }
            assert_eq!(raw.state.started(), 1);
        }
    }
}

/// 7-Zip prints a copy's data once more, `unrar` does not: neither may show
/// one file's bytes as another's.
#[tokio::test]
async fn copies_in_a_solid_archive() {
    let first = vec![b'1'; 700_000];
    let last = vec![b'L'; 900_000];
    let sum = crc32fast::hash(&first);
    let size = first.len() as u64;
    let with_copy = |copy: Block5| {
        solid5(&[
            Block5::file("first", &first),
            Block5::link("hard", 4, "first"),
            copy,
            Block5::file("last", &last),
        ])
    };
    let copy = Block5::link_with("again", 5, "first", size, sum);
    let vague = Block5 {
        // The checksum's flag, and it: before method, system and name.
        fields: {
            let mut f = copy.fields.clone();
            f[0] &= !0x04;
            let end = f.len() - 3 - "again".len();
            f.drain(end - 4..end);
            f
        },
        ..Block5::link_with("again", 5, "first", size, sum)
    };
    for program in real() {
        let name = program.name;
        let raw = Raw::new(&with_copy(copy.clone()), no_spills(stored(program.clone()))).await;
        let mut r = raw.open("last").await.unwrap();
        let mut head = vec![0; 300_000];
        r.read_exact(&mut head).await.unwrap();
        assert!(head == last[..300_000], "{name}");
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).await.unwrap();
        assert!(rest == last[300_000..], "{name}");
        assert!(raw.read("again").await.unwrap() == first, "{name}");

        // Without a checksum nobody could tell.
        let raw = Raw::new(&with_copy(vague.clone()), stored(program.clone())).await;
        if program.prints_copies {
            let e = raw.why_not("last").await;
            assert!(e.contains("copies") && e.contains("Install unrar"), "{e}");
        } else {
            assert!(raw.read("last").await.unwrap() == last, "{name}");
        }
    }
}

/// Data that looks like an archive of another kind is not taken for one.
#[tokio::test]
async fn archives_as_data() {
    let content = stretch(4, 0, 15_000);
    let zip = zip_support::zip(&[zip_support::M::file("f", &content)]);
    let iso = iso_util::iso(
        iso_util::Names::Plain,
        &[iso_util::N::file("F.;1", &content)],
    );
    let sum = crc32fast::hash(&content).to_le_bytes();
    let size = content.len() as u64;
    // Said to be packed, and to be what is in the archive inside.
    let five = |data: &[u8]| {
        let mut b = Block5::packed("f", PACKED, size, data);
        let at = numbers(&[0x06, size, 0o100_644]).len() + 4;
        b.fields[at..at + 4].copy_from_slice(&sum);
        rar5(&[b])
    };
    let four = |data: &[u8]| {
        let mut b = Block4::entry(0, 0o100_644, b"f", &[], data, None);
        b.fields[4..8].copy_from_slice(&(size as u32).to_le_bytes());
        b.fields[9..13].copy_from_slice(&sum);
        b.fields[18] = 0x33;
        rar4(&[b])
    };
    let mut forged = vec![five(&zip), four(&zip)];
    // An image is known by what is at 32 KiB: with headers of any length
    // before it.
    for head in 40..90 {
        forged.extend([five(&iso[head..]), four(&iso[head..])]);
    }
    for program in real() {
        let name = program.name;
        for bytes in &forged {
            let raw = Raw::new(bytes, with(vec![program.clone()])).await;
            let e = raw.error("f").await;
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{name}: {e}");
        }
        // Honest ones, the last with its end where a zip has it.
        for data in [&zip, &iso] {
            let five = [Block5::file("a", b"text"), Block5::file("b", data)];
            let four = [Block4::file("a", b"text"), Block4::file("b", data)];
            for bytes in [rar5(&five), solid5(&five), rar4(&four), solid4(&four)] {
                let raw = Raw::new(&bytes, stored(program.clone())).await;
                assert_eq!(raw.read("a").await.unwrap(), b"text", "{name}");
                assert!(raw.read("b").await.unwrap() == *data, "{name}");
            }
        }
    }
}

/// How little address space the programs get by with, so that what they are
/// given is not only enough by accident.
#[tokio::test]
async fn the_programs_need_less_memory_than_they_get() {
    use duet_archive::sandbox::{Limits, start};
    let bytes = rar5(&[Block5::file("f", &stretch(1, 0, 100_000))]);
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&bytes).unwrap();
    for program in real() {
        let names: Vec<_> = program.find.iter().map(String::as_str).collect();
        let tool = Tool::find(&names).unwrap();
        let limits = Limits {
            memory: 96 << 20,
            ..Limits::default()
        };
        let mut out = start(&tool, &program.args[1], &file, 100_000, limits).unwrap();
        let mut v = Vec::new();
        out.read_to_end(&mut v)
            .unwrap_or_else(|e| panic!("{}: {e}", program.name));
        assert!(v == stretch(1, 0, 100_000));
    }
}

// ------------------------------------------------------- packed members

#[tokio::test]
async fn a_packed_member_from_any_place() {
    const LEN: usize = 3_000_000;
    let all = stretch(5, 0, LEN);
    let bytes = rar5(&[
        toy5("other", PACKED, 9, 1000),
        toy5("f", PACKED | 4 << 10, 5, LEN),
    ]);
    // With the disk to keep it on, and (as a password protects it) without.
    for confidential in [false, true] {
        let mut raw = Raw::new(&bytes, with(vec![own("do:toy")])).await;
        raw.src.confidential = confidential;
        let member = raw.index.lookup(&UnixPathBuf::new("/f").unwrap(), true);
        let member = raw.index.file(member.unwrap()).unwrap();
        let caps = raw
            .fmt
            .member_caps_for(Caps::RANDOM_READ | Caps::CHEAP_SEEK, member.data);
        assert_eq!(caps, Caps::RANDOM_READ);

        let mut r = raw.open("f").await.unwrap();
        assert_eq!(raw.state.started(), 0, "not before it is read");
        for at in [2_000_000, 100, 2_900_000, 2_899_000, 0, LEN - 10] {
            r.seek(SeekFrom::Start(at as u64)).await.unwrap();
            let mut b = vec![0; 1000.min(LEN - at)];
            r.read_exact(&mut b).await.unwrap();
            assert!(b == all[at..at + b.len()], "{at}");
        }
        assert_eq!(r.read(&mut [0; 9]).await.unwrap(), 0);
        drop(r);
        assert_eq!(raw.state.waiting(), (0, 0));
        assert_eq!(raw.state.spill_files(), usize::from(!confidential));
        let before = raw.state.started();
        assert!(raw.read("f").await.unwrap() == all);
        assert_eq!(raw.state.started() == before, !confidential);
        assert_eq!(raw.read("other").await.unwrap(), stretch(9, 0, 1000));
    }
}

#[tokio::test]
async fn a_wrong_checksum_is_found_wherever_reading_began() {
    let mut wrong = toy5("f", PACKED, 5, 1_000_000);
    let n = wrong.data.len();
    // The same data, said to add up to something else.
    wrong = Block5 {
        data: toy(6, 1_000_000),
        ..wrong
    };
    assert_eq!(wrong.data.len(), n);
    let format = no_spills(with(vec![own("do:toy")]));
    let raw = Raw::new(&rar5(&[wrong]), format).await;
    let e = raw.error("f").await;
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
    assert!(e.to_string().contains("CRC-32"), "{e}");
    let mut r = raw.open("f").await.unwrap();
    r.seek(SeekFrom::End(-1)).await.unwrap();
    for _ in 0..2 {
        let e = r.read(&mut [0; 5]).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
    }
    // Not even at the very end, for one that never reads that far.
    let mut r = raw.open("f").await.unwrap();
    r.read_exact(&mut [0; 1000]).await.unwrap();
    assert_eq!(raw.state.waiting(), (0, 1));
    drop(r);
    assert_eq!(raw.state.waiting(), (0, 0));
}

#[tokio::test]
async fn a_wrong_length_or_none_at_all() {
    let bytes = rar5(&[toy5("f", PACKED, 5, 100_000)]);
    for what in ["do:short", "do:long", "do:nothing"] {
        let raw = Raw::new(&bytes, with(vec![own(what)])).await;
        let e = raw.error("f").await;
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{what}: {e}");
        assert_eq!((raw.state.waiting(), raw.state.memory()), ((0, 0), 0));
    }
    // The next one, only if there was nothing.
    let raw = Raw::new(&bytes, with(vec![own("do:nothing"), own("do:toy")])).await;
    assert!(raw.read("f").await.unwrap() == stretch(5, 0, 100_000));
    assert_eq!(raw.state.started(), 2);
    let raw = Raw::new(&bytes, with(vec![own("do:short"), own("do:toy")])).await;
    raw.error("f").await;
    // Which they were, and what may help.
    let called = |name, what| Program { name, ..own(what) };
    let nothing = |names: &[&'static str]| {
        let all = names.iter().map(|&n| called(n, "do:nothing"));
        Raw::new(&bytes, with(all.collect()))
    };
    let e = nothing(&["unrar", "7-Zip"]).await.error("f").await;
    assert_eq!(
        e.to_string(),
        "the archive is damaged, or none of the installed programs (unrar, 7-Zip) can unpack it"
    );
    let e = nothing(&["7-Zip"]).await.error("f").await.to_string();
    assert!(
        e.ends_with("(7-Zip) can unpack it. Installing unrar may help"),
        "{e}"
    );
    // One that says the checksum is wrong is believed.
    let unrar = Program {
        bad_checksum: Some(3),
        ..own("do:checksum")
    };
    let raw = Raw::new(&bytes, with(vec![unrar, own("do:toy")])).await;
    let e = raw.error("f").await;
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    assert!(e.to_string().contains("damaged"), "{e}");
    assert_eq!(raw.state.started(), 1);
    // A silent one may do better next time, but not if another found nothing.
    for (before, kind) in [
        (None, ErrorKind::Retryable),
        (Some(own("do:nothing")), ErrorKind::Fatal),
    ] {
        let programs = before.into_iter().chain([own("do:hang-at-once")]);
        let format = RarFormat {
            silence: Duration::from_millis(500),
            ..with(programs.collect())
        };
        let raw = Raw::new(&bytes, format).await;
        let e = VfsError::from_io(raw.error("f").await);
        assert_eq!(e.kind(), kind, "{e}");
    }
    // All of it, checked: what the program thinks of it is no matter.
    let raw = Raw::new(&bytes, with(vec![own("do:complain")])).await;
    assert!(raw.read("f").await.unwrap() == stretch(5, 0, 100_000));
}

#[tokio::test]
async fn without_a_program() {
    let nowhere = Program {
        find: vec!["/nowhere/unrar".into()],
        ..own("do:toy")
    };
    let bytes = rar5(&[toy5("f", PACKED, 5, 100), Block5::file("s", b"stored")]);
    let raw = Raw::new(&bytes, with(vec![nowhere.clone()])).await;
    assert!(raw.why_not("f").await.contains("Install unrar or 7-Zip"));
    assert_eq!(raw.read("s").await.unwrap(), b"stored");
    let raw = Raw::new(&bytes, with(vec![nowhere, own("do:toy")])).await;
    assert_eq!(raw.read("f").await.unwrap(), stretch(5, 0, 100));
}

/// A program that stops in the middle is ended when nobody waits for it.
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_read_ends_the_program() {
    let bytes = rar5(&[toy5("f", PACKED, 1, 1_000_000)]);
    for (what, there) in [("do:hang", 256 << 10), ("do:hang-at-once", 0)] {
        let raw = Raw::new(&bytes, with(vec![own(what)])).await;
        let mut r = raw.open("f").await.unwrap();
        let mut b = vec![0; there];
        r.read_exact(&mut b).await.unwrap();
        assert!(b == stretch(1, 0, there));
        let reading = tokio::spawn(async move { r.read(&mut [0; 10]).await });
        until("started", || raw.state.started() == 1).await;
        reading.abort();
        until("ended", || raw.state.memory() == 0).await;
        assert_eq!(raw.state.waiting(), (0, 0));
    }
}

// ------------------------------------------------------- solid archives

#[tokio::test]
async fn one_program_goes_through_a_solid_archive() {
    let format = no_spills(with(vec![own("do:toy")]));
    let (raw, file) = Raw::local(&toys(6, 600_000), format).await;
    for i in 0..5 {
        let got = raw.read(&format!("f{i}")).await.unwrap();
        assert!(got == stretch(i, 0, 600_000), "{i}");
    }
    assert_eq!(raw.state.started(), 1);
    assert_eq!(raw.state.waiting(), (1, 0), "for the last one");
    assert_eq!(raw.space.bytes_in_use(), 0, "read where it is");
    // Given up in the middle, with what was unpacked for it kept.
    let mut r = raw.open("f5").await.unwrap();
    r.read_exact(&mut [0; 1000]).await.unwrap();
    assert_eq!(raw.state.waiting(), (0, 1));
    drop(r);
    assert_eq!(raw.state.waiting(), (1, 0));
    let mut r = raw.open("f5").await.unwrap();
    r.seek(SeekFrom::Start(599_000)).await.unwrap();
    let mut end = Vec::new();
    r.read_to_end(&mut end).await.unwrap();
    assert!(end == stretch(5, 599_000, 1000));
    // The last one ends with it.
    assert_eq!(raw.state.waiting(), (0, 0));
    assert_eq!(raw.state.memory(), 0);
    // Nothing is left of it once the mount is gone.
    raw.read("f0").await.unwrap();
    assert_eq!(raw.state.waiting(), (1, 0));
    let Raw { state, .. } = raw;
    drop(state);
    drop(file);
}

/// Reads of several members at once never get each other's bytes.
#[tokio::test(flavor = "multi_thread")]
async fn members_read_at_once() {
    let bytes = toys(8, 300_000);
    let raw = Arc::new(Raw::new(&bytes, with(vec![own("do:toy")])).await);
    let mut all = tokio::task::JoinSet::new();
    for reader in 0..3u8 {
        let raw = raw.clone();
        all.spawn(async move {
            for i in 0..8 {
                let i = (i + reader * 2) % 8;
                let got = raw.read(&format!("f{i}")).await.unwrap();
                assert!(got == stretch(i, 0, 300_000), "{reader}: {i}");
            }
        });
    }
    all.join_all().await;
}

/// A copy of a solid archive that is no ordinary file: in memory, or on the
/// disk, once.
#[tokio::test]
async fn a_solid_archive_elsewhere() {
    let large = |name: &str| Block5::file(name, &vec![0; 17 << 20]);
    let small = toys(3, 1000);
    let bytes = solid5(&[
        toy5("a", PACKED, 1, 1000),
        toy5("b", PACKED | SOLID, 2, 1000),
        large("z"),
    ]);
    let raw = Raw::new(&small, with(vec![own("do:toy")])).await;
    raw.read("f1").await.unwrap();
    assert_eq!(raw.space.bytes_in_use(), 0);
    let mut raw = Raw::new(&bytes, with(vec![own("do:toy")])).await;
    for _ in 0..2 {
        for (name, seed) in [("b", 2), ("a", 1)] {
            let got = raw.read(name).await.unwrap();
            assert!(got == stretch(seed, 0, 1000));
        }
        assert_eq!(raw.space.bytes_in_use() >> 20, 17);
    }
    // Once, also for two who come first together.
    raw.state = raw.fmt.mount_state(&raw.src, &raw.index).unwrap();
    assert_eq!(raw.space.bytes_in_use(), 0);
    let (a, b) = tokio::join!(raw.read("a"), raw.read("b"));
    assert!(a.unwrap() == stretch(1, 0, 1000) && b.unwrap() == stretch(2, 0, 1000));
    assert_eq!(raw.space.bytes_in_use() >> 20, 17);
    // Never on the disk what a password protects.
    raw.src.confidential = true;
    let raw = Raw {
        state: raw.fmt.mount_state(&raw.src, &raw.index).unwrap(),
        ..raw
    };
    let e = raw.why_not("a").await;
    assert!(e.contains("18 MiB") && e.contains("password"), "{e}");
}

#[tokio::test]
async fn a_large_member_in_an_encrypted_archive() {
    let bytes = rar5(&[
        Block5::packed("large", PACKED, 1000, &vec![0; 17 << 20]),
        toy5("small", PACKED, 1, 1000),
    ]);
    let mut raw = Raw::new(&bytes, with(vec![own("do:toy")])).await;
    raw.src.confidential = true;
    assert!(raw.why_not("large").await.contains("password"));
    assert_eq!(raw.read("small").await.unwrap(), stretch(1, 0, 1000));
    assert_eq!(raw.space.bytes_in_use(), 0);
}

#[tokio::test]
async fn a_damaged_file_and_those_that_build_on_it() {
    let mut second = toy5("b", PACKED | SOLID, 2, 1000);
    second.data = toy(7, 1000);
    let bytes = solid5(&[
        toy5("a", PACKED, 1, 1000),
        second,
        toy5("c", PACKED | SOLID, 3, 1000),
    ]);
    let raw = Raw::new(&bytes, with(vec![own("do:toy")])).await;
    assert_eq!(raw.read("a").await.unwrap(), stretch(1, 0, 1000));
    let e = raw.error("b").await.to_string();
    assert!(e.starts_with("the member's CRC-32"), "{e}");
    let e = raw.error("c").await;
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    assert!(e.to_string().contains("a file before it"), "{e}");
    assert_eq!((raw.state.waiting(), raw.state.memory()), ((0, 0), 0));
}

/// The archive is not unpacked again for each file behind the damage.
#[tokio::test]
async fn many_files_behind_a_damaged_one() {
    let mut bad = toy5("bad", PACKED | SOLID, 2, 1000);
    bad.data = toy(7, 1000);
    let mut blocks = vec![toy5("big", PACKED, 1, 3_000_000), bad];
    let rest: Vec<_> = (0..20).map(|i| format!("g{i}")).collect();
    blocks.extend(rest.iter().map(|n| toy5(n, PACKED | SOLID, 3, 1000)));
    let bytes = solid5(&blocks);
    // Our own checks are not forgotten.
    let format = |what| RarFormat {
        forget: Duration::ZERO,
        ..with(vec![own(what)])
    };
    let raw = Raw::new(&bytes, format("do:toy")).await;
    for name in rest.iter().chain(&rest) {
        let e = raw.error(name).await;
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("a file before it"), "{e}");
    }
    assert_eq!(raw.state.started(), 1);
    // The damaged one is not told that it is another.
    let e = raw.error("bad").await.to_string();
    assert!(e.starts_with("the member's CRC-32"), "{e}");
    assert_eq!(raw.state.started(), 1);
    // What is before it is there.
    assert!(raw.read("big").await.unwrap() == stretch(1, 0, 3_000_000));
    assert_eq!(raw.state.started(), 2);

    // It stops in the middle of the first, of which the beginning is there.
    let raw = Raw::new(&bytes, no_spills(format("do:short"))).await;
    for _ in 0..2 {
        let mut r = raw.open("big").await.unwrap();
        r.read_exact(&mut vec![0; 2_000_000]).await.unwrap();
        drop(r);
        raw.error("g1").await;
    }
    // Once more, as the run that found it is gone.
    assert_eq!(raw.state.started(), 2);

    // Nothing at all: each program was tried once.
    let raw = Raw::new(&bytes, with(vec![own("do:nothing"), own("do:nothing")])).await;
    for name in ["g3", "big", "g4"] {
        assert!(raw.error(name).await.to_string().contains("none of the"));
    }
    assert_eq!(raw.state.started(), 2);
}

/// What may have been an accident is tried again, after a while.
#[tokio::test]
async fn a_program_that_broke_off_once() {
    for (what, forget) in [
        ("do:bus", FOREVER),
        ("do:bus", Duration::ZERO),
        ("do:nothing", FOREVER),
        ("do:nothing", Duration::ZERO),
    ] {
        let format = RarFormat {
            forget,
            ..with(vec![own(what)])
        };
        let mut raw = Raw::new(&toys(3, 1000), format).await;
        let e = raw.error("f1").await;
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{what}: {e}");
        // The same program, by its name, with nothing in its way.
        raw.fmt.programs = vec![own("do:toy")];
        if forget.is_zero() {
            assert_eq!(raw.read("f2").await.unwrap(), stretch(2, 0, 1000));
        } else {
            raw.error("f2").await;
            assert_eq!(raw.state.started(), 1, "{what}");
        }
    }
}

/// Two accidents are not one mistake, if it went well in between.
#[tokio::test(flavor = "multi_thread")]
async fn accidents_far_apart() {
    const LEN: usize = 1_500_000;
    let alone = rar5(&[toy5("f0", PACKED, 0, LEN)]);
    for (bytes, past, seed) in [(toys(3, LEN), "f2", 2), (alone, "f0", 0)] {
        let raw = Raw::new(&bytes, no_spills(with(vec![own("do:toy")]))).await;
        for _ in 0..3 {
            let mut r = raw.open("f0").await.unwrap();
            r.read_exact(&mut [0; 10]).await.unwrap();
            let (pid, _) = child("do:toy").unwrap();
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
            let e = r.read_to_end(&mut Vec::new()).await.unwrap_err();
            assert_eq!(VfsError::from_io(e).kind(), ErrorKind::Retryable);
            assert!(raw.read(past).await.unwrap() == stretch(seed, 0, LEN));
        }
    }
}

const FOREVER: Duration = Duration::from_secs(100_000);

/// A program that hangs costs its time twice, not six times for each file.
#[tokio::test]
async fn many_files_and_a_program_that_hangs() {
    let format = |forget| RarFormat {
        silence: Duration::from_millis(300),
        forget,
        ..with(vec![own("do:hang-at-once")])
    };
    let kind = async |raw: &Raw, name: &str| VfsError::from_io(raw.error(name).await).kind();
    let (again, enough) = (ErrorKind::Retryable, ErrorKind::Fatal);
    let raw = Raw::new(&toys(9, 1000), format(FOREVER)).await;
    assert_eq!(kind(&raw, "f3").await, again);
    for i in [3, 3, 0, 1, 2, 4, 8] {
        assert_eq!(kind(&raw, &format!("f{i}")).await, enough, "{i}");
    }
    assert_eq!(raw.state.started(), 2);
    let e = raw.error("f3").await.to_string();
    assert!(
        e.contains("more than once") && e.contains("stopped responding"),
        "{e}"
    );
    // After a while it is tried again, once.
    let raw = Raw::new(&toys(9, 1000), format(Duration::ZERO)).await;
    assert_eq!(kind(&raw, "f3").await, again);
    assert_eq!(kind(&raw, "f3").await, enough);
    assert_eq!(kind(&raw, "f4").await, enough);
    assert_eq!(raw.state.started(), 3);
    // In an ordinary archive each is on its own.
    let bytes = rar5(&[toy5("a", PACKED, 1, 1000), toy5("b", PACKED, 2, 1000)]);
    let raw = Raw::new(&bytes, format(FOREVER)).await;
    for name in ["a", "b"] {
        assert_eq!(kind(&raw, name).await, again);
        assert_eq!(kind(&raw, name).await, enough);
        assert_eq!(kind(&raw, name).await, enough);
    }
    assert_eq!(raw.state.started(), 4);
}

/// The process of ours that was started with `what`, and its state.
fn child(what: &str) -> Option<(i32, char)> {
    let me = std::process::id().to_string();
    std::fs::read_dir("/proc").unwrap().flatten().find_map(|e| {
        let read = |name| std::fs::read_to_string(e.path().join(name)).unwrap_or_default();
        let pid = e.file_name().to_str()?.parse().ok()?;
        let stat = read("stat");
        let mut rest = stat.rsplit_once(") ")?.1.split(' ');
        let state = rest.next()?.chars().next()?;
        (rest.next()? == me && read("cmdline").contains(what)).then_some((pid, state))
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_killed_by_somebody_else() {
    // Not the archive's fault.
    let bytes = toys(2, 1000);
    let raw = Arc::new(Raw::new(&bytes, with(vec![own("do:hang-until-killed")])).await);
    for n in 1..3 {
        let own = raw.clone();
        let reading = tokio::spawn(async move { own.error("f1").await });
        until("started", || raw.state.started() == n).await;
        until("it is there", || child("do:hang-until-killed").is_some()).await;
        let (pid, _) = child("do:hang-until-killed").unwrap();
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        let e = reading.await.unwrap();
        assert!(e.to_string().contains("ended from outside"), "{e}");
        // Worth another try, but no more than one.
        let kind = [ErrorKind::Retryable, ErrorKind::Fatal][n as usize - 1];
        assert_eq!(VfsError::from_io(e).kind(), kind);
    }
    assert_eq!(raw.state.memory(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_does_not_exit_ends_with_its_reader() {
    // Less than a pipe holds: once it sleeps, it has closed its output.
    let bytes = rar5(&[toy5("f", PACKED, 1, 10_000)]);
    let raw = Arc::new(Raw::new(&bytes, with(vec![own("do:close-and-hang")])).await);
    let own = raw.clone();
    let reading = tokio::spawn(async move { own.read("f").await });
    let asleep = || child("do:close-and-hang").is_some_and(|(_, state)| state == 'S');
    until("asleep", asleep).await;
    let begun = Instant::now();
    reading.abort();
    until("ended", || raw.state.memory() == 0).await;
    assert!(begun.elapsed() < Duration::from_secs(10));
    assert_eq!(raw.state.waiting(), (0, 0));
}

#[tokio::test]
async fn what_stands_in_the_way_of_a_solid_archive() {
    let mut key = numbers(&[0, 0]);
    key.push(15);
    key.extend([1; 32]);
    for (other, why) in [
        (Block5::file("x", &[0; 16]).record(1, &key), "encrypted"),
        (
            Block5::packed("x", PACKED | 2, 100, b"??"),
            "version of RAR",
        ),
        (
            Block5::packed("x", PACKED | 14 << 10, 100, b"??"),
            "1 GiB of memory",
        ),
    ] {
        let bytes = solid5(&[toy5("f", PACKED, 1, 1000), other]);
        let raw = Raw::new(&bytes, with(vec![own("do:toy")])).await;
        let e = raw.why_not("f").await;
        assert!(e.contains(why) && e.contains("solid"), "{e}");
    }
}

// ----------------------------------------------- places and memory

/// Streams that are only held do not keep others from being read.
#[tokio::test(flavor = "multi_thread")]
async fn one_more_than_may_run() {
    let bytes = rar5(&[toy5("f", PACKED, 1, 2_000_000), toy5("g", PACKED, 2, 10)]);
    let format = RarFormat {
        decoder_memory: 4 << 30,
        ..no_spills(with(vec![own("do:toy")]))
    };
    let raw = Raw::new(&bytes, format).await;
    let mut held = Vec::new();
    for _ in 0..MOST_AT_ONCE {
        let mut r = raw.open("f").await.unwrap();
        r.read_exact(&mut [0; 10]).await.unwrap();
        held.push(r);
    }
    assert_eq!(raw.state.waiting(), (0, MOST_AT_ONCE));
    // It waits until one of them is not safe any more.
    assert_eq!(raw.read("g").await.unwrap(), stretch(2, 0, 10));
    assert_eq!(raw.state.waiting(), (0, MOST_AT_ONCE - 1));
    // The one it was taken from goes on all the same.
    for r in &mut held {
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).await.unwrap();
        assert!(rest == stretch(1, 10, 1_999_990));
    }
    assert_eq!((raw.state.waiting(), raw.state.memory()), ((0, 0), 0));
}

/// Four files are copied at once, and of RAR 4 only two fit into the memory:
/// the others wait, for longer than their patience, while those get on.
#[tokio::test(flavor = "multi_thread")]
async fn those_that_get_on_are_waited_for() {
    let mut packed = Block4::entry(0, 0o100_644, b"f", &[], &toy(1, 60_000), None);
    packed.fields[4..8].copy_from_slice(&60_000u32.to_le_bytes());
    let sum = crc32fast::hash(&stretch(1, 0, 60_000));
    packed.fields[9..13].copy_from_slice(&sum.to_le_bytes());
    packed.fields[18] = 0x33;
    // For memory, and for a place to run.
    for (bytes, memory, readers) in [
        (rar4(&[packed]), 1 << 30, 4),
        (rar5(&[toy5("f", PACKED, 1, 60_000)]), 8 << 30, 6),
    ] {
        let format = RarFormat {
            decoder_memory: memory,
            patience: Duration::from_millis(1500),
            ..no_spills(with(vec![own("do:slow")]))
        };
        let raw = Arc::new(Raw::new(&bytes, format).await);
        let mut all = tokio::task::JoinSet::new();
        for _ in 0..readers {
            let raw = raw.clone();
            all.spawn(async move { raw.read("f").await });
        }
        for got in all.join_all().await {
            assert!(got.unwrap() == stretch(1, 0, 60_000));
        }
        assert_eq!(raw.state.started(), readers);
    }
}

/// Two readers have a program each, all that fit, and want another before
/// they go on.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_waits_for_ever() {
    let bytes = rar5(&[toy5("f", PACKED, 1, 2_000_000), toy5("g", PACKED, 2, 10)]);
    let format = RarFormat {
        decoder_memory: 260 << 20,
        ..no_spills(with(vec![own("do:toy")]))
    };
    let raw = Raw::new(&bytes, format).await;
    let begin = async || {
        let mut r = raw.open("f").await.unwrap();
        r.read_exact(&mut [0; 10]).await.unwrap();
        r
    };
    let go_on = async |mut r: Box<dyn AsyncReadSeek>| {
        assert_eq!(raw.read("g").await.unwrap(), stretch(2, 0, 10));
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).await.unwrap();
        assert!(rest == stretch(1, 10, 1_999_990));
    };
    let (a, b) = (begin().await, begin().await);
    assert_eq!(raw.state.waiting(), (0, 2));
    tokio::join!(go_on(a), go_on(b));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wait_for_those_that_do_not_get_on() {
    let bytes = rar5(&[toy5("f", PACKED, 1, 1_000_000)]);
    let mut format = RarFormat {
        decoder_memory: 8 << 30,
        ..with(vec![own("do:hang-at-once")])
    };
    let raw = Arc::new(Raw::new(&bytes, format.clone()).await);
    let read = |raw: &Arc<Raw>| {
        let raw = raw.clone();
        tokio::spawn(async move { raw.read("f").await })
    };
    let stuck: Vec<_> = (0..MOST_AT_ONCE).map(|_| read(&raw)).collect();
    until("four", || raw.state.started() == MOST_AT_ONCE as u64).await;
    let of_four = raw.state.memory();
    assert!(!duet_archive::a_decoder_waits());
    // Given up while it waits for its turn, it does not wait to the end.
    let fifth = read(&raw);
    until("it waits", || raw.state.queued() == 1).await;
    // Whoever reads on without need can make room for it.
    until("that is known", duet_archive::a_decoder_waits).await;
    // Others can have the memory meanwhile.
    assert_eq!(raw.state.memory(), of_four);
    let begun = Instant::now();
    fifth.abort();
    until("it is gone", || raw.state.queued() == 0).await;
    assert!(!duet_archive::a_decoder_waits());
    assert!(begun.elapsed() < Duration::from_secs(5));
    // Another time it may work.
    format.patience = Duration::from_millis(300);
    let other = Raw::new(&bytes, format).await;
    let e = VfsError::from_io(other.error("f").await);
    assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
    assert_eq!((other.state.started(), other.state.memory()), (0, 0));
    stuck.iter().for_each(tokio::task::JoinHandle::abort);
    until("all are gone", || raw.state.memory() == 0).await;
}

/// A search whose programs all hang, and which wants more of them, takes
/// nothing from a panel: no place, no memory, and not the program that waits
/// for the next file. A panel may end the search's.
#[tokio::test(flavor = "multi_thread")]
async fn a_search_leaves_the_panels_theirs() {
    let panel = Raw::new(&toys(3, 1000), no_spills(with(vec![own("do:toy")]))).await;
    panel.read("f0").await.unwrap();
    assert_eq!(panel.state.waiting(), (1, 0));

    let bytes = rar5(&[toy5("f", PACKED, 1, 1_000_000)]);
    let search = async |what| {
        let remote = MemFs::new();
        remote.put("/t.rar", &bytes);
        let mut src = source(remote.clone(), "/t.rar", "rar");
        src.options.background = true;
        let format = RarFormat {
            patience: Duration::from_millis(300),
            ..no_spills(with(vec![own(what)]))
        };
        Arc::new(Raw::of(src, remote, format).await)
    };
    let hangs = search("do:hang-at-once").await;
    let stuck: Vec<_> = (0..BACKGROUND_AT_ONCE)
        .map(|_| {
            let raw = hangs.clone();
            tokio::spawn(async move { raw.read("f").await })
        })
        .collect();
    let started = BACKGROUND_AT_ONCE as u64;
    until("its share", || hangs.state.started() == started).await;
    let e = VfsError::from_io(hangs.error("f").await);
    assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
    assert_eq!(hangs.state.started(), started);
    // The panel's still waits, and goes on.
    assert_eq!(panel.state.waiting(), (1, 0));
    assert_eq!(panel.read("f1").await.unwrap(), stretch(1, 0, 1000));
    assert_eq!(panel.state.started(), 1);
    // And there is a place for another.
    let other = Raw::new(&bytes, with(vec![own("do:toy")])).await;
    assert_eq!(other.read("f").await.unwrap().len(), 1_000_000);

    // What does not fit into the search's memory is refused at once.
    let large = solid5(&[toy5("a", PACKED | 11 << 10, 1, 1000)]);
    let remote = MemFs::new();
    remote.put("/t.rar", &large);
    let mut src = source(remote.clone(), "/t.rar", "rar");
    src.options.background = true;
    let raw = Raw::of(src, remote, with(vec![own("do:toy")])).await;
    stuck.iter().for_each(tokio::task::JoinHandle::abort);
    until("all are gone", || hangs.state.memory() == 0).await;
    let e = raw.error("a").await;
    assert!(e.to_string().contains("a search through archives"), "{e}");
}

/// With every place taken by programs nobody is waiting for, a panel ends
/// the search's.
#[tokio::test(flavor = "multi_thread")]
async fn a_panel_ends_the_programs_of_a_search_first() {
    let mut all = Vec::new();
    for i in 0..MOST_AT_ONCE {
        let remote = MemFs::new();
        remote.put("/t.rar", &toys(3, 1000));
        let mut src = source(remote.clone(), "/t.rar", "rar");
        src.options.background = i == 1;
        let raw = Raw::of(src, remote, no_spills(with(vec![own("do:toy")]))).await;
        raw.read("f0").await.unwrap();
        all.push(raw);
    }
    let bytes = rar5(&[toy5("f", PACKED, 1, 1000)]);
    let next = Raw::new(&bytes, with(vec![own("do:toy")])).await;
    next.read("f").await.unwrap();
    let waiting: Vec<_> = all.iter().map(|r| r.state.waiting().0).collect();
    assert_eq!(waiting, [1, 0, 1, 1]);
}

#[tokio::test]
async fn memory_is_counted_and_made_room_for() {
    let packing = |power: u64| PACKED | power << 10;
    let bytes = solid5(&[
        // 128 KiB << 10.
        toy5("a", packing(10), 1, 1000),
        toy5("b", packing(0) | SOLID, 2, 1000),
    ]);
    let raw = Raw::new(&bytes, with(vec![own("do:toy")])).await;
    raw.read("a").await.unwrap();
    // The dictionary, the program, and the copy of the archive.
    let own_copy = bytes.len() as u64;
    assert_eq!(raw.state.memory(), (128 << 20) + (128 << 20) + own_copy);

    // Room for one only: the idle one goes when a new one is needed.
    let format = RarFormat {
        decoder_memory: 300 << 20,
        ..no_spills(with(vec![own("do:toy")]))
    };
    let raw = Raw::new(&bytes, format).await;
    for _ in 0..3 {
        assert_eq!(raw.read("a").await.unwrap(), stretch(1, 0, 1000));
        assert_eq!(raw.state.waiting(), (1, 0));
    }
}

#[tokio::test]
async fn an_archive_that_changed_is_not_unpacked() {
    let mut bad = toy5("f2", PACKED | SOLID, 2, 1000);
    bad.data = toy(7, 1000);
    let good = |i| toy5(&format!("f{i}"), PACKED | SOLID, i, 1000);
    let bytes = solid5(&[good(0), good(1), bad, good(3)]);
    let w = World::plain();
    let format = with(vec![own("do:toy")]);
    let provider = ArchiveProvider::new(format, ArchiveLimits::DEFAULT);
    w.table.register_provider(Arc::new(provider)).unwrap();
    let path = w.dir.path().join("t.rar");
    std::fs::write(&path, &bytes).unwrap();
    let local = VPath::local(UnixPathBuf::from_os_lossy(path.as_os_str()).unwrap());
    let root = nested("rar", local);
    let _tab = w.table.mount(root.mount(), "tab").await.unwrap();
    let read = async |name: &str| {
        let mut r = w.vfs.open_read(&root.join(name).unwrap()).await?;
        let mut v = Vec::new();
        r.read_to_end(&mut v)
            .await
            .map_err(|e| Box::new(VfsError::from_io(e)))?;
        Ok::<_, Box<VfsError>>(v)
    };
    assert_eq!(read("f0").await.unwrap(), stretch(0, 0, 1000));
    let e = read("f3").await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Fatal, "{e}");
    // Another file, of the same size.
    let inode = std::fs::metadata(&path).unwrap().ino();
    let other = w.dir.path().join("other");
    std::fs::write(&other, &bytes).unwrap();
    std::fs::rename(&other, &path).unwrap();
    assert_ne!(std::fs::metadata(&path).unwrap().ino(), inode);
    // Which goes before what was known about the damage of the old one.
    for name in ["f1", "f0", "f3"] {
        let e = read(name).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
        assert!(e.to_string().contains("changed"), "{e}");
    }
}

/// The container ends early, though the headers were all there.
#[tokio::test]
async fn a_container_cut_short_meanwhile() {
    let bytes = rar5(&[toy5("f", PACKED, 1, 1_000_000)]);
    let raw = Raw::new(&bytes, with(vec![own("do:toy")])).await;
    raw.remote.put("/t.rar", &bytes[..1000]);
    let e = raw.error("f").await;
    assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof, "{e}");
    assert_eq!((raw.state.started(), raw.state.memory()), (0, 0));
}

// ------------------------------------------------ archives made by RAR

/// `tests/fixtures/rar/test_read_format_<name>.rar`, from libarchive's tests
/// (its `README.md` says more).
fn made_by_rar(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rar")
        .join(format!("test_read_format_{name}.rar"));
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// `test1.bin` to `test4.bin` of `rar5_multiple_files_solid`, as libarchive's
/// `verify_data` makes them.
fn libarchive_data(magic: i64) -> Vec<u8> {
    (1..=1024i64)
        .flat_map(|k| ((k * k - 3 * k + 1 + magic).max(0) as u32).to_le_bytes())
        .collect()
}

fn members_of(bytes: &[u8]) -> Vec<rar::Member> {
    let h = rar::read(
        &mut std::io::Cursor::new(bytes),
        bytes.len() as u64,
        &ArchiveLimits::DEFAULT,
        &|| Ok(()),
        &mut |_| Ok(()),
    );
    h.unwrap_or_else(|e| panic!("{e}")).members
}

/// This program under the name of a real one. What Duet remembers about a
/// run, it remembers by the names of the programs.
fn posing_as(real: &Program, what: &'static str) -> Program {
    Program {
        name: real.name,
        ..own(what)
    }
}

/// [`real`], saying so when there is none.
fn real_ones() -> Vec<Program> {
    let all = real();
    if all.is_empty() {
        eprintln!("SKIPPED: neither unrar nor 7-Zip is installed");
    }
    all
}

/// A solid archive made by RAR is unpacked by one run, from its start: the
/// AC's "without O(n²) extraction".
#[tokio::test]
async fn one_run_through_a_solid_archive_made_by_rar() {
    let bytes = made_by_rar("rar5_multiple_files_solid");
    for program in real_ones() {
        let name = program.name;
        let format = no_spills(with(vec![program.clone()]));
        let (raw, _file) = Raw::local(&bytes, format).await;
        for i in 1..=4 {
            let got = raw.read(&format!("test{i}.bin")).await.unwrap();
            assert!(got == libarchive_data(i), "{name}: test{i}.bin");
        }
        assert_eq!(raw.state.started(), 1, "{name}: one after another");
        assert!(raw.read("test2.bin").await.unwrap() == libarchive_data(2));
        assert_eq!(raw.state.started(), 2, "{name}: back");
        assert_eq!(raw.state.waiting().1, 0, "{name}");
        assert_eq!(raw.space.bytes_in_use(), 0, "{name}: read where it is");
    }
}

/// A program that hangs at the archive is given up after the second try,
/// for every file, and not for ever: after a while the real one unpacks all
/// of it, as it was never damaged.
#[tokio::test]
async fn a_program_that_hangs_at_an_archive_made_by_rar() {
    let bytes = made_by_rar("rar5_multiple_files_solid");
    let kind = async |raw: &Raw, name: &str| VfsError::from_io(raw.error(name).await).kind();
    let (again, enough) = (ErrorKind::Retryable, ErrorKind::Fatal);
    for program in real_ones() {
        let name = program.name;
        let format = |forget| RarFormat {
            // Also for the real one later: a second is plenty for it.
            silence: Duration::from_secs(1),
            forget,
            ..with(vec![posing_as(&program, "do:hang-at-once")])
        };
        let mut raw = Raw::new(&bytes, format(FOREVER)).await;
        assert_eq!(kind(&raw, "test3.bin").await, again, "{name}");
        for file in ["test3.bin", "test1.bin", "test4.bin"] {
            assert_eq!(kind(&raw, file).await, enough, "{name}: {file}");
        }
        assert_eq!(raw.state.started(), 2, "{name}");
        // What is known is known of the program by that name.
        raw.fmt.programs = vec![program.clone()];
        assert_eq!(kind(&raw, "test1.bin").await, enough, "{name}");
        assert_eq!(raw.state.started(), 2, "{name}");

        let mut raw = Raw::new(&bytes, format(Duration::ZERO)).await;
        assert_eq!(kind(&raw, "test3.bin").await, again, "{name}");
        assert_eq!(kind(&raw, "test3.bin").await, enough, "{name}");
        raw.fmt.programs = vec![program.clone()];
        for i in 1..=4 {
            let got = raw.read(&format!("test{i}.bin")).await.unwrap();
            assert!(got == libarchive_data(i), "{name}: test{i}.bin");
        }
        assert_eq!(raw.state.started(), 3, "{name}");
    }
}

/// A program killed from outside is no reason to think the archive damaged:
/// the next read starts the real one at once, and all of it unpacks.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_killed_at_an_archive_made_by_rar() {
    let bytes = made_by_rar("rar5_multiple_files_solid");
    for program in real_ones() {
        let name = program.name;
        let killed = posing_as(&program, "do:hang-until-killed");
        let mut raw = Raw::new(&bytes, with(vec![killed])).await;
        let kill = async {
            until("started", || raw.state.started() == 1).await;
            until("it is there", || child("do:hang-until-killed").is_some()).await;
            let (pid, _) = child("do:hang-until-killed").unwrap();
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        };
        let (e, ()) = tokio::join!(raw.error("test2.bin"), kill);
        assert!(e.to_string().contains("ended from outside"), "{name}: {e}");
        assert_eq!(VfsError::from_io(e).kind(), ErrorKind::Retryable, "{name}");
        raw.fmt.programs = vec![program.clone()];
        for i in [2, 3, 4, 1] {
            let got = raw.read(&format!("test{i}.bin")).await.unwrap();
            assert!(got == libarchive_data(i), "{name}: test{i}.bin");
        }
        assert_eq!(raw.state.started(), 3, "{name}");
    }
}

/// Trouble that may pass (here: no program printed anything) is forgotten
/// after a while, and then the archive unpacks, as it is not damaged.
#[tokio::test]
async fn a_passing_failure_at_an_archive_made_by_rar() {
    let solid = made_by_rar("rar5_multiple_files_solid");
    let one = made_by_rar("rar5_compressed");
    for program in real_ones() {
        let name = program.name;
        for (bytes, file) in [(&solid, "test3.bin"), (&one, "test.bin")] {
            let format = RarFormat {
                forget: Duration::ZERO,
                ..with(vec![posing_as(&program, "do:nothing")])
            };
            let mut raw = Raw::new(bytes, format).await;
            let e = raw.error(file).await;
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{name}: {e}");
            assert!(
                e.to_string().contains("none of the installed"),
                "{name}: {e}"
            );
            raw.fmt.programs = vec![program.clone()];
            // `test.bin` is the first 1200 bytes of the same sequence.
            let want = if file == "test.bin" {
                libarchive_data(0)[..1200].to_vec()
            } else {
                libarchive_data(3)
            };
            assert!(raw.read(file).await.unwrap() == want, "{name}: {file}");
        }
    }
}

/// Damage in the compressed data of a real archive: found, by the program or
/// by Duet's checks; in a solid one the files behind it are not unpacked
/// again for each, and those before it still open.
#[tokio::test]
async fn damage_in_an_archive_made_by_rar() {
    // A byte in the middle of the `i`th member's data.
    let middle = |bytes: &[u8], i: usize| {
        let m = &members_of(bytes)[i];
        (m.data_at + m.packed / 2) as usize
    };
    let mut solid = made_by_rar("rar5_multiple_files_solid");
    let at = middle(&solid, 1);
    solid[at] ^= 0x55;
    let mut one = made_by_rar("rar5_compressed");
    let at = middle(&one, 0);
    one[at] ^= 0x55;
    let invalid = std::io::ErrorKind::InvalidData;
    for program in real_ones() {
        let name = program.name;
        let raw = Raw::new(&solid, no_spills(with(vec![program.clone()]))).await;
        assert!(raw.read("test1.bin").await.unwrap() == libarchive_data(1));
        for file in ["test2.bin", "test3.bin", "test4.bin", "test3.bin"] {
            let e = raw.error(file).await;
            assert_eq!(e.kind(), invalid, "{name}: {file}: {e}");
        }
        assert_eq!(raw.state.started(), 1, "{name}: not again for each");
        assert!(raw.read("test1.bin").await.unwrap() == libarchive_data(1));
        assert_eq!(raw.state.started(), 2, "{name}");

        let raw = Raw::new(&one, with(vec![program.clone()])).await;
        let e = raw.error("test.bin").await;
        assert_eq!(e.kind(), invalid, "{name}: {e}");
    }
}

// --------------------------------------------------------- conformance

/// Stored members, all by way of a program.
#[derive(Clone, Copy, Debug)]
struct ThroughProgram {
    solid: bool,
    v5: bool,
}

#[async_trait]
impl ReadOnlyBackend for ThroughProgram {
    fn features(&self) -> Features {
        Features {
            symlinks: true,
            explicit_dirs: true,
            expected_caps: Caps::RANDOM_READ | Caps::CHEAP_STAT,
        }
    }

    async fn build(&self, tree: &Tree) -> Mounted {
        let dos = |p: &str| p.replace('/', "\\");
        let entries = tree.entries.iter();
        let bytes = if self.v5 {
            let all: Vec<_> = entries
                .map(|e| match e {
                    TreeEntry::File { path, contents } => Block5::file(path, contents),
                    TreeEntry::Dir { path, .. } => Block5::dir(path),
                    TreeEntry::Symlink { path, target } => Block5::link(path, 1, target),
                })
                .collect();
            if self.solid { solid5(&all) } else { rar5(&all) }
        } else {
            let all: Vec<_> = entries
                .map(|e| match e {
                    TreeEntry::File { path, contents } => Block4::file(&dos(path), contents),
                    TreeEntry::Dir { path, .. } => Block4::dir(&dos(path)),
                    TreeEntry::Symlink { path, target } => Block4::link(&dos(path), target),
                })
                .collect();
            if self.solid { solid4(&all) } else { rar4(&all) }
        };
        let w = World::plain();
        let provider = ArchiveProvider::new(stored(own("do:stored")), ArchiveLimits::DEFAULT);
        w.table.register_provider(Arc::new(provider)).unwrap();
        w.remote.put("/t.rar", &bytes);
        let root = nested("rar", vp("sftp://host/t.rar"));
        let fs = w.vfs.clone();
        let keep = keep(w, &root).await;
        Mounted {
            fs,
            root,
            keep: Box::new(keep),
        }
    }
}

macro_rules! conformance {
    ($($m:ident => $solid:expr, $v5:expr;)*) => {$(
        mod $m {
            #[allow(unused_imports)]
            use super::*;
            duet_vfs::read_only_conformance!(ThroughProgram { solid: $solid, v5: $v5 });
        }
    )*};
}

conformance! {
    rar5 => false, true;
    rar5_solid => true, true;
    rar4 => false, false;
    rar4_solid => true, false;
}
