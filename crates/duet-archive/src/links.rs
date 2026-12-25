// SPDX-License-Identifier: MIT
//! Hard links: which earlier file a member means.
//!
//! Names are compared the way the index will have them, so `./a` and `d//a`
//! mean what `a` and `d/a` do, and a name the index refuses leads nowhere.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};

use duet_types::Result;

use crate::index::IndexBuilder;
use crate::limits::ArchiveLimits;
use crate::member::{MemberPath, NameOptions};

/// The files of an archive so far, by path, each with what `T` keeps of it.
pub(crate) struct Links<T> {
    names: NameOptions,
    limits: ArchiveLimits,
    /// A path's identity is two independently keyed hashes of its normalised
    /// components: a collision needs both to collide, and the keys are
    /// random per archive, so it cannot be crafted.
    keys: (RandomState, RandomState),
    files: HashMap<(u64, u64), T>,
}

impl<T> Links<T> {
    /// With the options and limits of the index being built.
    pub(crate) fn new(names: NameOptions, limits: ArchiveLimits) -> Self {
        Links {
            names,
            limits,
            keys: Default::default(),
            files: HashMap::new(),
        }
    }

    fn key(&self, name: &[u8]) -> Option<(u64, u64)> {
        let path = MemberPath::parse(name, &self.names, &self.limits).ok()?;
        Some((
            self.keys.0.hash_one(path.components()),
            self.keys.1.hash_one(path.components()),
        ))
    }

    /// Records a file for later links to it, in place of an earlier one of
    /// that name. A name the index refuses is not recorded. The memory it
    /// takes is charged to `out`.
    pub(crate) fn remember<L>(
        &mut self,
        name: &[u8],
        file: T,
        out: &mut IndexBuilder<L>,
    ) -> Result<()> {
        let Some(key) = self.key(name) else {
            return Ok(());
        };
        let had = self.files.capacity();
        if self.files.len() == had {
            // While it moves there are two tables.
            let more = had.max(64);
            out.hold_more(Self::table(had + more))?;
            self.files.reserve(more);
            out.hold_less(Self::table(had));
        }
        self.files.insert(key, file);
        Ok(())
    }

    /// The memory of a table with room for `files`: at most 7 of 8 places
    /// are taken, and their number is a power of two.
    fn table(files: usize) -> u64 {
        if files == 0 {
            return 0;
        }
        let places = (files as u64 * 8 / 7).next_power_of_two();
        places * (size_of::<((u64, u64), T)>() as u64 + 1)
    }

    /// The file `target` means.
    pub(crate) fn find(&self, target: &[u8]) -> Option<&T> {
        self.files.get(&self.key(target)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_compared_as_the_index_has_them() {
        let (names, limits) = (NameOptions::UNIX, ArchiveLimits::DEFAULT);
        let mut out: IndexBuilder<()> = IndexBuilder::new(limits, names, 0);
        let mut links = Links::new(names, limits);
        for (name, n) in [(&b"./d//a"[..], 1), (b"../up", 2), (b"/abs", 3)] {
            links.remember(name, n, &mut out).unwrap();
        }
        for name in [&b"d/a"[..], b"d/./a", b"./d/a"] {
            assert_eq!(links.find(name), Some(&1));
        }
        for name in [&b"../up"[..], b"/abs", b"up", b"abs", b"d", b"a", b""] {
            assert_eq!(links.find(name), None);
        }
        links.remember(b"d/a", 4, &mut out).unwrap();
        assert_eq!(links.find(b"./d//a"), Some(&4));
    }
}
