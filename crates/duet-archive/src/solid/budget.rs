// SPDX-License-Identifier: MIT
//! The memory archives may hold: a budget per mount for its decoders, and
//! one for the whole program, for all mounts' decoders and indexes.
//!
//! The program's budget ([`Process`]) has two lanes, so that a large
//! archive never takes what an ordinary one needs: a charge over
//! [`Process::large_from`] competes only with others of that size, and
//! whatever those hold, the lane for small charges stays free. One mount
//! alone cannot fill that one either: its own budget is smaller
//! ([`MOUNT_DECODER_MEMORY`]). What is held in all, at most:
//!
//! | | small | large |
//! |---|---|---|
//! | decoders | 768 MiB | 1152 MiB, or one larger charge |
//! | indexes | 192 MiB | 832 MiB, or one larger charge |
//!
//! Indexes have lanes of their own since they stay for as long as their
//! mount: in the decoders' they would starve every read. One of up to
//! [`SMALL_LIST`] is always let in, full or not (and counted): an ordinary
//! archive opens whatever the others hold.
//!
//! Mounts of a background table (`MountOptions::background`: a search
//! through archives) take nothing of either. They have [`BACKGROUND`] and
//! [`BACKGROUND_LISTS`] on top of the table above, and what needs more than
//! that is refused at once, larger ones included.

use std::io;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

/// Decoder memory one mount's member reads may hold at once (dictionaries,
/// windows) by default: 512 MiB (`TarFormat::decoder_memory`).
pub const MOUNT_DECODER_MEMORY: u64 = 512 << 20;

/// How long a decoder waits for memory before its read fails.
pub const CHARGE_WAIT: Duration = Duration::from_secs(10);

/// There is no memory left for this now. Kept recognisable, so that it is
/// not taken for damage.
#[derive(Debug, Clone)]
pub struct NoMemory(pub(crate) String);

impl std::fmt::Display for NoMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoMemory {}

impl NoMemory {
    /// Whether `e` says so, also through the layers of a nested archive.
    pub fn is(e: &io::Error) -> bool {
        e.kind() == io::ErrorKind::OutOfMemory
    }

    fn io(self) -> io::Error {
        io::Error::new(io::ErrorKind::OutOfMemory, self)
    }
}

type Check = Box<dyn Fn() -> bool + Send + Sync>;

/// Ends one idle decoder among those whose charge the argument picks;
/// `false` if there is none.
type Reclaim = Box<dyn Fn(&dyn Fn(u64) -> bool) -> bool + Send + Sync>;

#[derive(Debug, Default)]
struct GateState {
    used: u64,
    peak: u64,
}

/// A limited number of bytes. One charge larger than the limit is let in
/// when nothing else is.
struct Gate {
    limit: u64,
    /// Not even then.
    strict: bool,
    state: Mutex<GateState>,
    cv: Condvar,
}

impl Gate {
    fn new(limit: u64) -> Self {
        Gate {
            limit,
            strict: false,
            state: Mutex::default(),
            cv: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a holder of `held` bytes may have `more`.
    fn fits(&self, st: &GateState, held: u64, more: u64) -> bool {
        (st.used <= held && !self.strict) || st.used.saturating_add(more) <= self.limit
    }

    fn never_fits(&self, n: u64) -> bool {
        self.strict && n > self.limit
    }

    fn add(st: &mut GateState, n: u64) {
        st.used += n;
        st.peak = st.peak.max(st.used);
    }

    /// For the message that there is no room for `n`: what others use, if
    /// that is why.
    fn in_use(&self, n: u64, used: u64) -> String {
        if self.never_fits(n) {
            return String::new();
        }
        format!(", {} of which are in use", used.div_ceil(1 << 20))
    }

    /// `more` bytes for a holder of `held`, if they are there.
    fn try_grow(&self, held: u64, more: u64) -> bool {
        let mut st = self.state();
        let ok = self.fits(&st, held, more);
        if ok {
            Self::add(&mut st, more);
        }
        ok
    }

    /// Waits a moment, unless `n` bytes fit.
    fn pause(&self, n: u64) {
        let st = self.state();
        if !self.fits(&st, 0, n) {
            let _ = self.cv.wait_timeout(st, Duration::from_millis(50));
        }
    }

    fn leave(&self, n: u64) {
        let mut st = self.state();
        st.used = st.used.saturating_sub(n);
        drop(st);
        self.cv.notify_all();
    }
}

/// The memory of all archives together: see the module.
pub struct Process {
    small: Gate,
    large: Gate,
    large_from: u64,
    /// A charge up to this is let in even if its lane is full.
    always: u64,
    /// Goes up whenever something happens that a waiting charge may hope
    /// for: see [`MemBudget::charge_patiently`].
    moves: AtomicU64,
    /// How many charges wait for room, here or in their mount's budget, and how
    /// many wait for something else ([`MemBudget::waits`]).
    waiting: AtomicUsize,
    /// The mounts' budgets, whose idle decoders can be ended.
    mounts: Mutex<Vec<Weak<MemBudget>>>,
}

/// Goes up with that of every [`Process`].
static MOVES: AtomicU64 = AtomicU64::new(0);

static DECODERS: LazyLock<Arc<Process>> =
    LazyLock::new(|| Arc::new(Process::new(768 << 20, 1152 << 20, 288 << 20, 0)));

/// A list of files that always finds room: some 30,000 of them.
const SMALL_LIST: u64 = 8 << 20;

static INDEXES: LazyLock<Arc<Process>> =
    LazyLock::new(|| Arc::new(Process::new(192 << 20, 832 << 20, 64 << 20, SMALL_LIST)));

/// Decoder memory for all background mounts together: what counts as an
/// ordinary archive, so one compressed with `7z -mx=9` or `xz -9e` is read.
pub const BACKGROUND: u64 = 288 << 20;

/// And for their lists of files: some 900,000 of them.
pub const BACKGROUND_LISTS: u64 = 256 << 20;

static BACKGROUND_DECODERS: LazyLock<Arc<Process>> =
    LazyLock::new(|| Arc::new(Process::background(BACKGROUND)));

static BACKGROUND_INDEXES: LazyLock<Arc<Process>> =
    LazyLock::new(|| Arc::new(Process::background(BACKGROUND_LISTS)));

impl Process {
    /// One lane, and nothing gets by its limit.
    fn background(limit: u64) -> Self {
        let mut process = Self::new(limit, 0, u64::MAX, 0);
        process.small.strict = true;
        process
    }

    fn new(small: u64, large: u64, large_from: u64, always: u64) -> Self {
        Process {
            small: Gate::new(small),
            large: Gate::new(large),
            large_from,
            always,
            moves: AtomicU64::new(0),
            waiting: AtomicUsize::new(0),
            mounts: Mutex::default(),
        }
    }

    fn lane(&self, n: u64) -> &Gate {
        if n > self.large_from {
            &self.large
        } else {
            &self.small
        }
    }

    fn mounts(&self) -> MutexGuard<'_, Vec<Weak<MemBudget>>> {
        let mut m = self.mounts.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|w| w.strong_count() > 0);
        m
    }

    /// Ends one idle decoder of `lane`, one of `own`'s if it has any: the
    /// other lane's would make no room there.
    fn reclaim(&self, lane: &Gate, own: &MemBudget) -> bool {
        let there = |n: u64| n > 0 && std::ptr::eq(self.lane(n), lane);
        // Outside the lock: ending one waits for its thread.
        let mounts: Vec<Arc<MemBudget>> = self.mounts().iter().filter_map(Weak::upgrade).collect();
        own.reclaim(&there) || mounts.iter().any(|m| m.reclaim(&there))
    }
}

/// Whether a decoder waits for memory that others hold, or for one of the few
/// programs that unpack RAR archives, in any mount but a background one.
pub fn a_decoder_waits() -> bool {
    DECODERS.waiting.load(Ordering::Relaxed) > 0
}

/// Counted in [`Process::waiting`] until it is dropped.
pub struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Waiting(count)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Which of a charge's two limits has no room, and what is in use there.
enum Full {
    Mount(u64),
    Program(u64),
}

/// A byte budget decoders charge their dictionary or window to *before*
/// allocating it, and through it the program's ([`Process`]): both at once
/// or neither, so that nobody holds a share of the one while waiting for the
/// other. A charge that does not fit first has idle decoders evicted (the
/// reclaimer; where the program's lane is full, those of any mount that are
/// in it, its own first), then waits until others are released. A decoder
/// never waits while holding a charge (it releases the previous block's or
/// frame's first), idle decoders are reclaimable,
/// and a charge larger than the whole budget runs once nothing else is
/// charged. Streams kept open mid-read hold their decoder's charge, though:
/// a reader that keeps many open and waits on yet another could wait on
/// itself, so a charge gives up after [`CHARGE_WAIT`] with a [`NoMemory`]
/// error (`ErrorKind::Memory`) rather than hang.
pub struct MemBudget {
    gate: Gate,
    /// Like the program's, for this mount alone.
    moves: AtomicU64,
    process: Arc<Process>,
    reclaim: OnceLock<Reclaim>,
    cancelled: OnceLock<Check>,
}

impl std::fmt::Debug for MemBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemBudget")
            .field("limit", &self.limit())
            .field("used", &self.used())
            .finish()
    }
}

impl MemBudget {
    /// A mount's budget of `limit` bytes within the program's; `background`
    /// as in the mount's `MountOptions`.
    pub fn for_mount(limit: u64, background: bool) -> Arc<Self> {
        let process = match background {
            true => &BACKGROUND_DECODERS,
            false => &DECODERS,
        };
        Self::within(limit, LazyLock::force(process).clone())
    }

    /// Only for tests: a format says whom its mount is for.
    #[cfg(test)]
    pub fn new(limit: u64) -> Arc<Self> {
        Self::for_mount(limit, false)
    }

    fn within(limit: u64, process: Arc<Process>) -> Arc<Self> {
        let budget = Arc::new(MemBudget {
            gate: Gate::new(limit),
            moves: AtomicU64::new(0),
            process,
            reclaim: OnceLock::new(),
            cancelled: OnceLock::new(),
        });
        budget.process.mounts().push(Arc::downgrade(&budget));
        budget
    }

    #[cfg(any(test, feature = "rar"))]
    pub fn is_background(&self) -> bool {
        Arc::ptr_eq(&self.process, LazyLock::force(&BACKGROUND_DECODERS))
    }

    /// What frees charged memory not in use: it ends one idle decoder among
    /// those whose charge its argument picks; `false` when there is none.
    /// Set once.
    pub fn set_reclaimer(&self, f: impl Fn(&dyn Fn(u64) -> bool) -> bool + Send + Sync + 'static) {
        let _ = self.reclaim.set(Box::new(f));
    }

    /// Ends every wait once `f` says so: for a budget that serves a single
    /// open. Set once.
    pub fn set_cancelled(&self, f: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.cancelled.set(Box::new(f));
    }

    fn reclaim(&self, which: &dyn Fn(u64) -> bool) -> bool {
        self.reclaim.get().is_some_and(|f| f(which))
    }

    /// Takes `n` bytes of the mount's and of the program's budget, or none.
    fn take(&self, n: u64) -> Result<(), Full> {
        // Always in this order, and nobody else holds two.
        let mut mount = self.gate.state();
        if !self.gate.fits(&mount, 0, n) {
            return Err(Full::Mount(mount.used));
        }
        let lane = self.process.lane(n);
        let mut program = lane.state();
        if !lane.fits(&program, 0, n) {
            return Err(Full::Program(program.used));
        }
        Gate::add(&mut mount, n);
        Gate::add(&mut program, n);
        Ok(())
    }

    /// Charges `n` bytes, waiting (blocking) while they do not fit. Fails
    /// if `cancelled` says so while waiting. Blocking.
    pub fn charge(
        self: &Arc<Self>,
        n: u64,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> io::Result<Charge> {
        self.charge_until(n, Instant::now() + CHARGE_WAIT, cancelled)
    }

    /// [`Self::charge`] that gives up only once nothing has moved for
    /// `patience` where there is no room: no charge given back, and no
    /// [`Self::moved`]. For charges so large that few fit, whose holders
    /// say that they get on.
    pub fn charge_patiently(
        self: &Arc<Self>,
        n: u64,
        patience: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<Charge> {
        let until = Instant::now() + patience;
        self.charge_with(n, until, Some(patience), Some(cancelled))
    }

    /// Somebody waits for something else than memory that others have, until
    /// this is dropped.
    #[cfg(feature = "rar")]
    pub fn waits(&self) -> Waiting<'_> {
        Waiting::new(&self.process.waiting)
    }

    /// Somebody who holds a charge got on.
    pub fn moved(&self) {
        self.moves.fetch_add(1, Ordering::Relaxed);
        self.process.moves.fetch_add(1, Ordering::Relaxed);
        MOVES.fetch_add(1, Ordering::Relaxed);
    }

    /// Changes when anybody got on, in a background mount or another: for
    /// what they share.
    #[cfg(feature = "rar")]
    pub fn moves_of_all() -> u64 {
        MOVES.load(Ordering::Relaxed)
    }

    fn charge_until(
        self: &Arc<Self>,
        n: u64,
        until: Instant,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> io::Result<Charge> {
        self.charge_with(n, until, None, cancelled)
    }

    /// `patience`: that much longer whenever something moves.
    fn charge_with(
        self: &Arc<Self>,
        n: u64,
        mut until: Instant,
        patience: Option<Duration>,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> io::Result<Charge> {
        let mut seen = None;
        let mut waiting = None;
        let cancelled =
            || cancelled.is_some_and(|c| c()) || self.cancelled.get().is_some_and(|c| c());
        let lane = self.process.lane(n);
        if lane.never_fits(n) {
            // Neither waiting nor ending an idle decoder makes room for it.
            return Err(self.failure(n, &Full::Program(lane.state().used)).io());
        }
        while let Err(full) = self.take(n) {
            if cancelled() {
                return Err(abandoned());
            }
            // No lock is held: the charge of a decoder that is ended is
            // given back as it drops.
            let freed = match full {
                Full::Mount(_) => self.reclaim(&|n| n > 0),
                Full::Program(_) => self.process.reclaim(lane, self),
            };
            if freed {
                continue;
            }
            if let Some(patience) = patience {
                let now = match full {
                    Full::Mount(_) => (true, self.moves.load(Ordering::Relaxed)),
                    Full::Program(_) => (false, self.process.moves.load(Ordering::Relaxed)),
                };
                if seen != Some(now) {
                    (seen, until) = (Some(now), Instant::now() + patience);
                }
            }
            if Instant::now() >= until {
                return Err(self.failure(n, &full).io());
            }
            waiting.get_or_insert_with(|| Waiting::new(&self.process.waiting));
            match full {
                Full::Mount(_) => self.gate.pause(n),
                Full::Program(_) => lane.pause(n),
            }
        }
        Ok(Charge {
            budget: self.clone(),
            n,
        })
    }

    fn failure(&self, n: u64, full: &Full) -> NoMemory {
        NoMemory(match full {
            Full::Mount(used) => format!(
                "other files being read from this archive are using {} of the {} MiB of memory \
                 Duet allows for one archive. Try again when they are done",
                used >> 20,
                self.limit() >> 20
            ),
            Full::Program(used) if self.process.lane(n).strict => format!(
                "unpacking this takes {} MiB of memory, and a search through archives may use \
                 {} MiB{}",
                n.div_ceil(1 << 20),
                self.process.lane(n).limit >> 20,
                self.process.lane(n).in_use(n, *used)
            ),
            Full::Program(used) => format!(
                "unpacking this takes {} MiB of memory, and the open archives together are \
                 using {} of the {} MiB Duet allows for that. Close another archive, or wait \
                 until it is done, and try again",
                n >> 20,
                used >> 20,
                self.process.lane(n).limit >> 20
            ),
        })
    }

    /// Bytes charged right now.
    pub fn used(&self) -> u64 {
        self.gate.state().used
    }

    /// The most ever charged at once.
    pub fn peak(&self) -> u64 {
        self.gate.state().peak
    }

    pub fn limit(&self) -> u64 {
        self.gate.limit
    }
}

/// Memory charged to a [`MemBudget`], given back on drop.
#[derive(Debug)]
pub struct Charge {
    budget: Arc<MemBudget>,
    n: u64,
}

impl Charge {
    pub fn bytes(&self) -> u64 {
        self.n
    }

    pub fn budget(&self) -> &MemBudget {
        &self.budget
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.budget.moved();
        self.budget.process.lane(self.n).leave(self.n);
        self.budget.gate.leave(self.n);
    }
}

/// The memory of one archive's index, from its first byte parsed until its
/// mount is gone; given back on drop. It never waits: what is in the way
/// are other open archives, and those stay.
pub struct IndexCharge {
    process: Arc<Process>,
    n: u64,
}

impl std::fmt::Debug for IndexCharge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("IndexCharge").field(&self.n).finish()
    }
}

impl Default for IndexCharge {
    fn default() -> Self {
        Self::for_mount(false)
    }
}

impl IndexCharge {
    /// `background` as in the mount's `MountOptions`.
    pub fn for_mount(background: bool) -> Self {
        let process = match background {
            true => &BACKGROUND_INDEXES,
            false => &INDEXES,
        };
        Self::within(LazyLock::force(process).clone())
    }

    fn within(process: Arc<Process>) -> Self {
        IndexCharge { process, n: 0 }
    }

    pub fn bytes(&self) -> u64 {
        self.n
    }

    #[cfg(all(test, feature = "sevenz"))]
    pub fn is_background(&self) -> bool {
        Arc::ptr_eq(&self.process, LazyLock::force(&BACKGROUND_INDEXES))
    }

    /// Makes it `n` bytes. On failure it stays as it was.
    pub fn set(&mut self, n: u64) -> Result<(), NoMemory> {
        let (from, to) = (self.process.lane(self.n), self.process.lane(n));
        if n <= self.process.always {
            Gate::add(&mut to.state(), n);
            from.leave(self.n);
        } else if !std::ptr::eq(from, to) {
            if to.try_grow(0, n) {
                from.leave(self.n);
            } else if n < self.n {
                // No room among the small ones: it stays with the large.
                return Ok(());
            } else {
                return Err(Self::full(n, to, 0));
            }
        } else if n <= self.n {
            from.leave(self.n - n);
        } else if !from.try_grow(self.n, n - self.n) {
            return Err(Self::full(n, from, self.n));
        }
        self.n = n;
        Ok(())
    }

    /// `mine`: what this one holds in `lane`.
    fn full(n: u64, lane: &Gate, mine: u64) -> NoMemory {
        if lane.strict {
            return NoMemory(format!(
                "its list of files takes {} MiB of memory or more, and a search through archives \
                 may use {} MiB for that{}",
                n.div_ceil(1 << 20),
                lane.limit >> 20,
                lane.in_use(n, lane.state().used.saturating_sub(mine))
            ));
        }
        NoMemory(format!(
            "its list of files takes {} MiB of memory or more, and those of other open archives \
             are using {} of the {} MiB Duet allows for all of them together. Close one and try \
             again",
            n >> 20,
            lane.state().used.saturating_sub(mine) >> 20,
            lane.limit >> 20
        ))
    }
}

impl Drop for IndexCharge {
    fn drop(&mut self) {
        self.process.lane(self.n).leave(self.n);
    }
}

/// The error a member read gets once its stream was dropped.
pub fn abandoned() -> io::Error {
    io::Error::other("the member read was abandoned")
}

#[cfg(test)]
mod tests {
    use duet_types::{ErrorKind, VfsError};

    use super::*;

    const MIB: u64 = 1 << 20;

    #[test]
    fn a_charge_counts_as_waiting_only_while_it_does() {
        let process = Arc::new(Process::new(4, 4, 4, 0));
        let budget = MemBudget::within(1, process.clone());
        let waiting = || process.waiting.load(Ordering::Relaxed);
        // One that is given up, and one that gets its room.
        for gives_up in [true, false] {
            let held = budget.charge(1, None).unwrap();
            assert_eq!(waiting(), 0);
            let stop = std::sync::atomic::AtomicBool::new(false);
            let is_stopped = || stop.load(Ordering::Relaxed);
            std::thread::scope(|scope| {
                let next = scope.spawn(|| budget.charge(1, Some(&is_stopped)).is_ok());
                while waiting() == 0 {
                    assert!(!next.is_finished());
                    std::thread::sleep(Duration::from_millis(1));
                }
                match gives_up {
                    true => stop.store(true, Ordering::Relaxed),
                    false => drop(held),
                }
                assert_eq!(next.join().unwrap(), !gives_up);
            });
            assert_eq!(waiting(), 0);
        }
    }

    /// Lanes of 100 (charges up to 20) and 200 MiB.
    fn process() -> Arc<Process> {
        Arc::new(Process::new(100 * MIB, 200 * MIB, 20 * MIB, 0))
    }

    fn used(p: &Process) -> (u64, u64) {
        (p.small.state().used / MIB, p.large.state().used / MIB)
    }

    /// Fails instead of waiting.
    fn now(b: &Arc<MemBudget>, n: u64) -> io::Result<Charge> {
        b.charge(n * MIB, Some(&|| true))
    }

    #[test]
    fn a_large_archive_leaves_room_for_ordinary_ones() {
        let p = process();
        let mounts: Vec<_> = (0..4)
            .map(|_| MemBudget::within(80 * MIB, p.clone()))
            .collect();
        // Larger than everything: alone among the large.
        let huge = now(&mounts[0], 300).unwrap();
        assert!(now(&mounts[1], 30).is_err());
        assert_eq!(mounts[1].used(), 0, "the mount's share is given back");
        let small: Vec<_> = (0..5).map(|_| now(&mounts[2], 16).unwrap()).collect();
        // That mount is at its own limit; there is room for another.
        assert!(now(&mounts[2], 16).is_err());
        let other = now(&mounts[3], 20).unwrap();
        assert_eq!(used(&p), (100, 300));
        drop((huge, small, other));
        assert_eq!(used(&p), (0, 0));
        assert!(now(&mounts[1], 30).is_ok());
    }

    fn e_text(b: &Arc<MemBudget>, n: u64) -> String {
        b.charge_until(n * MIB, Instant::now(), None)
            .unwrap_err()
            .to_string()
    }

    /// Whatever a search takes, a panel finds as much as before; and it
    /// never takes more than its own share, not even for one large archive.
    #[test]
    fn background_mounts_have_a_budget_of_their_own() {
        let p = Arc::new(Process::background(100 * MIB));
        let mount = MemBudget::within(1000 * MIB, p.clone());
        let e = mount.charge(101 * MIB, None).unwrap_err();
        assert!(NoMemory::is(&e));
        assert!(e.to_string().contains("101 MiB"), "{e}");
        assert!(e.to_string().contains("may use 100 MiB"), "{e}");
        // Nor is patience of use.
        let begun = Instant::now();
        let patience = Duration::from_secs(60);
        let e = mount.charge_patiently(101 * MIB, patience, &|| begun.elapsed() > patience / 4);
        assert!(NoMemory::is(&e.unwrap_err()));
        assert_eq!(mount.used(), 0);
        assert!(!e_text(&mount, 101).contains("in use"));
        let all = now(&mount, 100).unwrap();
        let e = e_text(&mount, 1);
        assert!(e.contains("takes 1 MiB"), "{e}");
        assert!(e.contains("100 MiB, 100 of which are in use"), "{e}");
        drop(all);
        // Nothing is ended for one that never fits.
        let warm = idle(&p, &[60]);
        assert!(!e_text(&mount, 101).contains("in use"));
        assert_eq!(warm.used(), 60 * MIB);
        assert!(mount.charge(50 * MIB, None).is_ok());
        assert_eq!(warm.used(), 0);

        let mut list = IndexCharge::within(p.clone());
        let e = list.set(101 * MIB).unwrap_err();
        assert!(e.to_string().contains("may use 100 MiB"), "{e}");
        list.set(60 * MIB).unwrap();
        let mut other = IndexCharge::within(p.clone());
        let e = other.set(41 * MIB).unwrap_err().to_string();
        assert!(
            e.contains("100 MiB for that, 60 of which are in use"),
            "{e}"
        );
        other.set(30 * MIB).unwrap();
        let e = other.set(50 * MIB).unwrap_err().to_string();
        assert!(e.contains("60 of which are in use"), "its own: {e}");
        let e = other.set(101 * MIB).unwrap_err().to_string();
        assert!(!e.contains("in use"), "{e}");
    }

    #[test]
    fn idle_decoders_of_other_mounts_make_room() {
        let p = process();
        let idle = MemBudget::within(200 * MIB, p.clone());
        let held = Mutex::new(vec![now(&idle, 100).unwrap(), now(&idle, 90).unwrap()]);
        idle.set_reclaimer(move |_| held.lock().unwrap().pop().is_some());
        let other = MemBudget::within(200 * MIB, p.clone());
        let _c = other.charge(90 * MIB, None).unwrap();
        assert_eq!(idle.used(), 100 * MIB, "no more than needed");
        assert_eq!(used(&p), (0, 190));
    }

    #[test]
    fn a_failed_charge_says_which_limit_it_was() {
        let p = process();
        let a = MemBudget::within(50 * MIB, p.clone());
        let _a = now(&a, 40).unwrap();
        let late = |b: &Arc<MemBudget>, n| b.charge_until(n * MIB, Instant::now(), None);
        let b = MemBudget::within(500 * MIB, p.clone());
        let e = late(&b, 190).unwrap_err();
        assert!(NoMemory::is(&e));
        assert!(e.to_string().contains("40 of the 200 MiB"), "{e}");
        let e = VfsError::from_io(e);
        assert_eq!(e.kind(), ErrorKind::Memory);
        assert!(e.message().contains("Close another archive"), "{e}");
        let e = late(&a, 15).unwrap_err();
        assert!(e.to_string().contains("40 of the 50 MiB"), "{e}");
    }

    /// The time limit starts again with every move, and only then.
    #[test]
    fn a_patient_charge_waits_while_others_get_on() {
        let p = process();
        let b = MemBudget::within(50 * MIB, p.clone());
        let elsewhere = MemBudget::within(50 * MIB, p.clone());
        let _busy = now(&b, 40).unwrap();
        let patience = Duration::from_millis(120);
        // How often it asks; each time it waits for up to 50 ms.
        let asked = |who: &Arc<MemBudget>, moves: u64| {
            let n = AtomicU64::new(0);
            let e = b.charge_patiently(20 * MIB, patience, &|| {
                if n.fetch_add(1, Ordering::Relaxed) < moves {
                    who.moved();
                }
                false
            });
            assert!(NoMemory::is(&e.unwrap_err()));
            n.into_inner()
        };
        assert!(asked(&b, 20) > 20);
        // Those of other mounts do not make room in this one.
        assert!(asked(&elsewhere, 1000) < 20);
        // It ends at once when nobody wants it.
        assert!(b.charge_patiently(20 * MIB, patience, &|| true).is_err());
    }

    /// A pool of idle decoders of these sizes.
    fn idle(p: &Arc<Process>, sizes: &[u64]) -> Arc<MemBudget> {
        let b = MemBudget::within(1000 * MIB, p.clone());
        let held: Vec<_> = sizes.iter().map(|&n| now(&b, n).unwrap()).collect();
        let held = Mutex::new(held);
        b.set_reclaimer(move |which| {
            let mut held = held.lock().unwrap();
            let i = held.iter().position(|c| which(c.bytes()));
            i.map(|i| held.remove(i)).is_some()
        });
        b
    }

    /// A large charge that waits leaves the small lane's decoders alone:
    /// ending them would not help it.
    #[test]
    fn only_decoders_in_the_way_are_ended() {
        let p = process();
        let small = idle(&p, &[10, 10, 10]);
        let large = idle(&p, &[60]);
        let busy = MemBudget::within(1000 * MIB, p.clone());
        let _busy = now(&busy, 100).unwrap();
        let b = MemBudget::within(1000 * MIB, p.clone());
        assert!(b.charge_until(150 * MIB, Instant::now(), None).is_err());
        assert_eq!((small.used(), large.used()), (30 * MIB, 0));
        // Those of the small one go for a small charge.
        let _more: Vec<_> = (0..3).map(|_| now(&busy, 20).unwrap()).collect();
        let _c = b.charge_until(15 * MIB, Instant::now(), None).unwrap();
        assert_eq!(small.used(), 20 * MIB, "no more than needed");
    }

    #[test]
    fn the_callers_own_idle_decoders_go_first() {
        let p = process();
        let other = idle(&p, &[90]);
        let own = idle(&p, &[90]);
        // Also when its time is already up.
        let _c = own.charge_until(100 * MIB, Instant::now(), None).unwrap();
        assert_eq!((other.used(), own.used()), (90 * MIB, 100 * MIB));
    }

    /// While a large read waits for the program's memory, small ones of the
    /// same mount go on.
    #[test]
    fn a_waiting_charge_holds_nothing() {
        let p = process();
        let busy = MemBudget::within(1000 * MIB, p.clone());
        let held = now(&busy, 180).unwrap();
        let mount = MemBudget::within(50 * MIB, p.clone());
        let (asked, waits) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let large = s.spawn(|| {
                // Asked once before each wait.
                let cancelled = move || asked.send(()).is_err();
                mount.charge(45 * MIB, Some(&cancelled)).map(drop)
            });
            waits.recv().unwrap();
            waits.recv().unwrap();
            assert_eq!(mount.used(), 0);
            drop(now(&mount, 20).unwrap());
            drop(held);
            // Until it is through, and the sender gone.
            waits.iter().for_each(drop);
            large.join().unwrap().unwrap();
        });
        assert_eq!(used(&p), (0, 0));
    }

    /// Four archives of long names fill the lane; an ordinary one opens.
    #[test]
    fn a_small_list_always_finds_room() {
        let p = Arc::new(Process::new(192 * MIB, 832 * MIB, 64 * MIB, SMALL_LIST));
        let list = |n| {
            let mut c = IndexCharge::within(p.clone());
            c.set(n).map(|()| c)
        };
        let _held: Vec<_> = (0..4).map(|_| list(48 * MIB).unwrap()).collect();
        assert!(list(9 * MIB).is_err());
        let mut small: Vec<_> = (0..3).map(|_| list(SMALL_LIST).unwrap()).collect();
        // Counted, and free to shrink, but not to grow.
        assert_eq!(used(&p), (216, 0));
        assert!(small[0].set(9 * MIB).is_err());
        small[0].set(MIB).unwrap();
        assert_eq!((small[0].bytes(), used(&p)), (MIB, (209, 0)));
        // A large one has its lane, and comes back when it turns out small.
        small[0].set(100 * MIB).unwrap();
        assert_eq!(used(&p), (208, 100));
        small[0].set(MIB).unwrap();
        drop(small);
        assert_eq!(used(&p), (192, 0));
    }

    #[test]
    fn indexes_change_lanes_as_they_grow() {
        let p = process();
        let mut a = IndexCharge::within(p.clone());
        a.set(20 * MIB).unwrap();
        assert_eq!(used(&p), (20, 0));
        a.set(150 * MIB).unwrap();
        assert_eq!(used(&p), (0, 150));
        // Alone, it may be larger than the lane.
        a.set(250 * MIB).unwrap();
        let mut b = IndexCharge::within(p.clone());
        b.set(15 * MIB).unwrap();
        let e = b.set(30 * MIB).unwrap_err();
        assert!(e.to_string().contains("250 of the 200 MiB"), "{e}");
        assert_eq!((b.bytes(), used(&p)), (15 * MIB, (15, 250)));
        a.set(5 * MIB).unwrap();
        assert_eq!(used(&p), (20, 0));
        b.set(30 * MIB).unwrap();
        drop((a, b));
        assert_eq!(used(&p), (0, 0));
    }
}
