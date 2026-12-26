// SPDX-License-Identifier: MIT
//! The flushes this process has under way.
//!
//! The kernel tells of a failed write once, to one of those that flush the drive.
//! That one can need seconds more before it answers, and until then only the kernel
//! knows: the others' flushes have said yes, and nothing is noted. So whoever was
//! told yes waits for the flushes that ran beside its own ([`others_done`]) before
//! it asks whether a write failed ([`super::failed_since`]).
//!
//! Every flush of a job is counted, by [`super::Watched`]: a window's, that of a
//! single file of a move, the one at the end of a job, also one that nobody waits
//! for any more. None waits for another while it is counted, only for its drive, so
//! that the wait ends whenever the drive answers.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

struct Running {
    next: u64,
    /// By drive; `None`: it does not say which, so it can be any.
    flushes: Vec<(u64, Option<u64>)>,
}

static RUNNING: Mutex<Running> = Mutex::new(Running {
    next: 0,
    flushes: Vec::new(),
});
static ENDED: Notify = Notify::const_new();

fn running() -> MutexGuard<'static, Running> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// A flush under way, until this is gone.
pub(super) struct Flushing {
    number: u64,
    dev: Option<u64>,
    is_answered: bool,
}

impl Flushing {
    pub(super) fn of(dev: Option<u64>) -> Flushing {
        let mut running = running();
        let number = running.next;
        running.next += 1;
        running.flushes.push((number, dev));
        Flushing {
            number,
            dev,
            is_answered: false,
        }
    }

    /// It has answered, and if a write failed, that is noted.
    pub(super) fn noted(mut self) {
        self.is_answered = true;
    }
}

impl Drop for Flushing {
    fn drop(&mut self) {
        if !self.is_answered {
            // Given up in the middle: nobody hears what it is told.
            super::failed_now(self.dev);
        }
        running()
            .flushes
            .retain(|(number, _)| *number != self.number);
        ENDED.notify_waiters();
    }
}

/// Whether no flush is under way at all.
pub(super) fn none() -> bool {
    running().flushes.is_empty()
}

/// Returns once the flushes of the drive `dev` that are under way now have ended,
/// and what they were told is noted. Can be given up at any time.
pub(crate) async fn others_done(dev: Option<u64>) {
    let is_it = |on: Option<u64>| on == dev || on.is_none() || dev.is_none();
    let flushes = running().flushes.clone();
    let before: Vec<u64> = flushes
        .into_iter()
        .filter_map(|(number, on)| is_it(on).then_some(number))
        .collect();
    loop {
        let ended = ENDED.notified();
        tokio::pin!(ended);
        ended.as_mut().enable();
        if !running()
            .flushes
            .iter()
            .any(|(number, _)| before.contains(number))
        {
            return;
        }
        ended.await;
    }
}

/// How long somebody still waits for flushes that are not its own, all told.
#[derive(Debug, Default)]
pub(crate) struct Patience {
    /// `None`: as long as it takes.
    left: Option<Mutex<Duration>>,
}

impl Patience {
    pub(crate) fn of(most: Duration) -> Patience {
        Patience {
            left: Some(Mutex::new(most)),
        }
    }

    pub(crate) fn left(&self) -> Option<Duration> {
        let left = self.left.as_ref()?;
        Some(*left.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(crate) fn spend(&self, waited: Duration) {
        if let Some(left) = &self.left {
            let mut left = left.lock().unwrap_or_else(|e| e.into_inner());
            *left = left.saturating_sub(waited);
        }
    }

    /// [`others_done`]; `false`: they are not, and it waits no longer. (At its end it
    /// still sees that there are none.)
    pub(crate) async fn others_done(&self, dev: Option<u64>) -> bool {
        let Some(left) = self.left() else {
            others_done(dev).await;
            return true;
        };
        let began = Instant::now();
        let are_done = tokio::time::timeout(left, others_done(dev)).await.is_ok();
        self.spend(began.elapsed());
        are_done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (Numbers no other test has. One of an unknown drive counts for all, so a
    /// test elsewhere can only make this wait longer.)
    const DEV: Option<u64> = Some(0x6e6e_0000_0001);
    const OTHER: Option<u64> = Some(0x6e6e_0000_0002);

    async fn waits(dev: Option<u64>) -> bool {
        let wait = tokio::time::timeout(Duration::from_millis(100), others_done(dev));
        wait.await.is_err()
    }

    #[tokio::test]
    async fn only_the_flushes_of_a_drive_that_began_before_are_waited_for() {
        let first = Flushing::of(DEV);
        assert!(waits(DEV).await);
        assert!(!waits(OTHER).await);
        let waiting = tokio::spawn(others_done(DEV));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let second = Flushing::of(DEV);
        assert!(!waiting.is_finished());
        first.noted();
        let waited = tokio::time::timeout(Duration::from_secs(20), waiting);
        waited.await.expect("the second began later").unwrap();
        assert!(waits(DEV).await);
        second.noted();
        assert!(!waits(DEV).await);
    }

    #[tokio::test]
    async fn patience_ends_once_for_all_and_only_where_there_is_something_to_wait_for() {
        let patience = Patience::of(Duration::from_millis(150));
        assert!(patience.others_done(DEV).await);
        let flush = Flushing::of(DEV);
        let began = Instant::now();
        assert!(!patience.others_done(DEV).await);
        assert!(!patience.others_done(DEV).await);
        assert!(began.elapsed() < Duration::from_secs(10));
        assert_eq!(patience.left(), Some(Duration::ZERO));
        assert!(patience.others_done(OTHER).await);
        flush.noted();
        assert!(patience.others_done(DEV).await);
    }

    #[tokio::test]
    async fn a_flush_that_was_given_up_counts_as_failed() {
        let before = super::super::now();
        Flushing::of(DEV).noted();
        assert!(!super::super::failed_since(DEV, before));
        drop(Flushing::of(DEV));
        assert!(super::super::failed_since(DEV, before));
        assert!(!waits(DEV).await);
    }
}
