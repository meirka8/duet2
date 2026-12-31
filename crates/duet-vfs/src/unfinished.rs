// SPDX-License-Identifier: MIT
//! The files a running job of this process has not finished yet.
//!
//! A copy is written beside its destination under a `.duet-partial-*` name and
//! renamed once it is whole. While the job runs (it may wait for an answer for
//! an hour) that file is nobody's business: a list that shows it invites the
//! user to select or delete it. Once the job is over, or if Duet was killed, the
//! same file is a leftover that the user has to be able to find. The name alone
//! doesn't tell the two apart, so a job says here which names it is using
//! ([`in_use`]), and what makes lists for the user asks ([`is_in_use`]).
//!
//! `FileSystem::read_dir` goes on showing them: to delete or move the folder,
//! or to clean up after a job, one has to know what is in it.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

/// How the names of unfinished files begin.
const PREFIX: &str = ".duet-partial-";

/// What is behind the private name of a file whose rename is being finished
/// (`local::norepl`).
const SET_ASIDE: &str = ".renamed";

static IN_USE: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

fn names() -> MutexGuard<'static, HashSet<String>> {
    IN_USE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// For as long as it lives, a job uses the name ([`in_use`]).
#[derive(Debug)]
#[must_use = "the name is in use for as long as this lives"]
pub struct InUse(String);

impl Drop for InUse {
    fn drop(&mut self) {
        names().remove(&self.0);
    }
}

/// Says that a running job uses the file name `name`, which no other job or
/// attempt has. To be said before the file is made, so that no list has it.
pub fn in_use(name: &str) -> InUse {
    names().insert(name.to_string());
    InUse(name.to_string())
}

/// Whether a running job of this process uses a file of this name, or one that
/// was made from it (`local::pathutil::partial_sibling_name`): what is written
/// with a buffer has such a prefix of its own before the job's name, and so has a
/// file whose rename is being finished.
pub fn is_in_use(name: impl AsRef<[u8]>) -> bool {
    let name = name.as_ref();
    if !name.starts_with(PREFIX.as_bytes()) {
        return false;
    }
    let Ok(name) = std::str::from_utf8(name) else {
        return false;
    };
    let names = names();
    let is_used = |name: &str| names.contains(name);
    // Written with a buffer.
    let is_written = |name: &str| is_used(name) || made_from(name).is_some_and(is_used);
    is_written(name)
        || made_from(name)
            .and_then(|name| name.strip_suffix(SET_ASIDE))
            .is_some_and(is_written)
}

/// The name that `local::pathutil::partial_sibling_name` made `name` from.
fn made_from(name: &str) -> Option<&str> {
    let (random, from) = name.strip_prefix(PREFIX)?.split_once('-')?;
    let is_random = random.len() == 16 && random.bytes().all(|b| b.is_ascii_hexdigit());
    is_random.then_some(from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_in_use_until_the_job_is_done_with_it() {
        let name = ".duet-partial-1-2-3-a.txt";
        let made = |name: &str| {
            let made = crate::local::partial_sibling_name(name.as_ref());
            made.into_string().unwrap()
        };
        let around = made(name);
        let aside = format!("{}.renamed", made(name));
        let around_aside = format!("{}.renamed", made(&around));
        let ends_so = ".duet-partial-1-2-4-a.renamed";
        assert!(!is_in_use(name));
        let used = in_use(name);
        let other = in_use(ends_so);
        for name in [name, &around, &aside, &around_aside, ends_so] {
            assert!(is_in_use(name), "{name}");
        }
        for name in [
            "a.txt",
            ".duet-partial-1-2-3-b.txt",
            "x.duet-partial-1-2-3-a.txt",
            // Names somebody else could give.
            ".duet-partial-anything.duet-partial-1-2-3-a.txt",
            ".duet-partial-00ff-.duet-partial-1-2-3-a.txt",
            ".duet-partial-1-2-3-a.txt.renamed",
        ] {
            assert!(!is_in_use(name), "{name}");
        }
        assert!(!is_in_use(b".duet-partial-\xff"));
        drop((used, other));
        for name in [name, &around, &aside, &around_aside, ends_so] {
            assert!(!is_in_use(name), "{name}");
        }
    }
}
