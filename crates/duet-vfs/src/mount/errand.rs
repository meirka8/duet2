// SPDX-License-Identifier: MIT
//! Work on the blocking pool that can be left behind.
//!
//! A drive that has gone away can keep a read, an open or even a close
//! waiting for ever, and nothing can call back a thread that waits in the
//! kernel. So a job lets such a thread do it and, once cancelled, goes on
//! without it. What the thread still holds is its own: a file, never a
//! lease on a mount. It is counted, and with [`MOST_LEFT_BEHIND`] of them
//! nothing more is begun until one comes back, or a dead drive would take
//! one thread of the pool after the other from everybody else.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Far less than the pool's 512 threads, far more than drives die in a day.
const MOST_LEFT_BEHIND: usize = 32;

/// Until then a thread is on its way back, and does not count.
const STUCK_AFTER: Duration = Duration::from_secs(1);

/// The threads at work that nobody waits for any more, in this process, and
/// since when.
static LEFT_BEHIND: Mutex<Vec<(Arc<AtomicU8>, Instant)>> = Mutex::new(Vec::new());

fn left_behind() -> MutexGuard<'static, Vec<(Arc<AtomicU8>, Instant)>> {
    LEFT_BEHIND.lock().unwrap_or_else(PoisonError::into_inner)
}

const UNDER_WAY: u8 = 0;
const LEFT: u8 = 1;
const OVER: u8 = 2;

/// Held by who waits for work on the blocking pool. Dropped before the work
/// is over, it leaves it behind.
pub struct Waiting(Arc<AtomicU8>);

/// Held by the work itself, until it is over.
pub struct Working(Arc<AtomicU8>);

/// For work that is about to be handed to the blocking pool. A reader that
/// does so by itself takes part in the count with this.
///
/// # Errors
/// `TimedOut` if too many threads were left behind and none came back.
pub fn set_out() -> io::Result<(Waiting, Working)> {
    if !is_room(&left_behind(), Instant::now()) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "a drive that archives were read from does not answer, and too many reads wait for \
             it already",
        ));
    }
    Ok(uncounted())
}

fn is_room(left: &[(Arc<AtomicU8>, Instant)], now: Instant) -> bool {
    let stuck = |since: &Instant| now.saturating_duration_since(*since) >= STUCK_AFTER;
    left.len() < MOST_LEFT_BEHIND
        || left.iter().filter(|(_, since)| stuck(since)).count() < MOST_LEFT_BEHIND
}

fn uncounted() -> (Waiting, Working) {
    let state = Arc::new(AtomicU8::new(UNDER_WAY));
    (Waiting(state.clone()), Working(state))
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if self.0.load(Ordering::SeqCst) == OVER {
            return;
        }
        // The work looks for its entry only once it finds `LEFT`, and has to
        // wait for the lock then.
        let mut left = left_behind();
        if self.0.swap(LEFT, Ordering::SeqCst) == UNDER_WAY {
            left.push((self.0.clone(), Instant::now()));
        }
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        if self.0.swap(OVER, Ordering::SeqCst) == LEFT {
            left_behind().retain(|(it, _)| !Arc::ptr_eq(it, &self.0));
        }
    }
}

/// Work under way. Dropped, it is told to stop, which it does unless it
/// waits in the kernel; what it yields is dropped where it is.
pub(super) struct Errand<T> {
    task: JoinHandle<(Option<T>, Working)>,
    _stop: oneshot::Sender<()>,
    _waiting: Waiting,
}

impl<T: Send + 'static> Errand<T> {
    /// Runs `work`, for which there is room ([`set_out`]), on a thread of the blocking pool, which may block in it.
    pub(super) fn start(
        handle: &Handle,
        (waiting, working): (Waiting, Working),
        work: impl Future<Output = T> + Send + 'static,
    ) -> Errand<T> {
        let (stop, stopped) = oneshot::channel::<()>();
        let runtime = handle.clone();
        let task = handle.spawn_blocking(move || {
            let done = runtime.block_on(async move {
                let (mut stopped, mut work) = (stopped, std::pin::pin!(work));
                std::future::poll_fn(|cx| match Pin::new(&mut stopped).poll(cx) {
                    Poll::Ready(_) => Poll::Ready(None),
                    Poll::Pending => work.as_mut().poll(cx).map(Some),
                })
                .await
            });
            // If nobody waits, `done` is dropped by this thread too, and
            // first: closing a file can take as long as reading it.
            (done, working)
        });
        Errand {
            task,
            _stop: stop,
            _waiting: waiting,
        }
    }
}

impl<T> Future for Errand<T> {
    type Output = io::Result<T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<T>> {
        Pin::new(&mut self.task).poll(cx).map(|done| match done {
            Ok((Some(done), _)) => Ok(done),
            Ok((None, _)) => unreachable!("it is only told to stop when it is dropped"),
            Err(e) => Err(not_read(e)),
        })
    }
}

/// The error of a file whose reader, a task, did not end well. A panic in it is the
/// file's and not the job's end: others may be fine. What it said is left out, as it can
/// have names out of the archive.
pub fn not_read(e: tokio::task::JoinError) -> io::Error {
    io::Error::other(why_not_read(&e))
}

/// The text of [`not_read`], for an error of another type.
pub fn why_not_read(e: &tokio::task::JoinError) -> &'static str {
    match e.is_panic() {
        true => "a mistake in Duet ended the reading of this archive",
        false => "the reading of this archive was ended",
    }
}

/// Drops `it`, files that may be on a drive that does not answer, on a
/// thread nobody waits for.
pub(super) fn drop_elsewhere(handle: &Handle, it: impl Send + 'static) {
    let (_, working) = uncounted();
    handle.spawn_blocking(move || {
        let _working = working;
        drop(it);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_that_do_not_come_back_are_bounded() {
        let begun = Instant::now();
        let left = |n: usize| vec![(Arc::new(AtomicU8::new(LEFT)), begun); n];
        let later = begun + STUCK_AFTER;
        assert!(is_room(&left(MOST_LEFT_BEHIND - 1), later));
        assert!(!is_room(&left(MOST_LEFT_BEHIND), later));
        // Any number may be on their way back.
        assert!(is_room(&left(10 * MOST_LEFT_BEHIND), begun));
    }

    #[test]
    fn only_work_that_is_left_is_counted_and_until_it_is_over() {
        let counted = |it: &Arc<AtomicU8>| left_behind().iter().any(|(l, _)| Arc::ptr_eq(l, it));
        let (waiting, working) = set_out().unwrap();
        let it = waiting.0.clone();
        drop(working);
        drop(waiting);
        assert!(!counted(&it));

        let (waiting, working) = set_out().unwrap();
        let it = waiting.0.clone();
        assert!(!counted(&it));
        drop(waiting);
        assert!(counted(&it));
        drop(working);
        assert!(!counted(&it));
    }
}
