// SPDX-License-Identifier: MIT
//! Which key press is an answer.
//!
//! A question, a list or a warning can come up between two keys, and the
//! second one of a double press, or the repeats of a key still held down, are
//! for what was there before. So there is one [`Pause`] for all of them: from
//! the frame that shows the new thing to its end nothing is an answer, nor for
//! [`ENTER_HELD`] after that, and a repeat never is.
//!
//! What counts is when a key is handled, as gpui does not say when it was
//! pressed. In between lies at most the frame that was being drawn then, so
//! the time that frames take is not part of the [`ENTER_HELD`]: a key pressed
//! too early and handled after a slow frame is still too early. With a limit
//! ([`LONGEST`]), or a machine that does nothing but draw would never take one.
//!
//! Used by whatever acts on a single key and cannot be taken back: the delete
//! and the attributes dialog, a job's question, the interrupted jobs, the
//! report of a job, the trash ("Press D again"), a dialog that says why there
//! is no job, the start of a program by Enter on a file, the answer to a
//! command, the list of the jobs, and [`crate::workspace`]'s layers for all
//! that lies below something that closed.

use std::time::{Duration, Instant};

use gpui::{App, Context, Global};

/// How long the user has at least to see what is asked.
pub(crate) const ENTER_HELD: Duration = Duration::from_millis(300);

/// A pause is over this long after the frame that showed the new thing,
/// however much is drawn.
const LONGEST: Duration = Duration::from_millis(1500);

/// When the frame that is being drawn began.
#[derive(Default)]
struct FrameBegan(Option<Instant>);

impl Global for FrameBegan {}

/// The window begins to draw.
pub(crate) fn frame_begins(cx: &mut App) {
    let now = cx.background_executor().now();
    cx.default_global::<FrameBegan>().0 = Some(now);
}

/// By default there is nothing new to see.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Pause(State);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    None,
    /// Not on the screen yet.
    ToBeDrawn,
    /// A frame is being drawn: the first one, or one more (then with the
    /// latest end), with so much time left.
    BeingDrawn(Duration, Option<Instant>),
    Until {
        end: Instant,
        latest: Instant,
    },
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
            State::ToBeDrawn | State::BeingDrawn(..) => false,
            State::Until { end, .. } => cx.background_executor().now() >= end,
        }
    }

    /// Whether the key being handled was pressed, and for this: it is over,
    /// and the key is no repeat.
    pub(crate) fn takes_a_press(self, cx: &App) -> bool {
        self.is_over(cx) && !duet_widgets::compat::key_is_held(cx)
    }

    /// `owner` is being drawn: the time of its pause begins, or goes on, after
    /// this frame, however long that takes.
    pub(crate) fn drawn<T: 'static>(
        owner: &mut T,
        pause: fn(&mut T) -> &mut Pause,
        cx: &mut Context<T>,
    ) {
        let drawing = match pause(owner).0 {
            State::None | State::BeingDrawn(..) => return,
            State::ToBeDrawn => State::BeingDrawn(ENTER_HELD, None),
            State::Until { end, latest } => {
                let now = cx.background_executor().now();
                let began = cx.try_global::<FrameBegan>().and_then(|began| began.0);
                let left = end.saturating_duration_since(began.map_or(now, |at| at.min(now)));
                if left.is_zero() {
                    pause(owner).0 = State::None;
                    return;
                }
                State::BeingDrawn(left, Some(latest))
            }
        };
        pause(owner).0 = drawing;
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |this, cx| {
                let now = cx.background_executor().now();
                let pause = pause(this);
                // Unless it has begun anew.
                if pause.0 == drawing
                    && let State::BeingDrawn(left, latest) = drawing
                {
                    let latest = latest.unwrap_or(now + LONGEST);
                    let end = (now + left).min(latest);
                    pause.0 = State::Until { end, latest };
                }
            });
        })
        .detach();
    }
}
