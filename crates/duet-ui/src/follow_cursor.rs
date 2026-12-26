// SPDX-License-Identifier: MIT
//! Keeps the cursor's row of a dialog's list in sight.

use gpui::{Context, Pixels, ScrollHandle, Window, px};

/// The least a list of `rows` rows is left when what is around it needs the
/// room.
pub(crate) fn least_height(rows: usize) -> Pixels {
    if rows > 2 { px(60.) } else { Pixels::ZERO }
}

/// Of a list that is a plain scrolling column.
#[derive(Default)]
pub(crate) struct FollowCursor {
    handle: ScrollHandle,
    last: Option<Layout>,
}

#[derive(Clone, Copy, PartialEq)]
struct Layout {
    row: usize,
    /// What the rows' heights and number depend on.
    shape: usize,
    window_height: Pixels,
}

impl FollowCursor {
    /// To be called as the list is drawn, for its `track_scroll`. `row` is the
    /// cursor's child of it, and `shape` another number whenever there are
    /// more or fewer rows, or some of another height. Only then, and when the
    /// cursor or the window changes, does the list scroll: the wheel may leave
    /// the cursor behind.
    pub(crate) fn follow<T: 'static>(
        &mut self,
        row: usize,
        shape: usize,
        window: &Window,
        cx: &mut Context<T>,
    ) -> &ScrollHandle {
        let window_height = window.viewport_size().height;
        let now = Layout {
            row,
            shape,
            window_height,
        };
        let last = self.last.replace(now);
        if last != Some(now) {
            self.handle.scroll_to_item(row);
            // It scrolls by the list's height in the frame before.
            if last.is_none_or(|last| last.shape != shape || last.window_height != window_height) {
                let handle = self.handle.clone();
                cx.defer_in(window, move |_, _, cx| {
                    handle.scroll_to_item(row);
                    cx.notify();
                });
            }
        }
        &self.handle
    }
}
