// SPDX-License-Identifier: MIT
//! Calls nobody waits for any more. A drive can take its time over one, or never
//! answer, and by the time it does something else can be at the path the call was for:
//! a file the user has made since. So whoever gives a call up says so here, and a
//! backend that takes several steps asks before each ([`go_on`]).

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use duet_types::{ErrorKind, Result, VPath, VfsError};

tokio::task_local! {
    static IS_GIVEN_UP: Arc<AtomicBool>;
}

/// `work`, the calls of which may do nothing more once `is_given_up` is set.
pub fn until_given_up<F: Future>(
    is_given_up: Arc<AtomicBool>,
    work: F,
) -> impl Future<Output = F::Output> {
    IS_GIVEN_UP.scope(is_given_up, work)
}

/// Asked before each step of a call for `path`.
///
/// # Errors
/// `Fatal` if the call was given up ([`until_given_up`]).
pub fn go_on(path: &VPath) -> Result<()> {
    let is_given_up = IS_GIVEN_UP.try_with(|given_up| given_up.load(Ordering::SeqCst));
    match is_given_up {
        Ok(true) => Err(Box::new(
            VfsError::new(ErrorKind::Fatal, "nobody waits for this any more")
                .with_path(path.clone()),
        )),
        _ => Ok(()),
    }
}
