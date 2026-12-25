// SPDX-License-Identifier: MIT
//! A program printing members one after another, followed and checked, and
//! where it stays between two reads.
//!
//! A program that is not read from waits: its pipe is full. It goes on
//! holding its memory and one of the few places there are
//! ([`crate::sandbox::MOST_AT_ONCE`], for all archives together). So between
//! reads every [`Run`] is [`park`]ed in one list for all mounts, from which
//! it can be ended when somebody else needs either:
//!
//! - one that a stream still reads with, only after [`HELD`] without a read;
//!   the stream then starts another, from the beginning;
//! - one that is left over from a solid archive (a later member may go on
//!   from there), at any time. After [`IDLE`] it is ended anyway.

use std::io;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::unpack::{Copied, Program};
use crate::sandbox::{LOOK, Output, RunError};
use crate::solid::budget::{Charge, abandoned};
use crate::solid::source::CANCEL_GRAIN;
use crate::sum::{Check, Sums};

/// How long a run is kept for the next member.
const IDLE: Duration = Duration::from_secs(60);

/// How long a stream that is not being read keeps its run for certain.
const HELD: Duration = Duration::from_secs(5);

/// A member's data, as a program prints it.
#[derive(Debug, Clone)]
pub(super) struct Part {
    /// Where its packed data is: which member it is.
    pub(super) at: u64,
    /// Not 0.
    pub(super) size: u64,
    pub(super) sums: Sums,
    pub(super) what: What,
}

/// What a part is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum What {
    File,
    /// The target of a link.
    Link,
    /// Another file once more, which has no data of its own.
    Copy,
}

/// Which of them a program prints besides files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Prints {
    links: bool,
    copies: bool,
}

impl Prints {
    pub(super) fn of(program: &Program) -> Prints {
        Prints {
            links: program.prints_links,
            copies: program.prints_copies,
        }
    }

    fn it(self, part: &Part) -> bool {
        match part.what {
            What::File => true,
            What::Link => self.links,
            What::Copy => self.copies,
        }
    }
}

/// Everything in an archive that has data, in its order.
#[derive(Debug, Default)]
pub(super) struct Order {
    pub(super) parts: Vec<Part>,
    /// It is of RAR 4 or older.
    pub(super) old: bool,
    /// The largest dictionary of any.
    pub(super) dictionary: u64,
    /// There are copies of which nobody could tell whether they were
    /// printed: they have no size or checksum.
    pub(super) vague_copies: bool,
    /// Why no program can be asked for all of it.
    pub(super) trouble: Option<&'static str>,
}

impl Order {
    /// The first part a program prints from `i` on.
    fn next(&self, i: usize, prints: Prints) -> usize {
        let skipped = self.parts[i..].iter().take_while(|p| !prints.it(p));
        i + skipped.count()
    }

    /// How much it prints in all.
    pub(super) fn total(&self, prints: Prints) -> u64 {
        let printed = self.parts.iter().filter(|p| prints.it(p));
        printed.fold(0, |n, p| n.saturating_add(p.size))
    }
}

/// Why a read got nothing.
#[derive(Debug)]
pub(super) enum Failure {
    /// Nobody wants it any more. The run can go on.
    Gone,
    /// The program ended with this status, without having printed anything.
    Nothing(ExitStatus),
    /// What it printed is not what the archive says, by its length or a
    /// checksum. Another time it would be the same.
    Wrong(io::Error),
    Failed(io::Error),
}

pub(super) struct Run {
    out: Output,
    order: Arc<Order>,
    prints: Prints,
    /// The part it is at, and how much of that was read.
    part: usize,
    at: u64,
    check: Check,
    /// The program's name, for messages.
    by: &'static str,
    bad_checksum: Option<i32>,
    charge: Charge,
    _archive: Arc<Copied>,
}

fn invalid(why: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

impl Run {
    pub(super) fn new(
        out: Output,
        order: Arc<Order>,
        program: &Program,
        charge: Charge,
        archive: Arc<Copied>,
    ) -> Run {
        let mut run = Run {
            out,
            part: 0,
            at: 0,
            check: Check::new(Sums::default()),
            order,
            prints: Prints::of(program),
            by: program.name,
            bad_checksum: program.bad_checksum,
            charge,
            _archive: archive,
        };
        run.go_to(0);
        run
    }

    /// To the beginning of the first part from `i` on.
    fn go_to(&mut self, i: usize) {
        self.part = self.order.next(i, self.prints);
        self.at = 0;
        let next = self.order.parts.get(self.part);
        self.check = Check::new(next.map(|p| p.sums.clone()).unwrap_or_default());
    }

    pub(super) fn can_reach(&self, part: usize, at: u64) -> bool {
        (self.part, self.at) <= (part, at)
    }

    /// The part it is at, and how much of that was read.
    pub(super) fn place(&self) -> (usize, u64) {
        (self.part, self.at)
    }

    /// Whether everything was printed.
    pub(super) fn is_over(&self) -> bool {
        self.part == self.order.parts.len()
    }

    /// Reads `len` bytes at `at` of `part`, which it can reach. What comes
    /// before is checked on the way, and has to be right: the program may
    /// be somewhere else than it is thought to be. The last bytes of a part
    /// are given out only once the whole of it is.
    pub(super) fn read(
        &mut self,
        part: usize,
        at: u64,
        len: usize,
        gone: &AtomicBool,
    ) -> Result<Vec<u8>, Failure> {
        let mut scratch = Vec::new();
        while self.part < part {
            let left = self.order.parts[self.part].size - self.at;
            self.skip(left, &mut scratch, gone)?;
            self.finish_part(gone)?;
        }
        if self.part != part {
            let why = format!("{} doesn\u{2019}t give it out", self.by);
            return Err(Failure::Failed(invalid(why)));
        }
        self.skip(at - self.at, &mut scratch, gone)?;
        let mut data = vec![0; len];
        self.fill(&mut data, gone)?;
        if self.at == self.order.parts[part].size {
            self.finish_part(gone)?;
        }
        Ok(data)
    }

    fn skip(
        &mut self,
        mut n: u64,
        scratch: &mut Vec<u8>,
        gone: &AtomicBool,
    ) -> Result<(), Failure> {
        while n > 0 {
            let step = n.min(CANCEL_GRAIN as u64) as usize;
            scratch.resize(step, 0);
            self.fill(scratch, gone)?;
            n -= step as u64;
        }
        Ok(())
    }

    /// If this fails because nobody waits, what was read before is lost to
    /// the reader but counted and checked all the same.
    fn fill(&mut self, buf: &mut [u8], gone: &AtomicBool) -> Result<(), Failure> {
        let mut done = 0;
        while done < buf.len() {
            let n = self.next(&mut buf[done..], gone)?;
            if n == 0 {
                let why = format!("{} gave out less than all of it", self.by);
                return Err(Failure::Wrong(invalid(why)));
            }
            self.check.update(&buf[done..done + n]);
            self.at += n as u64;
            done += n;
        }
        Ok(())
    }

    fn next(&mut self, buf: &mut [u8], gone: &AtomicBool) -> Result<usize, Failure> {
        match self.printed(buf, gone) {
            Ok(Some(n)) => Ok(n),
            Ok(None) => Err(Failure::Gone),
            Err(e) => Err(self.failure(e)),
        }
    }

    /// The next it prints, 0 at the end; `None` if nobody waits any more.
    fn printed(&mut self, buf: &mut [u8], gone: &AtomicBool) -> io::Result<Option<usize>> {
        while !gone.load(Ordering::Relaxed) {
            if self.out.wait(LOOK)? {
                let n = self
                    .out
                    .read_while(buf, &|| !gone.load(Ordering::Relaxed))?;
                // Others may be waiting for this one to be done.
                self.charge.budget().moved();
                return Ok(Some(n));
            }
        }
        Ok(None)
    }

    fn failure(&self, e: io::Error) -> Failure {
        match RunError::of(&e) {
            Some(RunError::TooLittle { got: 0, status }) => Failure::Nothing(status),
            // It was ended, so there is nothing to go on with.
            Some(RunError::Stopped) => Failure::Failed(abandoned()),
            // Not the archive's fault, perhaps; it may be tried again.
            Some(RunError::Silent | RunError::Killed) | None => Failure::Failed(e),
            Some(why) => {
                let e = invalid(format!(
                    "the archive is damaged, or {} can\u{2019}t unpack it: {e}",
                    self.by
                ));
                match why {
                    // It broke off for a reason of its own, such as a drive
                    // that cannot be read just now.
                    RunError::TooLittle { status, .. }
                        if !status.success()
                            && (status.code().is_none() || status.code() != self.bad_checksum) =>
                    {
                        Failure::Failed(e)
                    }
                    _ => Failure::Wrong(e),
                }
            }
        }
    }

    /// The part is at its end: is it what it should be?
    fn finish_part(&mut self, gone: &AtomicBool) -> Result<(), Failure> {
        let next = self.order.next(self.part + 1, self.prints);
        if next == self.order.parts.len() {
            // Nor may there be more. Whether the program is content is not
            // asked: length and checksums decide. (First, so that a reader
            // who goes away meanwhile leaves the checksum as it was.)
            match self.printed(&mut [0], gone) {
                Ok(None) => return Err(Failure::Gone),
                Ok(Some(_)) => {}
                Err(e) if matches!(RunError::of(&e), Some(RunError::Failed(_))) => {}
                Err(e) => return Err(self.failure(e)),
            }
        }
        self.check.finish().map_err(Failure::Wrong)?;
        self.go_to(next);
        Ok(())
    }
}

/// A run between two reads.
struct Parked {
    id: u64,
    /// The mount it works for.
    mount: u64,
    run: Run,
    /// No stream has it.
    free: bool,
    since: Instant,
}

impl Parked {
    fn in_background(&self) -> bool {
        self.run.charge.budget().is_background()
    }
}

#[derive(Default)]
struct Lot {
    runs: Vec<Parked>,
    /// [`sweep`] is at work.
    swept: bool,
}

static PARKED: LazyLock<Mutex<Lot>> = LazyLock::new(Mutex::default);
static NEXT: AtomicU64 = AtomicU64::new(1);

/// A number nothing else here has.
pub(super) fn unique() -> u64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Runs taken out are dropped by the caller, after this lock.
fn parked() -> MutexGuard<'static, Lot> {
    PARKED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A stream's claim to a parked run. Dropping it leaves the run to others.
pub(super) struct Ticket {
    id: u64,
    /// Others can use it: it goes through a solid archive.
    useful: bool,
}

pub(super) fn park(mount: u64, run: Run, useful: bool) -> Ticket {
    let id = unique();
    parked().runs.push(Parked {
        id,
        mount,
        run,
        free: false,
        since: Instant::now(),
    });
    Ticket { id, useful }
}

impl Ticket {
    /// The run, if it was not ended meanwhile.
    pub(super) fn redeem(self) -> Option<Run> {
        let mut all = parked();
        let i = all.runs.iter().position(|p| p.id == self.id)?;
        let run = all.runs.swap_remove(i).run;
        // `self` drops after the lock, and finds nothing.
        drop(all);
        Some(run)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut all = parked();
        let Some(i) = all.runs.iter().position(|p| p.id == self.id) else {
            return;
        };
        if !self.useful || all.runs[i].run.is_over() {
            let ended = all.runs.swap_remove(i);
            drop(all);
            drop(ended);
            return;
        }
        all.runs[i].free = true;
        all.runs[i].since = Instant::now();
        if !all.swept {
            let thread = std::thread::Builder::new().name("unpackers-idle".into());
            // Without it they stay until somebody needs their room.
            all.swept = thread.spawn(|| sweep(IDLE)).is_ok();
        }
    }
}

/// Ends the free ones that have been so for `long`, until there are none.
fn sweep(long: Duration) {
    loop {
        let mut all = parked();
        let ended: Vec<Parked> = all
            .runs
            .extract_if(.., |p| p.free && p.since.elapsed() >= long)
            .collect();
        let next = all.runs.iter().filter(|p| p.free).map(|p| p.since).min();
        all.swept = next.is_some();
        drop(all);
        drop(ended);
        match next {
            Some(since) => std::thread::sleep(long.saturating_sub(since.elapsed())),
            None => return,
        }
    }
}

/// One of a background mount if there is any.
fn oldest(all: &[Parked], which: impl Fn(&Parked) -> bool) -> Option<usize> {
    let picked = all.iter().enumerate().filter(|(_, p)| which(p));
    picked
        .min_by_key(|(_, p)| (!p.in_background(), p.since))
        .map(|(i, _)| i)
}

/// The free run of `mount` that is nearest before `at` of `part`.
pub(super) fn take_free(mount: u64, part: usize, at: u64) -> Option<Run> {
    let all = &mut parked().runs;
    let best = (0..all.len())
        .filter(|&i| {
            let p = &all[i];
            p.free && p.mount == mount && p.run.can_reach(part, at)
        })
        .max_by_key(|&i| (all[i].run.part, all[i].run.at));
    best.map(|i| all.swap_remove(i).run)
}

/// Whose runs may be ended.
#[derive(Debug, Clone, Copy)]
pub(super) enum Whose {
    /// Those of background mounts first.
    Anybody,
    /// Any background mount's.
    Background,
    Mount(u64),
}

impl Whose {
    fn has(self, p: &Parked) -> bool {
        match self {
            Whose::Anybody => true,
            Whose::Background => p.in_background(),
            Whose::Mount(m) => m == p.mount,
        }
    }
}

/// Ends a run nobody reads from: one of `whose`, with a charge that `which`
/// picks. `false` if there is none.
pub(super) fn evict(whose: Whose, which: &dyn Fn(u64) -> bool) -> bool {
    let ended = {
        let all = &mut parked().runs;
        let fits = |p: &Parked| {
            whose.has(p) && which(p.run.charge.bytes()) && (p.free || p.since.elapsed() >= HELD)
        };
        let i = oldest(all, |p| p.free && fits(p)).or_else(|| oldest(all, fits));
        i.map(|i| all.swap_remove(i))
    };
    ended.is_some()
}

/// Ends all of `mount`'s, which is gone.
pub(super) fn end_all(mount: u64) {
    let mine = |p: &mut Parked| p.mount == mount;
    let ended: Vec<Parked> = parked().runs.extract_if(.., mine).collect();
    drop(ended);
}

/// How many of `mount`'s are free, and how many a stream has.
pub(super) fn count(mount: u64) -> (usize, usize) {
    let all = parked();
    let own = all.runs.iter().filter(|p| p.mount == mount);
    let free = own.clone().filter(|p| p.free).count();
    (free, own.count() - free)
}
