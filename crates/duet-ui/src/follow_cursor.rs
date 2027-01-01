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
    /// the cursor behind, and then only moving the cursor brings it back.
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
        let is_left_behind = last.is_some_and(|last| last.row == row) && !self.is_in_sight(row);
        if last != Some(now) && !is_left_behind {
            show(&self.handle, row);
            // It scrolls by the list's height in the frame before.
            if last.is_none_or(|last| last.shape != shape || last.window_height != window_height) {
                let handle = self.handle.clone();
                cx.defer_in(window, move |_, _, cx| {
                    show(&handle, row);
                    cx.notify();
                });
            }
        }
        &self.handle
    }

    /// The cursor's row has another number, but nobody moved the cursor: left
    /// behind by the wheel it stays so.
    pub(crate) fn row_is_now(&mut self, row: usize) {
        if let Some(last) = self.last
            && !self.is_in_sight(last.row)
        {
            self.last = Some(Layout { row, ..last });
        }
    }

    /// Whether some of the row was, as last drawn.
    fn is_in_sight(&self, row: usize) -> bool {
        let list = self.handle.bounds();
        self.handle.bounds_for_item(row).is_some_and(|item| {
            let top = item.top() + self.handle.offset().y;
            top < list.bottom() && top + item.size.height > list.top()
        })
    }
}

/// Of a row higher than the list, its beginning.
fn show(handle: &ScrollHandle, row: usize) {
    let list = handle.bounds().size.height;
    match handle.bounds_for_item(row) {
        Some(item) if item.size.height > list => handle.scroll_to_top_of_item(row),
        _ => handle.scroll_to_item(row),
    }
}

/// PgUp (`by` is -1) and PgDn (1) in a text that is longer than its box.
pub(crate) fn scroll_by_pages(scroll: &ScrollHandle, by: f32) {
    let mut offset = scroll.offset();
    let page = scroll.bounds().size.height * 0.8;
    offset.y = (offset.y - page * by).clamp(-scroll.max_offset().height, px(0.));
    scroll.set_offset(offset);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, div, prelude::*};

    struct List(ScrollHandle);

    impl Render for List {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let rows = [50., 500., 50.].map(|height| div().flex_none().h(px(height)));
            div()
                .id("list")
                .flex()
                .flex_col()
                .size(px(100.))
                .overflow_y_scroll()
                .track_scroll(&self.0)
                .children(rows)
        }
    }

    #[gpui::test]
    fn a_row_higher_than_the_list_stays_at_its_beginning(cx: &mut TestAppContext) {
        let handle = ScrollHandle::new();
        let shown = handle.clone();
        let (view, vcx) = cx.add_window_view(|_, _| List(shown));
        vcx.run_until_parked();
        for (row, top) in [(1, -50.), (1, -50.), (1, -50.), (0, 0.)] {
            show(&handle, row);
            view.update(vcx, |_, cx| cx.notify());
            vcx.run_until_parked();
            assert_eq!(handle.offset().y, px(top));
        }
    }
}
