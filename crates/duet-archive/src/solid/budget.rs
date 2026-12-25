// SPDX-License-Identifier: MIT
//! The memory a mount's decoders may hold at once.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// Decoder memory one mount's member reads may hold at once (dictionaries,
/// windows) by default: 512 MiB (`TarFormat::decoder_memory`).
pub const MOUNT_DECODER_MEMORY: u64 = 512 << 20;

/// How long a decoder waits for memory before its read fails.
pub const CHARGE_WAIT: Duration = Duration::from_secs(10);

/// A byte budget decoders charge their dictionary or window to *before*
/// allocating it; a charge that does not fit first has idle decoders
/// evicted (the reclaimer), then waits until others are released. A
/// decoder never waits while holding a charge (it releases the previous
/// block's or frame's first), idle decoders are reclaimable, and a charge
/// larger than the whole budget runs once nothing else is charged. Streams
/// kept open mid-read hold their decoder's charge, though: a reader that
/// keeps many open and waits on yet another could wait on itself, so a
/// charge gives up after [`CHARGE_WAIT`] with a `TimedOut` (`Retryable`)
/// error rather than hang.
pub struct MemBudget {
    limit: u64,
    state: Mutex<BudgetState>,
    cv: Condvar,
    reclaim: OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl std::fmt::Debug for MemBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemBudget")
            .field("limit", &self.limit)
            .field("used", &self.used())
            .finish()
    }
}

#[derive(Debug, Default)]
struct BudgetState {
    used: u64,
    peak: u64,
}

impl MemBudget {
    pub fn new(limit: u64) -> Self {
        MemBudget {
            limit,
            state: Mutex::default(),
            cv: Condvar::new(),
            reclaim: OnceLock::new(),
        }
    }

    /// What frees charged memory not in use (evicts one idle decoder;
    /// `false` when there is none). Set once.
    pub fn set_reclaimer(&self, f: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.reclaim.set(Box::new(f));
    }

    /// Charges `n` bytes, waiting (blocking) while they do not fit. Fails
    /// if `cancel` is set while waiting. Blocking.
    pub fn charge(self: &Arc<Self>, n: u64, cancel: Option<&AtomicBool>) -> io::Result<Charge> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = std::time::Instant::now() + CHARGE_WAIT;
        // One charge larger than the whole budget still runs, alone.
        while st.used > 0 && st.used.saturating_add(n) > self.limit {
            if std::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "no decoder memory for this archive read ({} MiB in use by other reads \
                         of the archive, {} MiB allowed)",
                        st.used >> 20,
                        self.limit >> 20
                    ),
                ));
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(abandoned());
            }
            if let Some(reclaim) = self.reclaim.get() {
                // Outside the lock: the evicted decoder's charge is given
                // back as it drops.
                drop(st);
                let freed = reclaim();
                st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if freed {
                    continue;
                }
            }
            st = self
                .cv
                .wait_timeout(st, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        st.used += n;
        st.peak = st.peak.max(st.used);
        Ok(Charge {
            budget: self.clone(),
            n,
        })
    }

    /// Bytes charged right now.
    pub fn used(&self) -> u64 {
        self.state.lock().map(|s| s.used).unwrap_or(0)
    }

    /// The most ever charged at once.
    pub fn peak(&self) -> u64 {
        self.state.lock().map(|s| s.peak).unwrap_or(0)
    }

    pub fn limit(&self) -> u64 {
        self.limit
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
        let mut st = self.budget.state.lock().unwrap_or_else(|e| e.into_inner());
        st.used = st.used.saturating_sub(self.n);
        drop(st);
        self.budget.cv.notify_all();
    }
}

/// The error a member read gets once its stream was dropped.
pub fn abandoned() -> io::Error {
    io::Error::other("the member read was abandoned")
}
