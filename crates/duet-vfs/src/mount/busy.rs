// SPDX-License-Identifier: MIT
//! Work on a container that no lease shows yet: opens on their way and
//! checks whether a mount is still current.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use duet_types::MountId;
use tokio::sync::Notify;

/// The opens and checks of one container under way, as
/// [`super::MountTable::busy`] reports them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusyMount {
    pub id: MountId,
    /// Opens in progress, those waiting for another one's parse included.
    pub opens: usize,
    /// `is_current` / `refresh` calls in progress.
    pub checks: usize,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Work {
    Open,
    Check,
}

#[derive(Debug, Default)]
pub(super) struct Busy {
    counts: Mutex<HashMap<MountId, [usize; 2]>>,
    ended: Notify,
}

impl Busy {
    pub(super) fn begin(self: &Arc<Self>, id: &MountId, work: Work) -> BusyGuard {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        counts.entry(id.clone()).or_default()[work as usize] += 1;
        BusyGuard(Arc::new(Counted {
            busy: self.clone(),
            id: id.clone(),
            work,
        }))
    }

    pub(super) fn list(&self) -> Vec<BusyMount> {
        let counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let all = counts.iter().map(|(id, &[opens, checks])| BusyMount {
            id: id.clone(),
            opens,
            checks,
        });
        all.collect()
    }

    pub(super) async fn idle(&self, on: impl Fn(&MountId) -> bool) {
        loop {
            let mut ended = std::pin::pin!(self.ended.notified());
            // Listening before looking, or an end in between is missed.
            ended.as_mut().enable();
            if !self.list().iter().any(|b| on(&b.id)) {
                return;
            }
            ended.await;
        }
    }
}

struct Counted {
    busy: Arc<Busy>,
    id: MountId,
    work: Work,
}

impl Drop for Counted {
    fn drop(&mut self) {
        {
            let counts = &self.busy.counts;
            let mut counts = counts.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(n) = counts.get_mut(&self.id) {
                n[self.work as usize] -= 1;
                if *n == [0, 0] {
                    counts.remove(&self.id);
                }
            }
        }
        self.busy.ended.notify_waiters();
    }
}

/// Counts one open or check until the last clone is dropped. A parse on the
/// blocking pool keeps a clone, because it goes on reading the container
/// for a moment after its open was abandoned.
#[derive(Clone)]
pub struct BusyGuard(#[allow(dead_code, reason = "held for its Drop")] Arc<Counted>);
