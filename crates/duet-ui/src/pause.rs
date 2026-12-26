// SPDX-License-Identifier: MIT
//! Which key press is an answer.
//!
//! A question, a list or a warning can come up between two keys, and the
//! second one of a double press, or the repeats of a key still held down, are
//! for what was there before. So there is one [`Pause`] for all of them: from
//! the frame that shows the new thing to its end nothing is an answer, nor for
//! [`ENTER_HELD`] after that, and a repeat never is.
//!
//! Used by whatever acts on a single key and cannot be taken back: the delete
//! and the attributes dialog, a job's question, the interrupted jobs, the
//! report of a job, the trash ("Press D again"), a dialog that says why there
//! is no job, and [`crate::workspace`]'s layers for all that lies below
//! something that closed.

use std::time::{Duration, Instant};

use gpui::{App, Context};

/// How long the user has at least to see what is asked.
pub(crate) const ENTER_HELD: Duration = Duration::from_millis(300);

/// By default there is nothing new to see.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Pause(State);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    None,
    /// Not on the screen yet.
    ToBeDrawn,
    /// In the frame that is being drawn.
    BeingDrawn,
    Until(Instant),
}

impl Pause {
    /// For what has not been drawn yet. Its owner must be drawn after this
    /// ([`Self::drawn`]), or the pause never ends.
    pub(crate) fn begun() -> Self {
        Self(State::ToBeDrawn)
    }

    /// The user has had the time to see it.
    pub(crate) fn is_over(self, cx: &App) -> bool {
        match self.0 {
            State::None => true,
            State::ToBeDrawn | State::BeingDrawn => false,
            State::Until(until) => cx.background_executor().now() >= until,
        }
    }

    /// Whether the key being handled was pressed, and for this: it is over,
    /// and the key is no repeat.
    pub(crate) fn takes_a_press(self, cx: &App) -> bool {
        self.is_over(cx) && !duet_widgets::compat::key_is_held(cx)
    }

    /// `owner` is being drawn: the time of its pause begins after this frame,
    /// however long that takes. (What was pressed meanwhile is handled before.)
    pub(crate) fn drawn<T: 'static>(
        owner: &mut T,
        pause: fn(&mut T) -> &mut Pause,
        cx: &mut Context<T>,
    ) {
        if pause(owner).0 != State::ToBeDrawn {
            return;
        }
        pause(owner).0 = State::BeingDrawn;
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |this, cx| {
                let until = cx.background_executor().now() + ENTER_HELD;
                let pause = pause(this);
                // Unless it has begun anew.
                if pause.0 == State::BeingDrawn {
                    pause.0 = State::Until(until);
                }
            });
        })
        .detach();
    }
}
