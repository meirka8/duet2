# Vendored, patched dependencies (ADR-007)

This directory holds byte-for-byte copies of four crates.io releases with a
small local patch each, wired in through the root `Cargo.toml`'s
`[patch.crates-io]` table. Nothing else in the workspace is aware of them:
every crate still declares the same versions it always did (`gpui = "0.2.2"`,
`blade-graphics 0.7.1` via gpui, `lzxd = "=0.2.7"`, and `xattr 0.2.3` via gpui), Cargo just resolves
those packages from here instead of the registry.

| Directory | Upstream | Patch |
|---|---|---|
| `gpui/` | `gpui 0.2.2` (crates.io) | `src/platform/blade/blade_renderer.rs`: `BladeRenderer::draw` recreates the swapchain and re-acquires when the acquired frame is out of date; plus the seven patches described at the end of this file |
| `blade-graphics/` | `blade-graphics 0.7.1` (crates.io) | `src/vulkan/mod.rs`: `Frame::is_out_of_date()` accessor (the field it reads is private upstream) |
| `lzxd/` | `lzxd 0.2.7` (crates.io) | `src/lib.rs`: three mistakes in reading LZX, see the end of this file |
| `xattr/` | `xattr 0.2.3` (crates.io) | `src/sys/mod.rs`: `ENOATTR` is `ENODATA` on Linux and Android, see the end of this file |

Everything not needed to *build* was dropped from the copies (gpui's
`examples/`, `docs/`, `tests/` and their `[[example]]`/`[[test]]` targets;
blade-graphics's `etc/`; xattr's `tests/` and CI files; lzxd's `.github/`, `.gitignore`, `.cargo-ok` and
`Cargo.toml.orig`; the registry `Cargo.lock`s). The sources are otherwise untouched, and every patched hunk is marked `DUET PATCH`.

## Why (gpui, blade-graphics)

Reported during UAT on 2026-09-03 (GNOME 4x / Mutter, Wayland): maximizing
the Duet window made it freeze "at a random time" afterwards, the window
still visible but never repainting. `WAYLAND_DEBUG=1` traces pinned it
down:

1. Once a maximized (or fullscreen) window covers the whole output, Mutter
   re-evaluates it as a direct-scanout candidate and sends the surface new
   `zwp_linux_dmabuf_feedback_v1` tranches (the first flagged *scanout*).
   *When* that happens depends on focus and pointer changes, hence the
   apparent randomness (0.5s to 21s after the maximize in our traces).
2. Mesa retires the Vulkan swapchain on any dmabuf-feedback change so the
   client can reallocate scanout-compatible buffers: `vkQueuePresentKHR`
   and every following `vkAcquireNextImageKHR` return
   `VK_ERROR_OUT_OF_DATE_KHR` until the swapchain is recreated.
3. `blade_graphics::vulkan::Surface::acquire_frame` answers that with a
   placeholder frame (`image_index: None`) and `gpui::BladeRenderer::draw`
   never checks for it or reconfigures, so nothing is presented ever again
   while the process stays alive. Log signature: an unbroken stream of
   `Acquire failed because the surface is out of date` warnings. (The
   `window not found` errors seen alongside it are unrelated shutdown noise
   from frame callbacks racing window teardown.)

The fix is the standard Vulkan contract every swapchain client has to
honour: on out-of-date, recreate the swapchain at the current size and
acquire again. gpui already has the reconfigure routine
(`update_drawable_size_impl` uses it for resizes); the patch calls it from
`draw` when the acquire fails.

Neither upstream has a fix as of this writing: gpui 0.2.2 is the latest
published version, and blade's current `main` still returns the placeholder
frame from `acquire_frame`.

## Re-applying on a bump (ADR-003)

1. Download the new release source (`cargo vendor` into a scratch directory,
   or `~/.cargo/registry/src/*/<crate>-<version>/` after a `cargo fetch`).
2. Check whether upstream now handles the out-of-date acquire (look for
   `image_index`/out-of-date handling in `BladeRenderer::draw`, and for a
   public accessor on `Frame`). If it does, drop the corresponding
   directory here and its `[patch.crates-io]` line; if not, copy the new
   source over the directory, re-apply the `DUET PATCH` hunks, and trim the
   same non-build files.
   `gpui/` can only go when the seven patches at the end of this file are
   upstream or no longer needed as well; until then drop just the
   `blade_renderer.rs` hunk.
3. Rebuild, then run the verification recipe below against the real
   compositor before signing the bump off.

## Verification recipe

Duet ships a diagnostics-only hook for exactly this class of bug, so the
check needs no clicking (the trigger otherwise depends on pointer/focus
timing that is awkward to drive by hand):

```bash
WAYLAND_DEBUG=1 DUET_DEBUG_CHROME_CYCLE_MS=4000 DUET_LOG=info \
  timeout 60 ./target/debug/duet 2>&1 | \
  grep -E "DEBUG: step|tranche_flags\(1\)|out of date|recreating the swapchain|still out of date"
```

`DUET_DEBUG_CHROME_CYCLE_MS=<ms>` makes the window toggle fullscreen on,
off, then maximize, restore, every `<ms>` milliseconds for the life of the
process. What a passing run looks like: at least one `Acquire failed
because the surface is out of date` immediately followed by `surface out of
date; recreating the swapchain at the current size`, never more than one
`Acquire failed` in a row, and presentation continuing afterwards
(`wl_surface#N.attach` keeps appearing in the trace). Failure modes:
`still out of date after recreating` (the patch no longer recovers), or an
unbroken run of `Acquire failed` lines (the patch is missing).

The trigger is the compositor's, not ours, so not every transition
retires the swapchain: Mesa only does so when the feedback it ends up with
actually differs from what it had, and Mutter sometimes offers the scanout
tranche and revokes it again within the same batch (seen in one of our
runs: three `tranche_flags(1)` events, zero retires). A run with the
toggles but no `Acquire failed`/`recreating` pair at all therefore proves
nothing either way; rerun it, ideally while moving the pointer over the
window or changing focus, until a retire shows up. In our runs on
GNOME/Mutter, six transitions in a row each produced exactly one
retire-and-recover.

## Patch: custom MIME types on the clipboard (T-5.3.3, `DUET PATCH (T-5.3.3)` hunks)

FR-CFG-05 needs `text/uri-list` and the GNOME/KDE cut markers on the
system clipboard. Upstream gpui's `ClipboardEntry` has only `String` and
`Image`, and its Wayland backend offers text types only (S-2). Rather than
run a second Wayland client beside gpui (S-2's plan), the vendored copy
carries:

- `platform.rs`: `ClipboardEntry::Custom(ClipboardCustom { payloads })`,
  `ClipboardItem::new_string_with_custom` / `custom_payload` /
  `custom_mime_types`, and two `Platform` methods with no-op defaults,
  `clipboard_mime_types()` and `read_clipboard_mime(mime)`; `app.rs`
  forwards them.
- `platform/linux/platform.rs`: the same two methods on `LinuxClient`
  (defaults) and the `Platform` forwarding.
- `platform/linux/wayland/client.rs`: `write_to_clipboard` offers every
  custom type on the data source (text types only when there is text);
  the two read methods delegate to the clipboard.
- `platform/linux/wayland/clipboard.rs`: `send` answers a custom type
  from the item's payload before falling back to text;
  `offered_mime_types` / `read_mime` read the current offer (our own
  item from memory when we are the owner).
- `platform/test/platform.rs`: the test platform round-trips custom
  payloads so `duet-ui`'s tests cover the paste path.
- `platform/mac/platform.rs`, `platform/windows/clipboard.rs`: the new
  variant is ignored (not compiled here; kept exhaustive).

X11 is untouched (`x11-clipboard` serves one target); see
`documentation/known_issues.md`. Grep for `DUET PATCH (T-5.3.3)` when
upgrading gpui; upstream tracking issue: none filed yet.

## Patch: which key presses are repeats (`DUET PATCH (key repeats)` hunks)

F8 or Enter held down must not delete one file after another or answer a
question (T-5.2.6), but an action is not told whether its key is held, and
on X11 `KeyDownEvent::is_held` was always `false`.

- `app.rs`, `window.rs`: `KeystrokeEvent::is_held`, so that a keystroke
  interceptor, which runs before the key's action, can tell
  (`duet_widgets::compat::track_key_repeats`).
- `platform/linux/x11/held_key.rs` (new; tested in
  `duet_widgets::compat::held_key_tests`), used by `x11/client.rs`:
  `is_held` for a press at most 40 ms after the key's release, by the
  server's clock, at most 1 s after its last press if no release was seen,
  or with a release that `process_x11_events` drops, whatever the delay.
  Kept when the window loses the keyboard. A key held down while the window
  is without the keyboard for more than 1 s counts as pressed anew.
- `x11/client.rs`, `process_x11_events`: it puts a release off until the next
  event, and lost it when that was another release (Y, then Alt, of Alt+Y),
  so that the next Y passed for a repeat; `held_key::put_off` keeps both.

Wayland needs nothing: gpui repeats keys itself there and says so. Drop the
hunks if upstream passes `is_held` on to interceptors or actions.

## Patch: lzxd (T-6.1.6, cabinets)

Three things 0.2.7, the latest version, gets wrong. The reference is
libmspack, the library of `cabextract`.

- **A call target of 0** (`postprocess`): `is_positive()` where the format
  says `>= 0`. An x86 call to the first byte of the data comes out with a
  wrong target, without an error.
- **An uncompressed block of odd size that ends with its chunk**: the byte
  that pads it was skipped when the next block began, in the next chunk,
  which is then misread. An intact cabinet was refused.
- **A match that refers to data before the start** or past the window: it
  copied whatever the window held (or panicked, with overflow checks). Now
  `DecodeFailed::InvalidOffset`.

Nothing was reported upstream so far. `duet-archive/tests/cab.rs` has a test
for each (`lzx_in_every_layout`, `distances_to_nothing_are_errors`) and
compares with `cabextract` and `bsdtar` on random data
(`other_programs_translate_calls_alike`); run them on a bump.

## Patch: no client borrow while calling into the app (`DUET PATCH (appearance re-entrancy)` hunks)

A change of the desktop's light/dark setting could end Duet with "RefCell
already borrowed". Both Linux backends handled
`XDPEvent::WindowAppearance` with their client state mutably borrowed and
called `window.set_appearance` from there. That runs the app's appearance
observers; when it also draws, the draw sets the pointer shape
(`set_cursor_style`) if the pointer is over the window, and that borrows
the client a second time.

- `platform/linux/wayland/client.rs`, `platform/linux/x11/client.rs`:
  store the new appearance, collect the windows, release the client, then
  call `set_appearance` on each.
- `platform/linux/x11/client.rs`, `WM_DELETE_WINDOW`: the client is
  released before `should_close` and `close`, which run app code too.

Whether the draw happens inside the callback depends on the build. gpui's
`flush_effects` draws at once only with its `test-support` feature;
otherwise the draw comes with the next frame, where nothing is borrowed.
The dev-dependencies of `duet-ui` and `duet-widgets` turn that feature on,
so the `target/debug/duet` that `cargo nextest run --workspace` leaves behind has
it, and one from `cargo build` or `cargo build --release` has not. Such a
binary logs `GPUI was compiled in test mode` at startup. The hunks are
needed in both: an observer that asks the platform for anything would hit
the same borrow in a normal build.

To verify on a bump: build with `cargo build -p duet -p duet-ui --bins
--tests`, check for the "test mode" log line, keep the pointer over the
window and switch the desktop between light and dark a few times. Without
the hunks the process ends within a few switches; a normal build proves
nothing here. Grep for `DUET PATCH (appearance re-entrancy)` to find them.
Not filed upstream yet.

## Patch: no line break before closing punctuation (`DUET PATCH (closing punctuation)` hunk)

`src/text_system/line_wrapper.rs`, `LineWrapper::is_word_char`: gpui may
break a line before any character not listed there, so a notification read
"isn" at the end of one line and "’t" on the next. The patch adds `’`,
`”`, `»`, `)`, `]`, `…`, `!` and `;`, which belong to the word before
them. `?` is left alone, because upstream breaks URLs there. Covered by
`duet_widgets::compat::tests::text_does_not_break_before_an_apostrophe`.
Not filed upstream yet.

## Patch: a line break in one line of text (`DUET PATCH (line breaks)` hunks)

A file name may contain a line break. Text shaped as one line with a
character that begins a paragraph (`\n`, `\r`, U+001C to U+001E, U+0085,
U+2028, U+2029) ended Duet: in a debug build at an assertion in
`WindowTextSystem::shape_line` (`\n` only, which `gpui-component`'s `Input`
runs into), in every build at one in cosmic-text
(`ShapeLine::build`, `assert_eq!(line_rtl, rtl)`) when the parts before and
after it run in different directions.

- `text_system/line_layout.rs`, `LineLayoutCache::layout_line`: the platform
  gets the text with a blank of as many bytes for each of them, so every
  index stays right. The noncharacters U+FDD0 to U+FDEF, which
  `duet_widgets::input::NameField` holds for line breaks, become `↵` (three
  bytes, as they have). All text but single characters goes through here.
- `text_system.rs`, `shape_line`: the assertion is gone.
- `platform.rs`, `NoopTextSystem::layout_line` (the tests' text system):
  asserts that no such character arrives, as the tests don't run
  cosmic-text.

Covered by `duet-ui`'s `workspace::tests::line_breaks` and
`duet_widgets::input::tests::a_line_break_does_not_stop_the_drawing`. Not
filed upstream yet.

## Patch: a test that goes on while a job runs (`DUET PATCH (drains that end)` hunks)

Only in what tests are built with: `platform/test/dispatcher.rs`,
`TestDispatcher::run_until_parked`, with which `dispatch_action`,
`simulate_keystrokes`, `advance_clock` and the like end. It ran until nothing
was left to run. Duet's tests have a real Tokio runtime beside it, and a
running job wakes the workspace every 100 ms, which draws the window. Where a
draw takes longer than that (a busy machine, a debug build), there is always
something left, and the call returned only when the job was over, or never if
the job waited for the test's answer.

- `run_until_parked`: after 250 ms, what *other threads* wake is held back,
  and so is a main-thread task that yields (`yield_once` in the workspace's
  loop over a job's events, which otherwise always finds another one), also one
  that only the test's own thread feeds.
- `tick` and the next `run_until_parked`: what was held back is run first, the
  oldest before the others.
- `held_back`: how many tasks were. A test that says that something did *not* happen must not pass because
  of that: `duet-ui`'s `run_until_idle` goes on until nothing is left. After
  60 s it stops if it has gone on at least 50 times, and panics otherwise.
- `let_time_pass`: moves the clock and runs nothing, for a slow draw.

Covered by `duet-ui`'s
`workspace::tests::slow_draws_do_not_keep_a_key_until_the_job_is_over`. To
look for tests that depend on fast draws, run them with
`DUET_TEST_SLOW_DRAWS_MS=150`. Not filed upstream.

## Patch: animations drawn as they end (`DUET PATCH (finished animations)` hunks)

gpui-component 0.5.1's `Notification::render` wraps each notice in a 250 ms
`with_animation("slide-down", ...)` that moves it from 45 px above its place
and fades it in, by the wall clock. Duet stacks notices from the bottom
(`duet_widgets::toast`), so a long one pinned to the top began with its
first line and its x above the window, and the slide ran again whenever a
notice came back after a dialog or from "N more notices". Upstream has no
switch for it, and the animator overrides any `top` or `opacity` set through
`Styled`.

- `window.rs`: `Window::with_finished_animations(|window| ...)`, and the
  field `finished_animations` it sets for the call.
- `elements/animation.rs`, `AnimationElement::request_layout`: inside that
  call the animator gets the last animation of the chain and the delta 1.0,
  not eased, and no animation frame is requested. A repeating animation in it
  is drawn still, at its end.

Only `duet_widgets::toast::placed` calls it (through
`duet_widgets::compat::with_finished_animations`), around the layout of each
notice, so dialogs, switches and checkboxes keep their animations. A notice
closed with its x, a click or its time would therefore be invisible at once
(upstream's closing animation at delta 1 is opacity 0) but still take clicks
for 0.15 s, until upstream takes it down; `duet_widgets::toast` marks it as
closing itself (upstream's flag is private) and no longer draws it from the
next frame on. There is no global switch. Covered by `duet-ui`'s
`workspace::tests::notices::a_notice_is_in_its_place_on_its_first_frame` and
`a_closed_notice_takes_no_more_clicks`.
Drop the hunks if gpui-component lets a notification appear without the
slide, or no longer animates it. Not filed upstream.

## Patch: a libc without `ENOATTR` (`DUET PATCH (ENOATTR)` hunk)

libc 0.2.190 and later no longer define `ENOATTR` on Linux, and xattr 0.2.3,
the last 0.2 release, does not build against them. It comes in through gpui
(`gpui_http_client` <- `zed-async-tar`, which asks for `xattr = "0.2"`, so
xattr 1.x cannot stand in). Without the patch libc is stuck at 0.2.189, and
so is `duet-platform`'s zbus below 6.7, which RUSTSEC-2026-0724 and -0740
affect. `ENOATTR` was another name for `ENODATA` there, so nothing behaves
differently.

Drop the directory and its `[patch.crates-io]` line when `cargo tree -i
xattr@0.2.3` finds nothing (a gpui bump that leaves `zed-async-tar` or its
xattr 0.2 behind). Not filed upstream.
