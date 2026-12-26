// SPDX-License-Identifier: MIT
//! Files whose data have a place ([`FileSystem::read_locality`]: members of
//! archives) are read one after another, in the plan's order, which is that of
//! their data: out of a solid block any other order, or two at once, would
//! unpack what lies before them again and again (T-6.1.10).
//!
//! One order for each mount, beside the slots of a batch
//! ([`CopyLane`](super::CopyLane)). It ends with the reading: what comes after
//! waits for other copies (a flush of many, a group that replaces files), which
//! have to be read first.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use duet_types::MountId;
use duet_vfs::FileSystem;
use tokio::sync::Notify;

use crate::step::Step;

/// Who reads from one mount.
#[derive(Default)]
struct Order(Mutex<State>);

#[derive(Default)]
struct State {
    /// Those still to read, the first one first.
    waiting: BTreeMap<u32, Arc<Notify>>,
    /// Whose turn it is.
    reading: Option<u32>,
}

impl State {
    fn wake_next(&self) {
        if self.reading.is_none()
            && let Some(next) = self.waiting.values().next()
        {
            next.notify_one();
        }
    }
}

/// The turn of one step, which is over for good when this is dropped.
pub(super) struct Turn {
    order: Arc<Order>,
    step: u32,
    woken: Arc<Notify>,
}

impl Turn {
    fn new(order: Arc<Order>, step: u32) -> Turn {
        let woken = Arc::new(Notify::new());
        let mut state = order.0.lock().unwrap();
        state.waiting.insert(step, Arc::clone(&woken));
        drop(state);
        Turn { order, step, woken }
    }

    pub(super) fn is_held(&self) -> bool {
        self.order.0.lock().unwrap().reading == Some(self.step)
    }

    /// Waits until nobody reads and all before this step have. A step that had
    /// its turn (and starts again) goes before all that come after it.
    pub(super) async fn take(&self) {
        while !self.try_take() {
            self.woken.notified().await;
        }
    }

    fn try_take(&self) -> bool {
        let mut state = self.order.0.lock().unwrap();
        if let Some(reading) = state.reading {
            if reading != self.step {
                let woken = || Arc::clone(&self.woken);
                state.waiting.entry(self.step).or_insert_with(woken);
            }
            return reading == self.step;
        }
        if state
            .waiting
            .keys()
            .next()
            .is_some_and(|first| *first < self.step)
        {
            let woken = || Arc::clone(&self.woken);
            state.waiting.entry(self.step).or_insert_with(woken);
            return false;
        }
        state.waiting.remove(&self.step);
        state.reading = Some(self.step);
        true
    }

    /// Lets the next one read.
    pub(super) fn give_back(&self) {
        let mut state = self.order.0.lock().unwrap();
        if state.reading == Some(self.step) {
            state.reading = None;
            state.wake_next();
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.give_back();
        let mut state = self.order.0.lock().unwrap();
        // (Whoever was woken for its turn and does not take it.)
        if state.waiting.remove(&self.step).is_some() {
            state.wake_next();
        }
    }
}

/// The turns of `steps`, the first of which is number `first`; `None` for what
/// may be read at any time.
pub(super) fn turns(fs: &dyn FileSystem, first: usize, steps: &[Step]) -> Vec<Option<Turn>> {
    let mut orders: HashMap<MountId, Arc<Order>> = HashMap::new();
    let turn = |(i, step): (usize, &Step)| {
        let (Step::CopyFile { source, .. } | Step::Reflink { source, .. }) = step else {
            return None;
        };
        fs.read_locality(source)?;
        let order = orders.entry(source.mount().clone()).or_default();
        Some(Turn::new(Arc::clone(order), (first + i) as u32))
    };
    steps.iter().enumerate().map(turn).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn three() -> Vec<Turn> {
        let order = Arc::new(Order::default());
        (0..3).map(|i| Turn::new(Arc::clone(&order), i)).collect()
    }

    #[test]
    fn one_at_a_time_and_none_before_its_turn() {
        let t = three();
        assert!(!t[1].try_take());
        assert!(t[0].try_take() && t[0].is_held());
        assert!(!t[1].try_take() && !t[1].is_held());
        t[0].give_back();
        assert!(!t[2].try_take());
        assert!(t[1].try_take());
    }

    #[test]
    fn a_step_that_starts_again_goes_next() {
        let t = three();
        assert!(t[0].try_take());
        t[0].give_back();
        assert!(t[1].try_take());
        assert!(!t[0].try_take());
        t[1].give_back();
        assert!(!t[2].try_take(), "the first one waits");
        assert!(t[0].try_take());
    }

    #[test]
    fn a_step_that_is_over_holds_up_nobody() {
        // One that never read, and one that was reading.
        let mut t = three();
        drop(t.remove(0));
        assert!(t[0].try_take());
        drop(t.remove(0));
        assert!(t[0].try_take());
    }

    /// Woken, and gone before it could take its turn.
    #[tokio::test]
    async fn a_turn_that_is_not_taken_is_passed_on() {
        let mut t = three();
        assert!(t[0].try_take());
        let last = t.pop().unwrap();
        let last = tokio::spawn(async move { last.take().await });
        tokio::task::yield_now().await;
        let next = t.pop().unwrap();
        t[0].give_back();
        drop(next);
        last.await.unwrap();
    }
}
