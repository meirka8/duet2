// SPDX-License-Identifier: MIT
//! Making the AES key from the password where nobody has to wait for it.
//!
//! The archive says how often the password is hashed for its key, up to
//! 2^24 times, which takes seconds with a long password. The decoder does it
//! in one go. So it is done here first, on a thread of its own that a caller
//! who gives up leaves behind, and that quitting the program does not wait
//! for either. The password keeps the key, and its clones share it: the
//! decoder finds it there. Only [`MOST_AT_ONCE`] are made at a time, those
//! nobody waits for any more included.

use std::collections::VecDeque;
use std::io::Cursor;
use std::ops::Deref;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sevenz_rust2::{Archive, BlockDecoder, Coder, Password};

use super::parse::empty_archive_of;

/// How often a caller waiting for a key is asked whether it still does.
const PATIENCE: Duration = Duration::from_millis(20);

/// 7-Zip's highest work factor; the decoder refuses more.
const MAX_POWER: u8 = 24;

/// Up to this one nobody has to wait for it: a few milliseconds.
const QUICK_POWER: u8 = 12;

/// Each of them has a processor to itself, for up to a minute.
const MOST_AT_ONCE: usize = 2;

/// As many as a [`Password`] keeps, the oldest going first. So every key it
/// makes has to be entered here, or this one would think it still has those
/// that are gone: they would be made anew by the decoder, which nothing stops.
const KEYS_KEPT: usize = 16;

/// The keys being made, of all archives.
static UNDER_WAY: Places = Places(AtomicUsize::new(0));

struct Places(AtomicUsize);

/// One of [`MOST_AT_ONCE`], until dropped.
struct Place(&'static Places);

impl Places {
    fn take(&'static self) -> Option<Place> {
        let one_more = |taken| (taken < MOST_AT_ONCE).then_some(taken + 1);
        let taken = self
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, one_more);
        taken.is_ok().then(|| Place(self))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A password that knows which keys it holds: to use one again nobody has to
/// wait until others are made.
#[derive(Clone, Default)]
pub(super) struct KeyedPassword {
    password: Password,
    made: Arc<Mutex<VecDeque<KeyRecipe>>>,
}

impl From<Password> for KeyedPassword {
    fn from(password: Password) -> Self {
        KeyedPassword {
            password,
            made: Arc::default(),
        }
    }
}

impl Deref for KeyedPassword {
    type Target = Password;

    fn deref(&self) -> &Password {
        &self.password
    }
}

impl KeyedPassword {
    fn holds(&self, recipe: &KeyRecipe) -> bool {
        let made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        made.contains(recipe)
    }

    /// Makes the key and keeps it.
    fn make(&self, recipe: &KeyRecipe) {
        recipe.derive(&self.password);
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if !made.contains(recipe) {
            if made.len() == KEYS_KEPT {
                made.pop_front();
            }
            made.push_back(recipe.clone());
        }
    }
}

/// What a key is made from, besides the password.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct KeyRecipe {
    /// The password is hashed 2^`power` times.
    power: u8,
    salt: Box<[u8]>,
}

impl KeyRecipe {
    /// That of an AES coder.
    pub(super) fn of(coder: &Coder) -> KeyRecipe {
        let p = coder.properties();
        let (a, b) = (
            p.first().copied().unwrap_or(0),
            p.get(1).copied().unwrap_or(0),
        );
        let salt = usize::from(a >> 7) + usize::from(b >> 4);
        KeyRecipe {
            power: a & 0x3f,
            salt: p.get(2..2 + salt).unwrap_or_default().into(),
        }
    }

    /// Makes `password` hold its key. `false` if `cancelled` said so before
    /// it was there. Blocking.
    pub(super) fn prepare(&self, password: &KeyedPassword, cancelled: &dyn Fn() -> bool) -> bool {
        self.prepare_in(&UNDER_WAY, password, cancelled)
    }

    fn prepare_in(
        &self,
        places: &'static Places,
        password: &KeyedPassword,
        cancelled: &dyn Fn() -> bool,
    ) -> bool {
        // More is refused, and nothing is hashed for a raw key.
        if password.is_empty() || self.power > MAX_POWER {
            return true;
        }
        if self.power <= QUICK_POWER {
            if !password.holds(self) {
                password.make(self);
            }
            return true;
        }
        let place = loop {
            if password.holds(self) {
                return true;
            }
            if cancelled() {
                return false;
            }
            match places.take() {
                Some(place) => break place,
                None => std::thread::sleep(PATIENCE),
            }
        };
        let (done, wait) = channel::<()>();
        let (recipe, keeper) = (self.clone(), password.clone());
        let started = std::thread::Builder::new()
            .name("duet-7z-key".into())
            .spawn(move || {
                // The place is free before anyone hears that it is done.
                let _done = done;
                let _place = place;
                keeper.make(&recipe);
            });
        if started.is_err() {
            // No thread to be had: it is waited for, then.
            password.make(self);
            return true;
        }
        loop {
            if cancelled() {
                return false;
            }
            match wait.recv_timeout(PATIENCE) {
                Err(RecvTimeoutError::Timeout) => {}
                _ => return true,
            }
        }
    }

    /// Opens an archive of one block that has this recipe and holds nothing.
    /// That is all the decoder lets one ask of it.
    fn derive(&self, password: &Password) {
        let Some(archive) = self.archive() else {
            return;
        };
        let mut data = Cursor::new([0u8; 48]);
        let _ = BlockDecoder::new(1, 0, &archive, password, &mut data)
            .for_each_entries(&mut |_, _| Ok(false));
    }

    fn archive(&self) -> Option<Archive> {
        let salt = self.salt.len();
        let sizes = u8::try_from(salt.saturating_sub(1)).ok()? << 4;
        let mut coder = vec![self.power | (u8::from(salt > 0) << 7), sizes];
        coder.extend(&self.salt);
        empty_archive_of(&coder)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::Instant;

    use super::*;

    fn recipe(power: u8, salt: &[u8]) -> KeyRecipe {
        KeyRecipe {
            power,
            salt: salt.into(),
        }
    }

    /// The key is where the decoder looks for it: the second time takes no
    /// time.
    #[test]
    fn the_password_keeps_its_key() {
        for salt in [&b""[..], b"s", b"sixteen bytes ok"] {
            let recipe = recipe(20, salt);
            let archive = recipe.archive().expect("the archive parses");
            assert_eq!(KeyRecipe::of(&archive.blocks[0].coders[0]), recipe);
            let password = KeyedPassword::from(Password::new("a password"));
            let start = Instant::now();
            assert!(recipe.prepare(&password.clone(), &|| false));
            let first = start.elapsed();
            let start = Instant::now();
            recipe.derive(&password);
            let second = start.elapsed();
            assert!(second * 5 < first, "{salt:?}: {first:?}, then {second:?}");
        }
    }

    #[test]
    fn nobody_waits_for_a_key_that_is_not_wanted() {
        let password = Password::new(&"w".repeat(512)).into();
        let asked = Cell::new(0);
        let start = Instant::now();
        let ready = recipe(24, b"").prepare(&password, &|| {
            asked.set(asked.get() + 1);
            asked.get() > 3
        });
        assert!(!ready);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// Those given up go on; no more than the most at once, and who waits for
    /// a place can still give up. A key that is there needs none.
    #[test]
    fn only_so_many_keys_are_made_at_once() {
        static PLACES: Places = Places(AtomicUsize::new(0));
        let long = || KeyedPassword::from(Password::new(&"w".repeat(512)));
        let taken = || PLACES.0.load(Ordering::Acquire);
        let ready = KeyedPassword::from(Password::new("a password"));
        assert!(recipe(14, b"").prepare_in(&PLACES, &ready, &|| false));
        assert_eq!(taken(), 0);
        let start = Instant::now();
        for given_up in 1..=6 {
            let asked = Cell::new(0);
            let made = recipe(24, b"").prepare_in(&PLACES, &long(), &|| {
                asked.set(asked.get() + 1);
                asked.get() > 4
            });
            assert!(!made);
            assert_eq!(asked.get(), 5);
            assert_eq!(taken(), given_up.min(MOST_AT_ONCE));
        }
        assert!(recipe(14, b"").prepare_in(&PLACES, &ready, &|| false));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "none was waited for"
        );
    }

    /// The password keeps so many keys: those made in no time push out one
    /// that takes long, which is then known to be gone, and not left to the
    /// decoder.
    #[test]
    fn quick_keys_push_out_a_dear_one_knowingly() {
        let password = KeyedPassword::from(Password::new("a password"));
        // As the decoder does after it.
        let used = |recipe: &KeyRecipe| {
            assert!(recipe.prepare(&password, &|| false));
            let start = Instant::now();
            recipe.derive(&password);
            start.elapsed()
        };
        let dear = recipe(20, b"");
        let start = Instant::now();
        used(&dear);
        let making = start.elapsed();
        for salt in 0..KEYS_KEPT as u8 {
            assert!(password.holds(&dear), "{salt}");
            used(&recipe(4, &[salt]));
        }
        assert!(!password.holds(&dear));
        let decoder = used(&dear);
        assert!(decoder * 5 < making, "{decoder:?} of {making:?}");
        // One that is still there does not count as another.
        used(&recipe(4, &[9]));
        used(&recipe(4, &[9]));
        assert!(password.holds(&dear) && password.holds(&recipe(4, &[1])));
    }

    /// One who waits for a place gets it once there is one.
    #[test]
    fn a_place_let_go_of_is_taken() {
        static PLACES: Places = Places(AtomicUsize::new(0));
        let held: Vec<Place> = std::iter::from_fn(|| PLACES.take()).collect();
        assert_eq!(held.len(), MOST_AT_ONCE);
        let held = Cell::new(Some(held));
        let asked = Cell::new(0);
        let password = Password::new("a password").into();
        assert!(recipe(14, b"").prepare_in(&PLACES, &password, &|| {
            asked.set(asked.get() + 1);
            if asked.get() == 3 {
                held.take();
            }
            false
        }));
        assert!(asked.get() >= 3);
        assert_eq!(PLACES.0.load(Ordering::Acquire), 0);
    }
}
