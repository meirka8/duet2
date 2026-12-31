// SPDX-License-Identifier: MIT
//! Packed RAR members, unpacked by a program that is installed.
//!
//! **Which program** ([`programs`]): `unrar`, else 7-Zip, the first that is
//! there; the next one if a program ends without having printed anything
//! (7-Zip without its RAR part). Only what reads a RAR archive as nothing
//! else: a member's data can look like an archive of another kind, and
//! `bsdtar` takes whatever fits best, which cannot be turned off.
//!
//! **What it is given.** Names are never passed on. A member of an ordinary
//! archive is put into one of its own ([`Single`]), so that nothing but it
//! can be printed. In a solid archive members build on those before them, so
//! there the program is given the archive as it is, and prints all of it;
//! Duet knows from the headers what comes in which order, and keeps the
//! program for the next member ([`super::run`]).
//!
//! **Where that is.** The archive of one member is a copy: in memory up to
//! [`IN_MEMORY`], sealed and counted for the budget, else an unlinked file
//! in the mount's scratch space, within its quota; never on the disk if a
//! password protects the archive this one is in. A solid archive is opened
//! where it is if it is an ordinary file, else copied the same way.
//!
//! **What comes out** is checked against the headers Duet has read itself:
//! the length and every checksum, also those of the members passed over.
//!
//! **Cost.** A read goes from where the last one stopped. Going back, or
//! beginning in the middle, takes unpacking from the beginning (of the
//! member; in a solid archive, of the archive). A member read a second time
//! is kept in the mount's spill files.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use duet_types::{ErrorKind, Result, VfsError};
use duet_vfs::mount::{MountSource, ScratchFile};
use rustix::fs::{MemfdFlags, Mode, SealFlags};
use tokio::runtime::Handle;

use super::refused;
use super::run::{self, Failure, Order, Part, Prints, Run, Ticket, Whose};
use super::single::Single;
use crate::sandbox::{self, Arg, LOOK, Limits, RunError, StartError, Tool, Turn};
use crate::solid::budget::{CHARGE_WAIT, MemBudget, abandoned};
use crate::solid::source::{CANCEL_GRAIN, SyncSource, vfs_to_io};
use crate::solid::spill::MemberSpills;
use crate::solid::stream::Unpack;

/// The largest copy kept in memory.
pub(super) const IN_MEMORY: u64 = 16 << 20;

/// Address space a program needs besides the dictionary: itself, its
/// libraries and buffers.
const ALLOWANCE: u64 = 128 << 20;

/// And for RAR 3's text compression (PPMd), which does not say in the header
/// how much memory it takes: at most this. (Unverified on real archives.)
const PPMD: u64 = 256 << 20;

/// See [`RarFormat::forget`](super::RarFormat::forget).
pub(super) const FORGET: Duration = Duration::from_secs(60);

const UNRAR: &str = "unrar";

/// A program that unpacks RAR.
#[derive(Debug, Clone)]
pub struct Program {
    /// For messages.
    pub name: &'static str,
    /// As [`Tool::find`] takes them.
    pub find: Vec<String>,
    /// To print everything there is in the archive: one of RAR 4 or older,
    /// and one of RAR 5.
    pub args: [Vec<Arg>; 2],
    /// It prints the targets of links too, where they are data.
    pub prints_links: bool,
    /// It prints the data of a file again for a copy that only refers to it.
    pub prints_copies: bool,
    /// The exit status by which it says that a checksum is wrong.
    pub bad_checksum: Option<i32>,
}

/// The programs Duet knows, best first.
pub fn programs() -> Vec<Program> {
    let args = |all: &[&'static str]| -> Vec<Arg> {
        let all = all.iter().map(|a| Arg::Text(a));
        all.chain([Arg::Archive]).collect()
    };
    // One thread, as there are no others; no messages; no password asked
    // for; older versions of a file too.
    let unrar = args(&["p", "-mt1", "-inul", "-p-", "-ver", "--"]);
    // Messages apart from the data; one thread. Without the type it looks
    // for any kind of archive anywhere in the file.
    let seven = |kind| args(&["x", kind, "-so", "-bso2", "-mmt=off", "-p-", "--"]);
    vec![
        Program {
            name: UNRAR,
            find: vec!["unrar".into()],
            args: [unrar.clone(), unrar],
            prints_links: false,
            prints_copies: false,
            bad_checksum: Some(3),
        },
        Program {
            name: "7-Zip",
            // Not the `7z` in `$PATH`, which may be a script.
            find: ["/usr/lib/7zip/7z", "/usr/lib/p7zip/7z", "7zz"]
                .map(String::from)
                .to_vec(),
            args: [seven("-trar"), seven("-trar5")],
            prints_links: true,
            prints_copies: true,
            bad_checksum: None,
        },
    ]
}

/// What the reads of one mount share.
pub(super) struct Shared {
    /// The mount's number among the runs.
    id: u64,
    pub(super) budget: Arc<MemBudget>,
    spills: MemberSpills,
    started: AtomicU64,
    /// See [`RarFormat`](super::RarFormat).
    patience: Duration,
    silence: Duration,
    forget: Duration,
    /// The copy of a solid archive on the disk. Locked while it is made, so
    /// that there is only one.
    copy: Mutex<Option<Arc<Copied>>>,
    known: Mutex<Known>,
    /// Reads that wait for a program to be allowed to run.
    queued: AtomicUsize,
}

/// What reads ran into before.
#[derive(Debug, Default)]
struct Known {
    /// Where a solid archive is damaged, as Duet's own checks or `unrar`'s
    /// say: every file behind it would take unpacking all that is before
    /// it, to fail again.
    wrong: Option<Damage>,
    /// The last trouble that may pass, by [`Packed::key`]. It counts for
    /// [`RarFormat::forget`](super::RarFormat::forget) only.
    passing: HashMap<u64, Damage>,
}

/// How a program failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trouble {
    /// It would do so every time.
    Wrong,
    /// It may do better later.
    Passing,
    /// It may do better at once: worth one more try.
    Again,
}

/// The most entries in [`Known::passing`].
const REMEMBERED: usize = 1000;

/// Where an archive cannot be unpacked any further.
#[derive(Debug)]
struct Damage {
    /// The first byte, of which part, that cannot be had.
    from: (usize, u64),
    /// By these: with another installed it is worth a try.
    programs: Vec<&'static str>,
    kind: io::ErrorKind,
    what: String,
    /// How often it was [`Trouble::Again`]; the first time does not count.
    tries: u32,
    when: Instant,
}

impl Damage {
    /// What a reader of `part` is told.
    fn error(&self, part: usize) -> io::Error {
        io::Error::new(
            self.kind,
            if self.from.0 < part {
                format!("a file before it, which it builds on: {}", self.what)
            } else {
                self.what.clone()
            },
        )
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        run::end_all(self.id);
    }
}

/// A mount's running programs, their memory and its spill files.
pub struct RarState(pub(super) Arc<Shared>);

impl Default for RarState {
    fn default() -> Self {
        let none = crate::solid::spill::SpillConfig::OFF;
        let limits = [CHARGE_WAIT, Limits::default().silence, FORGET];
        RarState::new(DECODER_MEMORY, limits, MemberSpills::new(None, none), false)
    }
}

/// What the programs of one mount may take together: more than for formats
/// Duet unpacks itself, as each is counted with all it could take.
pub(super) const DECODER_MEMORY: u64 = 1 << 30;

impl RarState {
    pub(super) fn new(
        memory: u64,
        [patience, silence, forget]: [Duration; 3],
        spills: MemberSpills,
        background: bool,
    ) -> Self {
        let id = run::unique();
        let budget = MemBudget::for_mount(memory, background);
        budget.set_reclaimer(move |which| run::evict(Whose::Mount(id), which));
        RarState(Arc::new(Shared {
            id,
            budget,
            spills,
            started: AtomicU64::new(0),
            patience,
            silence,
            forget,
            copy: Mutex::default(),
            known: Mutex::default(),
            queued: AtomicUsize::new(0),
        }))
    }

    /// Programs started so far.
    pub fn started(&self) -> u64 {
        self.0.started.load(Ordering::Relaxed)
    }

    /// Reads that wait for a program to be allowed to run.
    pub fn queued(&self) -> usize {
        self.0.queued.load(Ordering::Relaxed)
    }

    /// Programs that wait: for the next member, and for the next read of a
    /// stream.
    pub fn waiting(&self) -> (usize, usize) {
        run::count(self.0.id)
    }

    /// Members kept on the disk.
    pub fn spill_files(&self) -> usize {
        self.0.spills.files()
    }

    /// Memory counted for programs now.
    pub fn memory(&self) -> u64 {
        self.0.budget.used()
    }
}

/// A file made for a program.
pub(super) struct Copied {
    file: File,
    /// Of one on the disk: its bytes are reserved while this is there.
    _on_disk: Option<ScratchFile>,
}

/// How a member is to be had.
#[derive(Clone)]
pub(super) enum How {
    /// By itself.
    Alone(Single),
    /// With the rest of the archive: its number there.
    InOrder(usize),
}

/// A packed member.
pub(super) struct Packed {
    pub(super) src: MountSource,
    pub(super) shared: Arc<Shared>,
    pub(super) handle: Handle,
    pub(super) how: How,
    /// What will be printed: the archive, or just the member.
    pub(super) order: Arc<Order>,
    pub(super) part: Part,
    pub(super) programs: Vec<(Program, Tool)>,
}

/// The programs in `known` that are installed and can print what is in
/// `order`. Blocking.
pub(super) fn installed(known: &[Program], order: &Order) -> Result<Vec<(Program, Tool)>> {
    let mut there = Vec::new();
    let mut unfit = None;
    for p in known {
        let names: Vec<&str> = p.find.iter().map(String::as_str).collect();
        match Tool::find(&names) {
            Ok(_) if p.prints_copies && order.vague_copies => unfit = Some(p.name),
            Ok(tool) => there.push((p.clone(), tool)),
            Err(StartError::NoTool) => {}
            Err(e) => return Err(refused(e.to_string())),
        }
    }
    match unfit {
        _ if !there.is_empty() => Ok(there),
        Some(name) => Err(refused(format!(
            "it is in a solid archive with copies of files that have no checksum, which {name} \
             can\u{2019}t unpack reliably. Install unrar"
        ))),
        None => Err(refused(
            "it is compressed, and no program that can unpack it is installed. Install unrar or \
             7-Zip",
        )),
    }
}

/// Whether the archive is an ordinary file in a folder.
pub(super) fn is_local(src: &MountSource) -> bool {
    !src.spilled && src.fs.scheme() == "file"
}

/// Whether a copy of `size` bytes may be made at all.
pub(super) fn may_copy(src: &MountSource, size: u64) -> Result<()> {
    if size > IN_MEMORY && src.confidential {
        return Err(refused(format!(
            "unpacking it takes a copy of {} MiB. As a password protects it, Duet doesn\u{2019}t \
             write that to the disk, and keeps at most {} MiB in memory",
            size.div_ceil(1 << 20),
            IN_MEMORY >> 20
        )));
    }
    Ok(())
}

fn errno(e: rustix::io::Errno) -> io::Error {
    e.into()
}

/// Memory as a file that cannot be run.
fn memory_file() -> io::Result<File> {
    let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
    let made = match rustix::fs::memfd_create("rar", flags | MemfdFlags::NOEXEC_SEAL) {
        // Before Linux 6.3.
        Err(rustix::io::Errno::INVAL) => rustix::fs::memfd_create("rar", flags),
        r => r,
    };
    let fd = made.map_err(errno)?;
    rustix::fs::fchmod(&fd, Mode::RUSR).map_err(errno)?;
    Ok(File::from(fd))
}

fn seal(file: &File) -> io::Result<()> {
    let all = SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE;
    rustix::fs::fcntl_add_seals(file, all).map_err(errno)
}

fn no_program(e: StartError) -> io::Error {
    let kind = match e {
        StartError::Busy => ErrorKind::Retryable,
        StartError::Io(e) => return e,
        StartError::NoSandbox | StartError::NoTool => ErrorKind::Fatal,
    };
    vfs_to_io(Box::new(VfsError::new(kind, e.to_string())))
}

impl Packed {
    fn part_number(&self) -> usize {
        match self.how {
            How::Alone(_) => 0,
            How::InOrder(i) => i,
        }
    }

    /// Whether others can go on with what a run of this leaves.
    fn in_order(&self) -> bool {
        matches!(self.how, How::InOrder(_))
    }

    /// Copies `len` bytes of the container at `at`, between `head` and
    /// `tail`.
    fn copy(
        &self,
        head: &[u8],
        (at, len): (u64, u64),
        tail: &[u8],
        gone: &AtomicBool,
    ) -> io::Result<Copied> {
        let total = len + (head.len() + tail.len()) as u64;
        may_copy(&self.src, total).map_err(vfs_to_io)?;
        let mut from = SyncSource::open(&self.handle, &self.src)?;
        from.seek(SeekFrom::Start(at))?;
        let mut from = head.chain(from.take(len)).chain(tail);
        let moved = || self.shared.budget.moved();
        if total <= IN_MEMORY {
            let mut file = memory_file()?;
            pass_on(&mut from, total, gone, |_, b| {
                moved();
                file.write_all(b)
            })?;
            seal(&file)?;
            return Ok(Copied {
                file,
                _on_disk: None,
            });
        }
        let room = || {
            vfs_to_io(refused(format!(
                "unpacking it takes a copy of {} MiB, and there is no room for that in \
                 Duet\u{2019}s cache folder",
                total.div_ceil(1 << 20)
            )))
        };
        let space = self.src.options.scratch.as_ref().ok_or_else(room)?;
        let copy = space.create_blocking().map_err(vfs_to_io)?;
        if !copy.grow_blocking(total).map_err(vfs_to_io)? {
            return Err(room());
        }
        pass_on(&mut from, total, gone, |at, b| {
            moved();
            copy.write_at(b, at)
        })?;
        Ok(Copied {
            file: copy.open_read()?,
            _on_disk: Some(copy),
        })
    }

    /// The archive itself, if it is an ordinary file in a folder.
    fn in_place(&self) -> io::Result<Option<File>> {
        if !is_local(&self.src) {
            return Ok(None);
        }
        let path = duet_vfs::local::local_path(&self.src.path).map_err(vfs_to_io)?;
        // Not waiting for a writer, should it be a pipe by now.
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)?;
        let (own, path) = (file.metadata()?, &self.src.path);
        let there = self.handle.block_on(self.src.fs.stat(path, true));
        let there = there.map_err(vfs_to_io)?;
        if !own.is_file() || (Some(own.dev()), Some(own.ino())) != (there.dev, there.ino) {
            let shown = crate::format::user_path(&self.src);
            return Err(vfs_to_io(crate::container::changed(&shown)));
        }
        // What is there now is what was indexed.
        drop(SyncSource::open(&self.handle, &self.src)?);
        Ok(Some(file))
    }

    /// Bytes of memory a copy for the program takes.
    fn copy_in_memory(&self) -> u64 {
        let total = match &self.how {
            // The headers are less than a page.
            How::Alone(one) => one.packed + 4096,
            How::InOrder(_) if is_local(&self.src) => 0,
            How::InOrder(_) => self.src.size,
        };
        if total <= IN_MEMORY + 4096 { total } else { 0 }
    }

    /// What the program is to open.
    fn archive(&self, gone: &AtomicBool) -> io::Result<Arc<Copied>> {
        let one = match &self.how {
            How::Alone(one) => one,
            How::InOrder(_) => return self.whole(gone),
        };
        let (head, tail) = one.around();
        let copy = self.copy(&head, (self.part.at, one.packed), &tail, gone)?;
        Ok(Arc::new(copy))
    }

    fn whole(&self, gone: &AtomicBool) -> io::Result<Arc<Copied>> {
        if let Some(file) = self.in_place()? {
            return Ok(Arc::new(Copied {
                file,
                _on_disk: None,
            }));
        }
        let copy = || self.copy(&[], (0, self.src.size), &[], gone).map(Arc::new);
        // One in memory is counted with its program, and ends with it.
        if self.src.size <= IN_MEMORY {
            return copy();
        }
        let mut known = loop {
            match self.shared.copy.try_lock() {
                Ok(k) => break k,
                Err(TryLockError::Poisoned(e)) => break e.into_inner(),
                // Another reader is making it.
                Err(TryLockError::WouldBlock) if gone.load(Ordering::Relaxed) => {
                    return Err(abandoned());
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(LOOK),
            }
        };
        if let Some(copy) = &*known {
            drop(SyncSource::open(&self.handle, &self.src)?);
            return Ok(copy.clone());
        }
        let copy = copy()?;
        *known = Some(copy.clone());
        Ok(copy)
    }

    /// Waits until a program may be started. Those that are not being read
    /// from make room for it, now or as soon as they have not been for long
    /// enough: so nobody waits for himself, or two for each other. For a
    /// background mount only those of background mounts do.
    fn turn(&self, gone: &AtomicBool) -> io::Result<Turn> {
        self.shared.queued.fetch_add(1, Ordering::Relaxed);
        let turn = self.wait_for_turn(gone);
        self.shared.queued.fetch_sub(1, Ordering::Relaxed);
        turn
    }

    fn wait_for_turn(&self, gone: &AtomicBool) -> io::Result<Turn> {
        let background = self.shared.budget.is_background();
        let whose = if background {
            Whose::Background
        } else {
            Whose::Anybody
        };
        let mut seen = MemBudget::moves_of_all();
        let mut until = Instant::now() + self.shared.patience;
        // Looks after an eviction before there is another.
        let mut ending = 0;
        let mut look = Duration::ZERO;
        let mut waiting = None;
        loop {
            if let Some(turn) = Turn::wait(look, background) {
                return Ok(turn);
            }
            waiting.get_or_insert_with(|| self.shared.budget.waits());
            look = LOOK;
            if gone.load(Ordering::Relaxed) {
                return Err(abandoned());
            }
            if ending > 0 {
                ending -= 1;
            } else if run::evict(whose, &|_| true) {
                ending = 10;
            }
            let now = MemBudget::moves_of_all();
            if now != seen {
                (seen, until) = (now, Instant::now() + self.shared.patience);
            }
            if Instant::now() >= until {
                return Err(no_program(StartError::Busy));
            }
        }
    }

    /// Starts `program` from the beginning.
    fn start(&self, (program, tool): &(Program, Tool), gone: &AtomicBool) -> io::Result<Run> {
        let ppmd = if self.order.old { PPMD } else { 0 };
        let memory = self.order.dictionary + ALLOWANCE + ppmd;
        // A copy on the disk can take long, and needs neither of the others.
        let mut archive = None;
        if self.copy_in_memory() == 0 {
            archive = Some(self.archive(gone)?);
        }
        // Then the turn: who waits for one takes no memory from others.
        let turn = self.turn(gone)?;
        let charge = self.shared.budget.charge_patiently(
            memory + self.copy_in_memory(),
            self.shared.patience,
            &|| gone.load(Ordering::Relaxed),
        )?;
        let archive = match archive {
            Some(a) => a,
            None => self.archive(gone)?,
        };
        let total = self.order.total(Prints::of(program));
        let limits = Limits {
            memory,
            // An hour, and a second for each MiB.
            cpu: Limits::default().cpu + Duration::from_secs(total >> 20),
            // No longer for a member further back in a solid archive: what
            // comes before it is printed too, and so breaks the silence.
            silence: self.shared.silence,
        };
        let [old, new] = &program.args;
        let args = if self.order.old { old } else { new };
        let out = sandbox::start_in(turn, tool, args, &archive.file, total, limits)
            .map_err(no_program)?;
        self.shared.started.fetch_add(1, Ordering::Relaxed);
        Ok(Run::new(
            out,
            self.order.clone(),
            program,
            charge,
            // Its room on the disk is taken as long as the program has it.
            archive,
        ))
    }

    fn names(&self) -> Vec<&'static str> {
        self.programs.iter().map(|(p, _)| p.name).collect()
    }

    /// Whose trouble this one's is: the solid archive's, or its own.
    fn key(&self) -> u64 {
        // No member is at 0.
        if self.in_order() { 0 } else { self.part.at }
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        let known = self.shared.known.lock();
        known.unwrap_or_else(PoisonError::into_inner)
    }

    /// The error of a read that ends at `end` of the part, if it is known to
    /// run into trouble.
    fn known_trouble(&self, end: u64) -> Option<io::Error> {
        let part = self.part_number();
        let names = self.names();
        let error = {
            let known = self.known();
            let wrong = known.wrong.as_ref().filter(|_| self.in_order());
            let passing = known
                .passing
                .get(&self.key())
                .filter(|d| d.tries != 1 && d.when.elapsed() < self.shared.forget);
            let mut all = wrong.into_iter().chain(passing);
            all.find(|d| d.from <= (part, end) && d.programs == names)
                .map(|d| d.error(part))?
        };
        Some(self.changed().unwrap_or(error))
    }

    /// Everything up to `end` of the part could be had: what may have been an
    /// accident was one, and the next is not the second at that place.
    fn went_well(&self, end: u64) {
        let (key, here) = (self.key(), (self.part_number(), end));
        let mut known = self.known();
        if known.passing.get(&key).is_some_and(|d| d.from <= here) {
            known.passing.remove(&key);
        }
    }

    /// Why the archive is not to be blamed: it is not the one that was
    /// opened, or cannot be reached.
    fn changed(&self) -> Option<io::Error> {
        SyncSource::open(&self.handle, &self.src).err()
    }

    /// Nothing can be had `from` there on. Remembers it for others, and
    /// returns what to say.
    fn failed(&self, trouble: Trouble, from: (usize, u64), e: io::Error) -> io::Error {
        if let Some(e) = self.changed() {
            return e;
        }
        // One by itself is in nobody's way, unless it takes long to fail.
        if !self.in_order() && trouble != Trouble::Again {
            return e;
        }
        let mut damage = Damage {
            from,
            programs: self.names(),
            kind: e.kind(),
            what: e.to_string(),
            tries: 0,
            when: Instant::now(),
        };
        let key = self.key();
        let mut known = self.known();
        if trouble == Trouble::Again {
            let before = known.passing.get(&key);
            let before = before.filter(|d| d.from.0 == from.0 && d.programs == damage.programs);
            damage.tries = 1 + before.map_or(0, |d| d.tries);
            if damage.tries > 1 {
                // Not another five times a minute, for each file.
                damage.kind = io::ErrorKind::Other;
                damage.what = format!("it failed at the same place more than once: {e}");
            }
        }
        // The first time it is what it is.
        let error = if damage.tries == 1 {
            e
        } else {
            damage.error(self.part_number())
        };
        if trouble == Trouble::Wrong {
            known.wrong = Some(damage);
            return error;
        }
        if known.passing.len() >= REMEMBERED {
            let forget = self.shared.forget;
            known.passing.retain(|_, d| d.when.elapsed() < forget);
            if known.passing.len() >= REMEMBERED {
                known.passing.clear();
            }
        }
        known.passing.insert(key, damage);
        error
    }

    /// The programs that were tried ended without a word.
    fn damaged(&self) -> io::Error {
        let names = self.names();
        let help = if names.contains(&UNRAR) {
            ""
        } else {
            ". Installing unrar may help"
        };
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the archive is damaged, or none of the installed programs ({}) can unpack \
                 it{help}",
                names.join(", ")
            ),
        )
    }

    /// A run that was left where this can go on.
    fn left_over(&self, at: u64) -> io::Result<Option<Run>> {
        if !self.in_order() {
            return Ok(None);
        }
        let run = run::take_free(self.shared.id, self.part_number(), at);
        if run.is_some() {
            // Checks that the archive is still the one it was.
            drop(SyncSource::open(&self.handle, &self.src)?);
        }
        Ok(run)
    }
}

/// Copies `total` bytes of `from` in pieces, each with its offset.
fn pass_on(
    from: &mut impl Read,
    total: u64,
    gone: &AtomicBool,
    mut to: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut buf = vec![0; 4 * CANCEL_GRAIN];
    let mut done = 0;
    while done < total {
        if gone.load(Ordering::Relaxed) {
            return Err(abandoned());
        }
        match from.read(&mut buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                to(done, &buf[..n])?;
                done += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Unpack for Packed {
    type Worker = Ticket;

    fn size(&self) -> u64 {
        self.part.size
    }

    fn handle(&self) -> &Handle {
        &self.handle
    }

    fn spills(&self) -> Option<(&MemberSpills, u64)> {
        (!self.src.confidential).then_some((&self.shared.spills, self.part.at))
    }

    fn read(
        &self,
        worker: &mut Option<Ticket>,
        at: u64,
        len: usize,
        gone: &Arc<AtomicBool>,
    ) -> io::Result<Vec<u8>> {
        let part = self.part_number();
        if let Some(e) = self.known_trouble(at + len as u64) {
            return Err(e);
        }
        // Where nothing at all was printed.
        const START: (usize, u64) = (0, 1);
        // It stopped there, or all of the part is wrong.
        let stopped = |r: &Run| {
            let (part, at) = r.place();
            let size = self.order.parts.get(part).map_or(0, |p| p.size);
            (part, size.min(at + 1))
        };
        let own = worker.take().and_then(Ticket::redeem);
        let own = own.filter(|r| r.can_reach(part, at));
        let mut run = match own {
            Some(run) => Some(run),
            None => self.left_over(at)?,
        };
        let mut left = self.programs.iter();
        // One before ended without having printed anything.
        let mut failed = false;
        loop {
            let mut by = None;
            let mut r = match run.take() {
                Some(r) => r,
                None => {
                    let p = left
                        .next()
                        .ok_or_else(|| self.failed(Trouble::Passing, START, self.damaged()))?;
                    by = Some(&p.0);
                    self.start(p, gone)?
                }
            };
            let result = r.read(part, at, len, gone);
            let keep = |r| run::park(self.shared.id, r, self.in_order());
            match result {
                Ok(data) => {
                    self.went_well(at + len as u64);
                    let ticket = keep(r);
                    // At its end it is the next member's.
                    if at + (len as u64) < self.part.size {
                        *worker = Some(ticket);
                    }
                    return Ok(data);
                }
                Err(Failure::Gone) => {
                    drop(keep(r));
                    return Err(abandoned());
                }
                Err(Failure::Nothing(status)) => {
                    // No other would find it right.
                    if let Some(p) = by
                        && p.bad_checksum.is_some_and(|s| status.code() == Some(s))
                    {
                        let e = io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("the archive is damaged: {} finds a wrong checksum", p.name),
                        );
                        return Err(self.failed(Trouble::Wrong, START, e));
                    }
                    failed = true;
                }
                // Nor is it a matter of trying again, if another found
                // nothing in it either.
                Err(Failure::Failed(e)) if failed && RunError::of(&e) == Some(RunError::Silent) => {
                    return Err(self.failed(Trouble::Passing, START, self.damaged()));
                }
                Err(Failure::Wrong(e)) => {
                    return Err(self.failed(Trouble::Wrong, stopped(&r), e));
                }
                Err(Failure::Failed(e)) => {
                    let trouble = match RunError::of(&e) {
                        Some(RunError::Silent | RunError::Killed) => Trouble::Again,
                        _ if e.kind() == io::ErrorKind::InvalidData => Trouble::Passing,
                        _ => return Err(e),
                    };
                    return Err(self.failed(trouble, stopped(&r), e));
                }
            }
        }
    }

    fn release(&self, worker: Ticket) {
        drop(worker);
    }
}
