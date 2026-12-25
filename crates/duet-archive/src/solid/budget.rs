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
//! mount: in the decoders' they would starve every read.

use std::io;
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
pub struct NoMemory(String);

impl std::fmt::Display for NoMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoMemory {}

impl NoMemory {
    pub fn is(e: &io::Error) -> bool {
        e.get_ref().is_some_and(|e| e.is::<NoMemory>())
    }
}

type Check = Box<dyn Fn() -> bool + Send + Sync>;

#[derive(Debug, Default)]
struct GateState {
    used: u64,
    peak: u64,
}

/// A limited number of bytes. One charge larger than the limit is let in
/// when nothing else is.
struct Gate {
    limit: u64,
    state: Mutex<GateState>,
    cv: Condvar,
}

/// How a charge waits: until when, unless `cancelled`, and what may free
/// memory meanwhile (`false`: nothing did).
struct Wait<'a> {
    until: Instant,
    cancelled: &'a dyn Fn() -> bool,
    reclaim: &'a dyn Fn() -> bool,
}

impl Gate {
    fn new(limit: u64) -> Self {
        Gate {
            limit,
            state: Mutex::default(),
            cv: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a holder of `held` bytes may have `more`.
    fn fits(&self, st: &GateState, held: u64, more: u64) -> bool {
        st.used <= held || st.used.saturating_add(more) <= self.limit
    }

    fn add(st: &mut GateState, n: u64) {
        st.used += n;
        st.peak = st.peak.max(st.used);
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

    /// Waits for `n` bytes (blocking); `full` words the failure, given the
    /// bytes in use.
    fn enter(&self, n: u64, wait: &Wait<'_>, full: impl Fn(u64) -> String) -> io::Result<()> {
        let mut st = self.state();
        while !self.fits(&st, 0, n) {
            if Instant::now() >= wait.until {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    NoMemory(full(st.used)),
                ));
            }
            // Outside the lock: the evicted decoder's charge is given back
            // as it drops.
            drop(st);
            if (wait.cancelled)() {
                return Err(abandoned());
            }
            let freed = (wait.reclaim)();
            st = self.state();
            if freed {
                continue;
            }
            st = self
                .cv
                .wait_timeout(st, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        Self::add(&mut st, n);
        Ok(())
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
    /// The mounts' budgets, whose idle decoders can be ended.
    mounts: Mutex<Vec<Weak<MemBudget>>>,
}

static DECODERS: LazyLock<Arc<Process>> =
    LazyLock::new(|| Arc::new(Process::new(768 << 20, 1152 << 20, 288 << 20)));

static INDEXES: LazyLock<Arc<Process>> =
    LazyLock::new(|| Arc::new(Process::new(192 << 20, 832 << 20, 64 << 20)));

impl Process {
    fn new(small: u64, large: u64, large_from: u64) -> Self {
        Process {
            small: Gate::new(small),
            large: Gate::new(large),
            large_from,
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

    /// Ends one idle decoder of any mount.
    fn reclaim(&self) -> bool {
        // Outside the lock: ending one waits for its thread.
        let mounts: Vec<Arc<MemBudget>> = self.mounts().iter().filter_map(Weak::upgrade).collect();
        mounts.iter().any(|m| m.reclaim())
    }

    fn enter(&self, n: u64, until: Instant, cancelled: &dyn Fn() -> bool) -> io::Result<()> {
        let lane = self.lane(n);
        let wait = Wait {
            until,
            cancelled,
            reclaim: &|| self.reclaim(),
        };
        lane.enter(n, &wait, |used| {
            format!(
                "unpacking this takes {} MiB of memory, and the open archives together are \
                 using {} of the {} MiB Duet allows for that. Close another archive, or wait \
                 until it is done, and try again",
                n >> 20,
                used >> 20,
                lane.limit >> 20
            )
        })
    }
}

/// A byte budget decoders charge their dictionary or window to *before*
/// allocating it, and through it the program's ([`Process`]). A charge that
/// does not fit first has idle decoders evicted (the reclaimer; where the
/// program's budget is full, those of any mount), then waits until others
/// are released. A decoder never waits while holding a charge (it releases
/// the previous block's or frame's first), idle decoders are reclaimable,
/// and a charge larger than the whole budget runs once nothing else is
/// charged. Streams kept open mid-read hold their decoder's charge, though:
/// a reader that keeps many open and waits on yet another could wait on
/// itself, so a charge gives up after [`CHARGE_WAIT`] with a `TimedOut`
/// (`Retryable`) error rather than hang.
pub struct MemBudget {
    gate: Gate,
    process: Arc<Process>,
    reclaim: OnceLock<Check>,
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
    /// A mount's budget of `limit` bytes within the program's.
    pub fn new(limit: u64) -> Arc<Self> {
        Self::within(limit, DECODERS.clone())
    }

    fn within(limit: u64, process: Arc<Process>) -> Arc<Self> {
        let budget = Arc::new(MemBudget {
            gate: Gate::new(limit),
            process,
            reclaim: OnceLock::new(),
            cancelled: OnceLock::new(),
        });
        budget.process.mounts().push(Arc::downgrade(&budget));
        budget
    }

    /// What frees charged memory not in use (evicts one idle decoder;
    /// `false` when there is none). Set once.
    pub fn set_reclaimer(&self, f: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.reclaim.set(Box::new(f));
    }

    /// Ends every wait once `f` says so: for a budget that serves a single
    /// open. Set once.
    pub fn set_cancelled(&self, f: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.cancelled.set(Box::new(f));
    }

    fn reclaim(&self) -> bool {
        self.reclaim.get().is_some_and(|f| f())
    }

    /// Charges `n` bytes, waiting (blocking) while they do not fit. Fails
    /// if `cancelled` says so while waiting. Blocking.
    pub fn charge(
        self: &Arc<Self>,
        n: u64,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> io::Result<Charge> {
        let until = Instant::now() + CHARGE_WAIT;
        let cancelled =
            || cancelled.is_some_and(|c| c()) || self.cancelled.get().is_some_and(|c| c());
        let wait = Wait {
            until,
            cancelled: &cancelled,
            reclaim: &|| self.reclaim(),
        };
        self.gate.enter(n, &wait, |used| {
            format!(
                "other files being read from this archive are using {} of the {} MiB of memory \
                 Duet allows for one archive. Try again when they are done",
                used >> 20,
                self.limit() >> 20
            )
        })?;
        if let Err(e) = self.process.enter(n, until, &cancelled) {
            self.gate.leave(n);
            return Err(e);
        }
        Ok(Charge {
            budget: self.clone(),
            n,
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
}

impl Drop for Charge {
    fn drop(&mut self) {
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
        Self::within(INDEXES.clone())
    }
}

impl IndexCharge {
    fn within(process: Arc<Process>) -> Self {
        IndexCharge { process, n: 0 }
    }

    pub fn bytes(&self) -> u64 {
        self.n
    }

    /// Makes it `n` bytes. On failure it stays as it was.
    pub fn set(&mut self, n: u64) -> Result<(), NoMemory> {
        let (from, to) = (self.process.lane(self.n), self.process.lane(n));
        if !std::ptr::eq(from, to) {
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
    use super::*;

    const MIB: u64 = 1 << 20;

    /// Lanes of 100 (charges up to 20) and 200 MiB.
    fn process() -> Arc<Process> {
        Arc::new(Process::new(100 * MIB, 200 * MIB, 20 * MIB))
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

    #[test]
    fn idle_decoders_of_other_mounts_make_room() {
        let p = process();
        let idle = MemBudget::within(200 * MIB, p.clone());
        let held = Mutex::new(vec![now(&idle, 100).unwrap(), now(&idle, 90).unwrap()]);
        idle.set_reclaimer(move || held.lock().unwrap().pop().is_some());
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
        let e = p.enter(190 * MIB, Instant::now(), &|| false).unwrap_err();
        assert!(NoMemory::is(&e) && e.kind() == io::ErrorKind::TimedOut);
        assert!(e.to_string().contains("40 of the 200 MiB"), "{e}");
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
