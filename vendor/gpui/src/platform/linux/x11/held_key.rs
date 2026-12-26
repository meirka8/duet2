//! DUET PATCH (key repeats): whether a key press is a repeat of a key held
//! down. The X server does not say. It repeats a key as a release and a press
//! at the same time, or, for a client that asked for it (and through some
//! remote desktops), as presses alone.
//!
//! No dependencies: `duet-widgets` includes this file for its tests.

/// A key code and the server's time in milliseconds, which wraps around.
type Key = u8;
type Time = u32;

/// A press this soon after the key's release repeats it. Remote desktops send
/// the two one after the other; nobody lifts a finger and presses again so
/// quickly.
const TOO_SOON: Time = 40;

/// A press this soon after the last one, with no release in between, repeats
/// it. Later, the release was lost: it went to another window. The first
/// repeat comes after 660 ms by default.
const STILL_DOWN: Time = 1000;

/// The key pressed last. Kept when the window loses the keyboard: the key may
/// be down all along.
#[derive(Default)]
pub(crate) struct HeldKey {
    last: Option<Press>,
    /// Presses still to come that the server made: [`Self::will_repeat`].
    repeats: Vec<(Key, Time)>,
}

struct Press {
    key: Key,
    pressed: Time,
    released: Option<Time>,
}

impl HeldKey {
    /// The press of `key` at `now`, which is not handled yet, came with a
    /// release that is not going to be: only the server does that, however
    /// long the key was down before.
    pub(crate) fn will_repeat(&mut self, key: Key, now: Time) {
        let recent = |&(_, at): &(Key, Time)| now.wrapping_sub(at) <= STILL_DOWN;
        self.repeats.retain(recent);
        self.repeats.push((key, now));
    }

    /// Whether this press is a repeat.
    pub(crate) fn press(&mut self, key: Key, now: Time) -> bool {
        // Times can be out of order by a little.
        let within = |then: Time, limit| {
            let since = now.wrapping_sub(then);
            since <= limit || since > Time::MAX / 2
        };
        let known = self.repeats.iter().position(|&it| it == (key, now));
        let known = known.map(|ix| self.repeats.swap_remove(ix)).is_some();
        let is_held = known
            || self.last.as_ref().is_some_and(|last| {
                last.key == key
                    && match last.released {
                        Some(at) => within(at, TOO_SOON),
                        None => within(last.pressed, STILL_DOWN),
                    }
            });
        self.last = Some(Press {
            key,
            pressed: now,
            released: None,
        });
        is_held
    }

    pub(crate) fn release(&mut self, key: Key, now: Time) {
        if let Some(last) = &mut self.last
            && last.key == key
        {
            last.released = Some(now);
        }
    }
}

/// Puts `release` off until the next event shows whether it is the first half
/// of a repeat. Only the last release can be: the one that waited so far is an
/// event of its own (two keys of a chord let go of at once).
pub(crate) fn put_off<E>(waiting: &mut Option<E>, release: E, events: &mut Vec<E>) {
    events.extend(waiting.replace(release));
}
