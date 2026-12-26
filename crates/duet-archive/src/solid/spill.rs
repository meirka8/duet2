// SPDX-License-Identifier: MIT
//! The spill cache: decompressed bytes of *solid* streams (one checkpoint:
//! single-frame zstd, single-block xz, single-stream bzip2) kept in
//! private scratch files, so going back does not mean decompressing from
//! the start again.
//!
//! Two parts, both in the mount table's spill area
//! (`duet_vfs::mount::ScratchSpace`: `$XDG_CACHE_HOME/duet/mounts/`,
//! private, budgeted, removed when dropped):
//!
//! - **The tail ring** ([`TailRing`], one per archive, built while the
//!   archive is indexed): the last [`SpillConfig::tail`] bytes of the
//!   decompressed stream, written circularly as the indexing pass decodes
//!   them (from [`RING_START`] on, and only while the stream still has a
//!   single checkpoint). Members in it read like members of a plain tar.
//!   It is part of the index, so the index cache keeps it.
//! - **Member spills** ([`MemberSpills`], per mount): a member of a solid
//!   stream of [`SpillConfig::min_member`] to [`SpillConfig::per_member`]
//!   bytes is written to a scratch file as it is decoded, from its start,
//!   once it is read *again*: after a backward seek in a stream, or by a
//!   second stream (a plain forward read of every member -- a copy-out --
//!   spills nothing). Reads and seeks inside what is already there come
//!   from the file. At most [`SpillConfig::per_mount`] bytes and
//!   [`SpillConfig::max_members`] files per mount, least recently used
//!   members evicted first.
//!
//! What remains slow: a member outside the ring that is larger than
//! `per_member` (or does not fit the budget) is decoded from the start of
//! the stream on every backward jump.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use duet_vfs::mount::{ScratchFile, ScratchSpace};

/// The spill cache's caps (`TarFormat::spill`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpillConfig {
    /// Bytes of the tail ring per archive (0: no ring).
    pub tail: u64,
    /// Bytes of member spills per mount (0: none).
    pub per_mount: u64,
    /// The largest member spilled.
    pub per_member: u64,
    /// The smallest member spilled: smaller ones are cheap to decode again,
    /// and would cost a scratch file (and a descriptor) each.
    pub min_member: u64,
    /// Member spills per mount at most (each is a file and a descriptor).
    pub max_members: usize,
}

impl SpillConfig {
    pub const DEFAULT: SpillConfig = SpillConfig {
        tail: 512 << 20,
        per_mount: 512 << 20,
        per_member: 256 << 20,
        min_member: 1 << 20,
        max_members: 128,
    };

    pub const OFF: SpillConfig = SpillConfig {
        tail: 0,
        per_mount: 0,
        per_member: 0,
        min_member: 0,
        max_members: 0,
    };
}

impl Default for SpillConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The ring starts after this many decompressed bytes: a stream shorter
/// than that is cheap to decode again and is not spilled at all.
pub const RING_START: u64 = 16 << 20;

/// Reservations grow in steps of this much.
const GROW_STEP: u64 = 16 << 20;

/// Writes are batched up to this much.
const BATCH: usize = 1 << 20;

/// The last bytes of a solid stream, `[lo, hi)`, in a circular scratch
/// file (see the module docs). Read-only once built.
#[derive(Debug)]
pub struct TailRing {
    file: ScratchFile,
    start: u64,
    cap: u64,
    lo: u64,
    hi: u64,
    /// It could not be read back (a cache drive that is gone): it holds nothing
    /// any more, and what was in it is decoded.
    broken: AtomicBool,
}

/// Splits `[at, at + len)` of the stream into runs of the ring file.
fn runs(start: u64, cap: u64, at: u64, len: u64) -> impl Iterator<Item = (u64, u64, u64)> {
    // (offset into the caller's buffer, file offset, length)
    let mut done = 0u64;
    std::iter::from_fn(move || {
        if done >= len {
            return None;
        }
        let phys = (at + done - start) % cap;
        let n = (cap - phys).min(len - done);
        let r = (done, phys, n);
        done += n;
        Some(r)
    })
}

impl TailRing {
    /// The stream range it holds.
    pub fn range(&self) -> (u64, u64) {
        (self.lo, self.hi)
    }

    pub fn covers(&self, at: u64, len: u64) -> bool {
        !self.broken.load(Ordering::Relaxed)
            && at >= self.lo
            && at.checked_add(len).is_some_and(|e| e <= self.hi)
    }

    /// Reads `buf.len()` bytes at stream offset `at` (covered). `false` if they
    /// cannot be had: the ring is not used any more, by nobody. Blocking.
    pub fn read(&self, at: u64, buf: &mut [u8]) -> bool {
        for (off, phys, n) in runs(self.start, self.cap, at, buf.len() as u64) {
            let part = &mut buf[off as usize..(off + n) as usize];
            if let Err(e) = self.file.read_exact_at(part, phys) {
                tracing::debug!(%e, "tail ring read failed; not using it");
                self.broken.store(true, Ordering::Relaxed);
                return false;
            }
        }
        true
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RingState {
    Waiting,
    Active,
    /// Out of budget or a write failed: keeps what it has.
    Frozen,
    /// The stream has more than one checkpoint: no ring.
    Abandoned,
}

/// Builds the [`TailRing`] from the indexing pass's output.
pub struct RingWriter {
    space: ScratchSpace,
    cap: u64,
    accepted: Arc<AtomicUsize>,
    file: Option<ScratchFile>,
    start: u64,
    /// End of what is in the file.
    hi: u64,
    batch: Vec<u8>,
    batch_at: u64,
    state: RingState,
    /// Test hook: fail the write that would take the bytes written past
    /// this many.
    #[cfg(test)]
    fail_after: Option<u64>,
    #[cfg(test)]
    written: u64,
}

impl RingWriter {
    /// A writer of a ring of up to `cap` bytes; `accepted` counts the
    /// stream's checkpoints so far.
    pub fn new(space: ScratchSpace, cap: u64, accepted: Arc<AtomicUsize>) -> Self {
        RingWriter {
            space,
            cap,
            accepted,
            file: None,
            start: 0,
            hi: 0,
            batch: Vec::new(),
            batch_at: 0,
            state: RingState::Waiting,
            #[cfg(test)]
            fail_after: None,
            #[cfg(test)]
            written: 0,
        }
    }

    #[cfg(test)]
    fn write_piece(&mut self, off: usize, n: usize, phys: u64) -> io::Result<()> {
        if let Some(limit) = self.fail_after
            && self.written + n as u64 > limit
        {
            // Partway, as a failing `pwrite` loop can leave it.
            let part = (limit - self.written) as usize;
            if let Some(f) = &self.file {
                f.write_at(&self.batch[off..off + part], phys)?;
            }
            self.written = limit;
            return Err(io::Error::other("injected write failure"));
        }
        self.written += n as u64;
        match &self.file {
            Some(f) => f.write_at(&self.batch[off..off + n], phys),
            None => Ok(()),
        }
    }

    #[cfg(not(test))]
    fn write_piece(&mut self, off: usize, n: usize, phys: u64) -> io::Result<()> {
        match &self.file {
            Some(f) => f.write_at(&self.batch[off..off + n], phys),
            None => Ok(()),
        }
    }

    /// `data` was decoded at stream offset `at` (offsets only grow).
    /// Blocking.
    pub fn feed(&mut self, at: u64, data: &[u8]) {
        if matches!(self.state, RingState::Abandoned | RingState::Frozen) || data.is_empty() {
            return;
        }
        if self.accepted.load(Ordering::Relaxed) > 1 {
            self.state = RingState::Abandoned;
            self.file = None;
            self.batch = Vec::new();
            return;
        }
        let end = at + data.len() as u64;
        if self.state == RingState::Waiting {
            if end <= RING_START {
                return;
            }
            match self.space.create_blocking() {
                Ok(f) => self.file = Some(f),
                Err(e) => {
                    tracing::debug!(%e, "no tail ring: cannot create a scratch file");
                    self.state = RingState::Abandoned;
                    return;
                }
            }
            self.start = at.max(RING_START);
            self.hi = self.start;
            self.batch_at = self.start;
            self.state = RingState::Active;
        }
        let skip = self.batch_at.saturating_sub(at).min(data.len() as u64) as usize;
        self.batch.extend_from_slice(&data[skip..]);
        if self.batch.len() >= BATCH {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.state != RingState::Active || self.batch.is_empty() {
            return;
        }
        let Some(file) = &self.file else { return };
        let len = self.batch.len() as u64;
        let file_cap = file.capacity();
        let need = (self.batch_at + len - self.start).min(self.cap);
        let want = need
            .div_ceil(GROW_STEP)
            .saturating_mul(GROW_STEP)
            .min(self.cap);
        if want > file_cap {
            match file.grow_blocking(want) {
                Ok(true) => {}
                _ => {
                    tracing::debug!(bytes = file_cap, "tail ring frozen: spill budget");
                    self.state = RingState::Frozen;
                    return;
                }
            }
        }
        let pieces: Vec<_> = runs(self.start, self.cap, self.batch_at, len).collect();
        for (off, phys, n) in pieces {
            if let Err(e) = self.write_piece(off as usize, n as usize, phys) {
                // Before the ring wraps a failed write only touches bytes
                // the ring does not claim yet: keep what it has. Once this
                // batch overwrites the oldest claimed bytes, a write that
                // failed (perhaps partway) leaves the claimed range wrong:
                // drop the ring.
                if self.batch_at + len - self.start > self.cap {
                    tracing::debug!(%e, "tail ring dropped: write failed after it wrapped");
                    self.state = RingState::Abandoned;
                    self.file = None;
                    self.batch = Vec::new();
                } else {
                    tracing::debug!(%e, "tail ring frozen: write failed");
                    self.state = RingState::Frozen;
                }
                return;
            }
        }
        self.batch_at += len;
        self.hi = self.batch_at;
        self.batch.clear();
    }

    /// The ring, if the stream turned out solid and anything was kept.
    pub fn finish(mut self) -> Option<TailRing> {
        self.flush();
        if self.state == RingState::Abandoned || self.accepted.load(Ordering::Relaxed) > 1 {
            return None;
        }
        let file = self.file.take()?;
        if let Err(e) = file.kept() {
            tracing::debug!(%e, "tail ring dropped: the drive did not keep it");
            return None;
        }
        let mut lo = self.start.max(self.hi.saturating_sub(self.cap));
        if lo > self.start {
            // A block that was overwritten in part cannot be checked any more.
            let at = (lo - self.start) % self.cap;
            lo += file.readable_from(at).unwrap_or(self.cap) - at;
        }
        (self.hi > lo).then_some(TailRing {
            file,
            start: self.start,
            cap: self.cap,
            lo,
            hi: self.hi,
            broken: AtomicBool::new(false),
        })
    }
}

/// One member's decompressed bytes, from its start up to `filled`.
#[derive(Debug)]
pub struct MemberSpill {
    file: ScratchFile,
    filled: AtomicU64,
    broken: AtomicBool,
    /// Test hook shared with [`MemberSpills`]: every write fails.
    fail: Arc<AtomicBool>,
}

impl MemberSpill {
    /// Bytes from the member's start that are in the file.
    pub fn filled(&self) -> u64 {
        if self.broken.load(Ordering::Relaxed) {
            return 0;
        }
        self.filled.load(Ordering::Acquire)
    }

    pub fn usable(&self) -> bool {
        !self.broken.load(Ordering::Relaxed)
    }

    /// Reads `buf.len()` bytes at member offset `at` (below `filled`). `false` if
    /// they cannot be had: the spill is not used for this member any more.
    pub fn read(&self, at: u64, buf: &mut [u8]) -> bool {
        let read = self.file.read_exact_at(buf, at);
        if let Err(e) = &read {
            tracing::debug!(%e, "member spill read failed; not using it");
            self.broken.store(true, Ordering::Relaxed);
        }
        read.is_ok()
    }

    /// `data` was decoded at member offset `at`; kept if it continues what
    /// is there. A failed write turns the spill off for this member.
    pub fn write(&self, at: u64, data: &[u8]) {
        if !self.usable() || at > self.filled.load(Ordering::Acquire) {
            return;
        }
        let r = if self.fail.load(Ordering::Relaxed) {
            Err(io::Error::other("injected spill write failure"))
        } else {
            self.file.write_at(data, at)
        };
        match r {
            Ok(()) => {
                self.filled
                    .fetch_max(at + data.len() as u64, Ordering::AcqRel);
            }
            Err(e) => {
                tracing::debug!(%e, "member spill write failed; not spilling it");
                self.broken.store(true, Ordering::Relaxed);
            }
        }
    }
}

#[derive(Default)]
struct Members {
    map: HashMap<u64, (Arc<MemberSpill>, u64)>,
    lru: VecDeque<u64>,
    used: u64,
}

/// A mount's member spills (see the module docs).
pub struct MemberSpills {
    space: Option<ScratchSpace>,
    config: SpillConfig,
    members: Mutex<Members>,
    /// Members read at least once (bounded, oldest forgotten first).
    seen: Mutex<(VecDeque<u64>, HashSet<u64>)>,
    fail: Arc<AtomicBool>,
}

/// Members remembered as read once.
const SEEN: usize = 4096;

impl MemberSpills {
    pub fn new(space: Option<ScratchSpace>, config: SpillConfig) -> Self {
        MemberSpills {
            space,
            config,
            members: Mutex::default(),
            seen: Mutex::default(),
            fail: Arc::default(),
        }
    }

    /// Whether a member of `size` bytes is spilled at all.
    pub fn eligible(&self, size: u64) -> bool {
        self.space.is_some()
            && self.config.max_members > 0
            && size > 0
            && size >= self.config.min_member
            && size <= self.config.per_member
            && size <= self.config.per_mount
    }

    /// Records that the member at `key` is being read; whether it was
    /// read before.
    pub fn note_read(&self, key: u64) -> bool {
        let mut g = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let (order, set) = &mut *g;
        if set.contains(&key) {
            return true;
        }
        set.insert(key);
        order.push_back(key);
        if order.len() > SEEN
            && let Some(old) = order.pop_front()
        {
            set.remove(&old);
        }
        false
    }

    /// Member spill files held.
    pub fn files(&self) -> usize {
        self.members.lock().map(|m| m.map.len()).unwrap_or(0)
    }

    /// Test hook: makes every member spill write fail (as a full disk).
    #[doc(hidden)]
    pub fn fail_writes(&self, on: bool) {
        self.fail.store(on, Ordering::Relaxed);
    }

    /// Bytes of member spills held.
    pub fn used(&self) -> u64 {
        self.members.lock().map(|m| m.used).unwrap_or(0)
    }

    /// The spill of the member whose data starts at `key`, made (and room
    /// for its `size` bytes reserved) if need be; `None` if it cannot be.
    /// Blocking.
    pub fn get_or_create(&self, key: u64, size: u64) -> Option<Arc<MemberSpill>> {
        if !self.eligible(size) {
            return None;
        }
        let space = self.space.as_ref()?;
        let mut evicted = Vec::new();
        {
            let mut m = self.members.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((s, _)) = m.map.get(&key) {
                let s = s.clone();
                m.lru.retain(|k| *k != key);
                m.lru.push_back(key);
                return s.usable().then_some(s);
            }
            while m.used + size > self.config.per_mount || m.map.len() >= self.config.max_members {
                let Some(old) = m.lru.pop_front() else { break };
                if let Some((s, n)) = m.map.remove(&old) {
                    m.used -= n;
                    evicted.push(s);
                }
            }
            if m.used + size > self.config.per_mount || m.map.len() >= self.config.max_members {
                return None;
            }
            m.used += size;
        }
        // Dropped (removed) outside the lock; streams still reading one
        // keep it until they finish.
        drop(evicted);
        let made = space
            .create_blocking()
            .ok()
            .filter(|f| f.grow_blocking(size).unwrap_or(false));
        let mut m = self.members.lock().unwrap_or_else(|e| e.into_inner());
        let Some(file) = made else {
            m.used -= size;
            return None;
        };
        let s = Arc::new(MemberSpill {
            file,
            filled: AtomicU64::new(0),
            broken: AtomicBool::new(false),
            fail: self.fail.clone(),
        });
        if let Some(existing) = m.map.get(&key).map(|(e, _)| e.clone()) {
            // Another stream made it meanwhile.
            m.used -= size;
            return Some(existing);
        }
        m.map.insert(key, (s.clone(), size));
        m.lru.push_back(key);
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(budget: u64) -> (tempfile::TempDir, ScratchSpace) {
        let tmp = tempfile::tempdir().unwrap();
        let s = ScratchSpace::standalone(tmp.path().join("mounts"), Some(budget));
        (tmp, s)
    }

    #[test]
    fn the_ring_keeps_the_tail_of_a_solid_stream() {
        let (_t, sp) = space(1 << 30);
        let cap = 4 << 20;
        let mut w = RingWriter::new(sp, cap, Arc::new(AtomicUsize::new(1)));
        let total = RING_START + (10 << 20) + 12_345;
        let byte = |p: u64| (p % 251) as u8;
        let mut at = 0u64;
        while at < total {
            let n = (777 * 1024).min(total - at);
            let data: Vec<u8> = (at..at + n).map(byte).collect();
            w.feed(at, &data);
            at += n;
        }
        let ring = w.finish().unwrap();
        // Less the rest of a block that was overwritten in part.
        let (lo, hi) = ring.range();
        assert!(
            (total - cap..total - cap + (64 << 10)).contains(&lo),
            "{lo}"
        );
        assert_eq!(hi, total);
        assert!(ring.covers(lo, 1) && !ring.covers(lo - 1, 1));
        let mut buf = vec![0u8; 100_000];
        let from = total - 300_000;
        assert!(ring.read(from, &mut buf));
        assert!(
            buf.iter()
                .enumerate()
                .all(|(i, &b)| b == byte(from + i as u64))
        );
        // Across the wrap point.
        let mut all = vec![0u8; (hi - lo) as usize];
        assert!(ring.read(lo, &mut all));
        assert!(
            all.iter()
                .enumerate()
                .all(|(i, &b)| b == byte(lo + i as u64))
        );
    }

    #[test]
    fn no_ring_for_short_or_multi_checkpoint_streams() {
        let (_t, sp) = space(1 << 30);
        let mut w = RingWriter::new(sp.clone(), 1 << 20, Arc::new(AtomicUsize::new(1)));
        w.feed(0, &vec![1u8; 1 << 20]);
        assert!(w.finish().is_none(), "shorter than RING_START");
        let accepted = Arc::new(AtomicUsize::new(1));
        let mut w = RingWriter::new(sp.clone(), 1 << 20, accepted.clone());
        w.feed(RING_START, &vec![1u8; 2 << 20]);
        accepted.store(2, Ordering::Relaxed);
        w.feed(RING_START + (2 << 20), &[1u8; 10]);
        assert!(w.finish().is_none());
        assert_eq!(sp.bytes_in_use(), 0, "abandoned ring released");
    }

    #[test]
    fn a_ring_out_of_budget_freezes_with_what_it_has() {
        let (_t, sp) = space(GROW_STEP);
        let mut w = RingWriter::new(sp, 64 << 20, Arc::new(AtomicUsize::new(1)));
        let mut at = RING_START;
        for _ in 0..40 {
            w.feed(at, &[7u8; 1 << 20]);
            at += 1 << 20;
        }
        let ring = w.finish().unwrap();
        assert_eq!(ring.range(), (RING_START, RING_START + GROW_STEP));
    }

    /// Safety re-audit: a write failing after the ring wrapped must not
    /// leave the ring claiming bytes it had already overwritten.
    #[test]
    fn a_write_failing_after_the_wrap_drops_the_ring() {
        let byte = |p: u64| (p % 251) as u8;
        for fail_at in [3u64 << 20, (4 << 20) + 77_824, (5 << 20) + 1] {
            let (_t, sp) = space(1 << 30);
            let cap = 4 << 20;
            let mut w = RingWriter::new(sp, cap, Arc::new(AtomicUsize::new(1)));
            w.fail_after = Some(fail_at);
            let total = RING_START + (9 << 20);
            let mut at = 0u64;
            while at < total {
                let n = (300 * 1024).min(total - at);
                let data: Vec<u8> = (at..at + n).map(byte).collect();
                w.feed(at, &data);
                at += n;
            }
            match w.finish() {
                None => assert!(fail_at > cap, "dropped although it never wrapped"),
                Some(ring) => {
                    // Whatever it claims is right.
                    let (lo, hi) = ring.range();
                    let mut buf = vec![0u8; (hi - lo) as usize];
                    assert!(ring.read(lo, &mut buf));
                    let wrong = buf
                        .iter()
                        .enumerate()
                        .filter(|&(i, &b)| b != byte(lo + i as u64))
                        .count();
                    assert_eq!(
                        wrong, 0,
                        "ring {lo}..{hi}: {wrong} wrong bytes (fail at {fail_at})"
                    );
                }
            }
        }
    }

    #[test]
    fn member_spills_are_bounded_in_files_and_skip_small_members() {
        let (_t, sp) = space(1 << 30);
        let ms = MemberSpills::new(
            Some(sp),
            SpillConfig {
                min_member: 100,
                max_members: 2,
                ..SpillConfig::DEFAULT
            },
        );
        assert!(!ms.eligible(99));
        assert!(ms.get_or_create(1, 99).is_none());
        for k in 0..10 {
            assert!(ms.get_or_create(k, 1000).is_some());
            assert!(ms.files() <= 2);
        }
        assert!(!ms.note_read(7));
        assert!(ms.note_read(7));
    }

    #[test]
    fn member_spills_evict_the_least_recently_used() {
        let (_t, sp) = space(1 << 30);
        let ms = MemberSpills::new(
            Some(sp.clone()),
            SpillConfig {
                tail: 0,
                per_mount: 3000,
                per_member: 2000,
                min_member: 1,
                max_members: 3,
            },
        );
        assert!(ms.get_or_create(1, 3001).is_none(), "over per_member");
        let a = ms.get_or_create(1, 1000).unwrap();
        a.write(0, &[1u8; 1000]);
        assert_eq!(a.filled(), 1000);
        let _b = ms.get_or_create(2, 1000).unwrap();
        // Touch 1, so 2 is the oldest.
        assert!(ms.get_or_create(1, 1000).is_some());
        let _c = ms.get_or_create(3, 1500).unwrap();
        assert_eq!(ms.used(), 2500);
        let m = ms.members.lock().unwrap();
        assert!(m.map.contains_key(&1) && !m.map.contains_key(&2));
        drop(m);
        // A gap is not written.
        let d = ms.get_or_create(4, 10).unwrap();
        d.write(5, b"x");
        assert_eq!(d.filled(), 0);
    }
}
