// SPDX-License-Identifier: MIT
//! Flex-layout helper façade over `gpui_component::styled` (R-G7).
//! `h_flex`/`v_flex` are `gpui-component` conveniences (a `Div` pre
//! -configured as a horizontal/vertical flex container), not part of
//! T-4.1.2's AC widget list, but `duet-ui`'s root view already builds its
//! layout with them, so -- same reasoning as `theme.rs` -- they must be
//! re-exported here for `duet-ui` to stop importing `gpui_component`
//! directly.
//!
//! [`Root`] is `gpui-component`'s required window-root wrapper: several
//! widgets (`Input` among them, per T-4.1.2/T-4.1.4's `S-6` spike finding)
//! call `gpui_component::Root::read`/`Root::update` internally and panic
//! (`unwrap()` on `window.root::<Root>()`) if the window's actual root
//! view isn't one. Every `duet-ui` window-open callback must wrap its real
//! root view in `Root::new(view, window, cx)` rather than returning that
//! view directly -- see `duet-ui::workspace::run`.
//!
//! [`WindowExt`] is `Root`'s own extension trait on `gpui::Window`
//! (`window.push_notification(..)`, `open_dialog`/`open_sheet`, ...) --
//! re-exported alongside `Root` since every one of its methods requires
//! exactly the `Root`-wrapped window this module's own doc comment
//! describes, and calling any of them before that wrapping has happened
//! panics the same way (T-4.3.7: `Workspace::render` uses
//! `push_notification` for the "a corrupt session file degrades to
//! defaults with a notice" AC).
//!
//! `Root` keeps the notifications but does not draw them: the window's own
//! view must, as its last child, with [`notification_layer`]. Without it
//! `push_notification` shows nothing.
//!
//! [`TitleBar`] is the other half of `Root`'s window-chrome story: `Root::
//! render` already wraps its content in `gpui_component::window_border()`
//! (resize-edge hit-testing and the drop shadow on a client-decorated
//! window), but draws no titlebar of its own -- that's left entirely to
//! the consuming app. On Linux, GPUI asks for *server* decorations, and a
//! window the compositor declines to decorate (GNOME's Mutter offers no
//! xdg-decoration) stays *client*-decorated: without `TitleBar` it then
//! has no drag-to-move, no minimize/maximize, and no visible window
//! controls at all -- `Root`'s own resize handling still works (it's
//! decoration-aware), but there is nothing to grab. Where the compositor
//! does decorate (COSMIC, KDE), drawing `TitleBar` as well gives two
//! title bars, so `duet-ui` draws it only while
//! `compat::is_client_decorated` holds. `duet-ui::workspace::run` pairs
//! this with `TitleBar::title_bar_options()` for the window's own
//! `WindowOptions::titlebar` field.

pub use gpui_component::{Root, TitleBar, WindowExt, h_flex, v_flex};

/// The notifications of `window`, to be drawn over everything else.
pub fn notification_layer(
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) -> Option<impl gpui::IntoElement + use<>> {
    Root::render_notification_layer(window, cx)
}
