// SPDX-License-Identifier: MIT
//! Packed RAR members, unpacked by a program that is installed.
//!
//! **Which program** ([`programs`]): `unrar`, else 7-Zip, else `bsdtar`, the
//! first that is there; the next one if a program ends without having
//! printed anything (7-Zip without its RAR part, a libarchive that is too
//! old).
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

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use duet_types::{ErrorKind, Result, VfsError};
use duet_vfs::mount::{MountSource, ScratchFile};
use rustix::fs::{MemfdFlags, Mode, SealFlags};
use tokio::runtime::Handle;

use super::refused;
use super::run::{self, Failure, LOOK, Order, Part, Run, Ticket};
use super::single::Single;
use crate::sandbox::{self, Arg, Limits, RunError, StartError, Tool, Turn};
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

const UNRAR: &str = "unrar";

/// A program that unpacks RAR.
#[derive(Debug, Clone)]
pub struct Program {
    /// For messages.
    pub name: &'static str,
    /// As [`Tool::find`] takes them.
    pub find: Vec<String>,
    /// To print everything there is in the archive.
    pub args: Vec<Arg>,
    /// It prints the targets of links too, where they are data.
    pub prints_links: bool,
    /// The exit status by which it says that a checksum is wrong.
    pub bad_checksum: Option<i32>,
    /// It gets through an archive that has more in it than files with data.
    pub any_archive: bool,
}

/// The programs Duet knows, best first.
pub fn programs() -> Vec<Program> {
    let program = |name, find: &[&str], args: &[&'static str]| Program {
        name,
        find: find.iter().map(|&f| f.into()).collect(),
        args: args
            .iter()
            .map(|a| Arg::Text(a))
            .chain([Arg::Archive])
            .collect(),
        prints_links: false,
        bad_checksum: None,
        any_archive: true,
    };
    vec![
        // One thread, as there are no others; no messages; no password
        // asked for; older versions of a file too.
        Program {
            bad_checksum: Some(3),
            ..program(
                UNRAR,
                &["unrar"],
                &["p", "-mt1", "-inul", "-p-", "-ver", "--"],
            )
        },
        Program {
            prints_links: true,
            // Not the `7z` in `$PATH`, which may be a script.
            ..program(
                "7-Zip",
                &["/usr/lib/7zip/7z", "/usr/lib/p7zip/7z", "7zz"],
                // Messages apart from the data; one thread.
                &["x", "-so", "-bso2", "-mmt=off", "-p-", "--"],
            )
        },
        Program {
            // libarchive 3.8 prints zeros without end for an empty file,
            // and 3.7 and 3.8 stop at the first folder or link.
            any_archive: false,
            ..program("bsdtar", &["bsdtar"], &["-xOf"])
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
    /// The copy of a solid archive on the disk. Locked while it is made, so
    /// that there is only one.
    copy: Mutex<Option<Arc<Copied>>>,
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
        let limits = (CHARGE_WAIT, Limits::default().silence);
        RarState::new(DECODER_MEMORY, limits, MemberSpills::new(None, none))
    }
}

/// What the programs of one mount may take together: more than for formats
/// Duet unpacks itself, as each is counted with all it could take.
pub(super) const DECODER_MEMORY: u64 = 1 << 30;

impl RarState {
    pub(super) fn new(
        memory: u64,
        (patience, silence): (Duration, Duration),
        spills: MemberSpills,
    ) -> Self {
        let id = run::unique();
        let budget = MemBudget::new(memory);
        budget.set_reclaimer(move |which| run::evict(Some(id), which));
        RarState(Arc::new(Shared {
            id,
            budget,
            spills,
            started: AtomicU64::new(0),
            patience,
            silence,
            copy: Mutex::default(),
        }))
    }

    /// Programs started so far.
    pub fn started(&self) -> u64 {
        self.0.started.load(Ordering::Relaxed)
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
            Ok(_) if !p.any_archive && !order.only_files => unfit = Some(p.name),
            Ok(tool) => there.push((p.clone(), tool)),
            Err(StartError::NoTool) => {}
            Err(e) => return Err(refused(e.to_string())),
        }
    }
    match unfit {
        _ if !there.is_empty() => Ok(there),
        Some(name) => Err(refused(format!(
            "it is in a solid archive with folders, links or empty files, which {name} can\u{2019}t \
             unpack reliably. Install unrar or 7-Zip"
        ))),
        None => Err(refused(
            "it is compressed, and no program that can unpack it is installed. Install unrar, \
             7-Zip or bsdtar",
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
    /// enough: so nobody waits for himself, or two for each other.
    fn turn(&self, gone: &AtomicBool) -> io::Result<Turn> {
        let budget = &self.shared.budget;
        let mut seen = budget.moves();
        let mut until = Instant::now() + self.shared.patience;
        // Looks after an eviction before there is another.
        let mut ending = 0;
        let mut look = Duration::ZERO;
        loop {
            if let Some(turn) = Turn::wait(look) {
                return Ok(turn);
            }
            look = LOOK;
            if gone.load(Ordering::Relaxed) {
                return Err(abandoned());
            }
            if ending > 0 {
                ending -= 1;
            } else if run::evict(None, &|_| true) {
                ending = 10;
            }
            let now = budget.moves();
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
        let charge = self.shared.budget.charge_patiently(
            memory + self.copy_in_memory(),
            self.shared.patience,
            &|| gone.load(Ordering::Relaxed),
        )?;
        let archive = self.archive(gone)?;
        let turn = self.turn(gone)?;
        let total = self.order.total(program.prints_links);
        let limits = Limits {
            memory,
            // An hour, and a second for each MiB.
            cpu: Limits::default().cpu + Duration::from_secs(total >> 20),
            // No longer for a member further back in a solid archive: what
            // comes before it is printed too, and so breaks the silence.
            silence: self.shared.silence,
        };
        let out = sandbox::start_in(turn, tool, &program.args, &archive.file, total, limits)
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

    /// The programs that were tried ended without a word.
    fn damaged(&self) -> io::Error {
        let names: Vec<&str> = self.programs.iter().map(|(p, _)| p.name).collect();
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
                    let p = left.next().ok_or_else(|| self.damaged())?;
                    by = Some(&p.0);
                    self.start(p, gone)?
                }
            };
            let result = r.read(part, at, len, gone);
            let keep = |r| run::park(self.shared.id, r, self.in_order());
            match result {
                Ok(data) => {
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
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("the archive is damaged: {} finds a wrong checksum", p.name),
                        ));
                    }
                    failed = true;
                }
                // Nor is it a matter of trying again, if another found
                // nothing in it either.
                Err(Failure::Failed(e)) if failed && RunError::of(&e) == Some(RunError::Silent) => {
                    return Err(self.damaged());
                }
                Err(Failure::Failed(e)) => return Err(e),
            }
        }
    }

    fn release(&self, worker: Ticket) {
        drop(worker);
    }
}
