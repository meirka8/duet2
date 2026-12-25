// SPDX-License-Identifier: MIT
//! `gpui-compat`: wrappers for the specific `gpui`/`gpui-component` APIs
//! that have already shown, in building T-4.1.1/T-4.1.2, that they are
//! awkward or likely to shift under a version bump (ADR-003,
//! `documentation/design.md` §7.3/§7.4 R-G1).
//!
//! ADR-003's policy in full: pin an exact version, isolate anything
//! churn-prone behind this shim, and only ever bump the pin as a
//! deliberate task with its own compile-and-smoke gate -- never
//! implicitly as a side effect of an unrelated change. The pin itself is
//! recorded twice: exactly, in `Cargo.lock` (checked into the repo, so
//! `cargo build` never silently floats to a newer patch), and as an
//! intentional range in `duet-widgets/Cargo.toml` (see that file's doc
//! comment) that a bump task edits deliberately.
//!
//! This module stays small on purpose. `gpui = "0.2.2"` is a young pin --
//! T-4.1.1/T-4.1.2 have only actually touched a couple of upstream APIs
//! so far, so there is not yet a long list of *known* churn-prone
//! surface. Add to this file only when a real, observed API turns out to
//! be awkward or has already changed shape -- not preemptively, and not
//! to pad the module.

use gpui::{App, Decorations, Global, Window};

/// Sync `gpui-component`'s theme (light/dark palette) with the desktop's
/// current appearance, given a real, open `Window`.
///
/// Why this is wrapped rather than calling
/// `gpui_component::Theme::sync_system_appearance` directly at each call
/// site: upstream's own doc comment on that function links a still-open
/// bug (`longbridge/gpui-component#104`) noting that `App::window_appearance()`
/// alone is unreliable on Linux before a real `Window` exists, and that
/// callers should prefer the window's own `Window::appearance()` once one
/// does. That is exactly the shape of pre-1.0 behavioural churn ADR-003 is
/// guarding against: a future fix for #104 could change which path is
/// authoritative, fold the two-call pattern away entirely, or change the
/// signature. `duet-ui`'s window-bootstrap code
/// (`crates/duet-ui/src/workspace.rs`) already has to call the
/// underlying function twice for this reason -- once pre-window (inside
/// `duet_widgets::init`, no `Window` exists yet) and once post-window,
/// with the real handle. Centralising the *post-window* call here means
/// that two-call dance is documented and owned in one place instead of
/// re-derived at every window-open call site as the codebase grows more
/// windows/dialogs.
pub fn sync_theme_with_window(window: &mut Window, cx: &mut App) {
    gpui_component::Theme::sync_system_appearance(Some(window), cx);
}

/// The concrete element type `gpui_component::table::TableDelegate`'s
/// `render_tr` method must return.
///
/// Why this is wrapped: that trait method is typed to return
/// `gpui::Stateful<gpui::Div>` rather than `impl IntoElement` -- a
/// specific GPUI element-wrapper type baked directly into a
/// `gpui-component` trait signature (confirmed by reading
/// `gpui-component-0.5.1`'s `src/table/delegate.rs` while building this
/// façade, and consistent with S-1's spike delegate,
/// `spikes/s1-virtualised-table/src/table_delegate.rs`, needing the same
/// import). Element-wrapper types are exactly the kind of thing pre-1.0
/// GPUI has reshuffled before (design.md's R-G1). If a future
/// `gpui`/`gpui-component` bump changes this concrete type, every
/// `TableDelegate` implementation across `duet-widgets`/`duet-ui` would
/// otherwise need a matching edit; naming it here means a version bump
/// only has to update this alias, and implementers write `TableRow`
/// rather than the upstream type.
pub type TableRow = gpui::Stateful<gpui::Div>;

/// Whether the window ended up with client-side decorations -- the app
/// must draw its own title bar and window buttons -- rather than
/// server-side ones the compositor draws.
///
/// Wrapped because this is young, still-moving GPUI surface: the
/// `Decorations`/`WindowDecorations` split, the default request (server
/// since GPUI 0.2) and how a compositor's answer is reported (an
/// xdg-decoration `configure`, surfaced as an appearance change) have all
/// shifted between releases, and `duet-ui`'s chrome decision should not
/// have to follow each change.
pub fn is_client_decorated(window: &Window) -> bool {
    decorations_are_client(window.window_decorations())
}

/// Whether the key press being handled is a repeat of a key held down.
#[derive(Default)]
struct KeyIsHeld(bool);

impl Global for KeyIsHeld {}

/// Makes [`key_is_held`] work. Once per app.
///
/// Wrapped because an action handler cannot see the key event it comes
/// from, and what tells is a patch of the vendored gpui
/// (`vendor/README.md`, "which key presses are repeats").
pub fn track_key_repeats(cx: &mut App) {
    if cx.has_global::<KeyIsHeld>() {
        return;
    }
    cx.set_global(KeyIsHeld(false));
    cx.intercept_keystrokes(|event, _, cx| {
        if event.is_held {
            cx.set_global(KeyIsHeld(true));
            // Over when the key has been handled: a click is no repeat. Not
            // yet at the end of this round: a text field tells of its Enter
            // by an event, which comes after what was deferred before it.
            cx.defer(|cx| cx.defer(|cx| cx.set_global(KeyIsHeld(false))));
        }
    })
    .detach();
}

/// Whether the action being handled comes from a key that is held down and
/// repeats, not from another press of it.
pub fn key_is_held(cx: &App) -> bool {
    cx.try_global::<KeyIsHeld>().is_some_and(|held| held.0)
}

fn decorations_are_client(decorations: Decorations) -> bool {
    matches!(decorations, Decorations::Client { .. })
}

#[cfg(test)]
mod tests {
    use gpui::Tiling;

    use super::*;

    #[test]
    fn only_client_decorations_need_the_apps_own_title_bar() {
        assert!(!decorations_are_client(Decorations::Server));
        assert!(decorations_are_client(Decorations::Client {
            tiling: Tiling::default()
        }));
        assert!(decorations_are_client(Decorations::Client {
            tiling: Tiling::tiled()
        }));
    }
}

/// gpui's own tests are not run here, so its part of the key repeats is
/// tested from outside.
#[cfg(test)]
#[path = "../../../vendor/gpui/src/platform/linux/x11/held_key.rs"]
mod held_key;

#[cfg(test)]
mod held_key_tests {
    use super::held_key::HeldKey;

    const F8: u8 = 74;
    const ENTER: u8 = 36;

    /// `None` is a release `at`, `Some(held)` a press and what it is.
    fn check(what: &str, events: &[(u8, u32, Option<bool>)]) {
        let mut keys = HeldKey::default();
        for &(key, at, press) in events {
            match press {
                Some(held) => assert_eq!(keys.press(key, at), held, "{what}, at {at}"),
                None => keys.release(key, at),
            }
        }
    }

    #[test]
    fn repeats_are_told_from_presses() {
        let (first, held, up) = (Some(false), Some(true), None);
        check(
            "the server's repeats, a release and a press at once",
            &[
                (F8, 0, first),
                (F8, 660, up),
                (F8, 660, held),
                (F8, 700, up),
                (F8, 700, held),
            ],
        );
        check(
            "presses alone",
            &[
                (F8, 0, first),
                (F8, 660, held),
                (F8, 700, held),
                (F8, 730, up),
                (F8, 900, first),
            ],
        );
        check(
            "slow repeats, over a remote desktop",
            &[
                (F8, 0, first),
                (F8, 900, held),
                (F8, 1400, held),
                (F8, 1435, up),
                (F8, 1470, held),
            ],
        );
        check(
            "a quick second press",
            &[
                (F8, 0, first),
                (F8, 60, up),
                (F8, 120, first),
                (F8, 180, up),
                (F8, 230, first),
            ],
        );
        check(
            "the keyboard is elsewhere for a moment, and the key stays down",
            &[(F8, 0, first), (F8, 660, held), (F8, 1500, held)],
        );
        check(
            "the release went to another window",
            &[(F8, 0, first), (F8, 5000, first)],
        );
        check(
            "another key",
            &[
                (F8, 0, first),
                (ENTER, 50, first),
                (F8, 80, up),
                (ENTER, 100, up),
                (F8, 110, first),
            ],
        );
        check(
            "the clock wraps around, and is not quite in order",
            &[(F8, u32::MAX - 5, first), (F8, 10, held), (F8, 8, held)],
        );
    }

    /// A repeat delay above a second, with the release and without it.
    #[test]
    fn the_first_repeat_may_come_late() {
        check(
            "the release is seen",
            &[
                (F8, 0, Some(false)),
                (F8, 1500, None),
                (F8, 1500, Some(true)),
            ],
        );
        let mut keys = HeldKey::default();
        // Both are read before the first press is handled.
        keys.will_repeat(F8, 1500);
        assert!(!keys.press(F8, 0));
        assert!(keys.press(F8, 1500));
        assert!(!keys.press(F8, 3000), "once");
    }
}
