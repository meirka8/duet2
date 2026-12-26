// SPDX-License-Identifier: MIT
//! Making the AES key from the password where nobody has to wait for it.
//!
//! The archive says how often the password is hashed for its key, up to
//! 2^24 times, which takes seconds with a long password. The decoder does it
//! in one go. So it is done here first, on a thread of its own that a caller
//! who gives up leaves behind, and that quitting the program does not wait
//! for either. The password keeps the key, and its clones share it: the
//! decoder finds it there.

use std::io::Cursor;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use sevenz_rust2::{Archive, BlockDecoder, Coder, Password};

use super::parse::empty_archive_of;

/// How often a caller waiting for a key is asked whether it still does.
const PATIENCE: Duration = Duration::from_millis(20);

/// 7-Zip's highest work factor; the decoder refuses more.
const MAX_POWER: u8 = 24;

/// Up to this one the decoder may as well do it itself: a few milliseconds.
const QUICK_POWER: u8 = 12;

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
    pub(super) fn prepare(&self, password: &Password, cancelled: &dyn Fn() -> bool) -> bool {
        if password.is_empty() || !(QUICK_POWER + 1..=MAX_POWER).contains(&self.power) {
            return true;
        }
        let (done, wait) = channel::<()>();
        let (recipe, password) = (self.clone(), password.clone());
        let started = std::thread::Builder::new()
            .name("duet-7z-key".into())
            .spawn(move || {
                let _done = done;
                recipe.derive(&password);
            });
        if started.is_err() {
            // The decoder makes it itself, then.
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
            let password = Password::new("a password");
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
        let password = Password::new(&"w".repeat(512));
        let asked = Cell::new(0);
        let start = Instant::now();
        let ready = recipe(24, b"").prepare(&password, &|| {
            asked.set(asked.get() + 1);
            asked.get() > 3
        });
        assert!(!ready);
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
