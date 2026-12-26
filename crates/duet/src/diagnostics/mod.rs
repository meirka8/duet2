// SPDX-License-Identifier: MIT
//! Logging, the in-memory trace ring buffer, and the crash-file writer
//! (design.md §12 "Error handling, logging, diagnostics"; WBS T-3.3.3).
//!
//! This module is app-lifecycle wiring rather than a reusable service, so
//! it lives in the `duet` binary crate (design.md §8.1: `duet/` is
//! "binary: wiring, CLI, single-instance, lifecycle") rather than in a
//! separate crate or in `duet-config` (settings/themes/hotlist
//! persistence -- a different concern from process-lifetime diagnostics).
//! It has no dependency on `gpui` and does no filesystem access from the
//! UI thread outside of the panic hook, which only ever runs once, while
//! the process is already terminating.
//!
//! Call [`init_tracing`] once, early in `main`, then pass its result to
//! [`install_panic_hook`] together with [`crash_dir`]:
//!
//! ```ignore
//! let ring = diagnostics::init_tracing();
//! diagnostics::install_panic_hook(ring, diagnostics::crash_dir());
//! ```
//!
//! (`ignore`, not `no_run`: `duet` is a binary-only crate with no library
//! target, so cargo does not collect or run doctests for it regardless;
//! this is illustrative wiring, shown as it appears in `main.rs`.)

mod crash;
mod ring_buffer;

pub use crash::{crash_dir, install_panic_hook};
pub use ring_buffer::{RING_BUFFER_CAPACITY, RingBuffer, RingBufferLayer};

use tracing::Metadata;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

/// The libraries that log what is typed or shown below `info`: the one that
/// lays out text, the one that talks to an X11 input method, and the one that
/// logs whole Wayland messages, keys and committed text among them.
const LOG_TEXT: [&str; 3] = ["cosmic_text", "zed_xim", "wayland_backend"];

/// Whatever `DUET_LOG` asks for: [`LOG_TEXT`] would log a password as well,
/// and it would be on stderr and in the crash file.
fn says_no_text(metadata: &Metadata<'_>) -> bool {
    *metadata.level() <= LevelFilter::INFO
        || !LOG_TEXT
            .iter()
            .any(|name| metadata.target().starts_with(name))
}

/// Installs the global `tracing` subscriber and returns the [`RingBuffer`]
/// it feeds, ready to be handed to [`install_panic_hook`].
///
/// Two layers are attached, both gated by the same filter:
/// - `tracing_subscriber::fmt`'s layer, for normal human-readable output
///   on stderr.
/// - [`RingBufferLayer`], which mirrors every event that passes the
///   filter into an in-memory ring buffer for the panic hook to dump on
///   crash.
///
/// The filter is read from the `DUET_LOG` environment variable (design.md
/// §12: "per-crate filters; `--log-level` and `DUET_LOG`"), falling back
/// to `info` if unset or invalid. [`LOG_TEXT`] is capped at `info` whatever
/// it says ([`says_no_text`]). `--log-level` CLI plumbing is left for
/// whichever task wires up `duet`'s argument parser (none exists yet --
/// `main.rs` is still a Phase 2 skeleton); a future flag can set
/// `DUET_LOG` in the process environment before calling this function, or
/// this function can grow a parameter, without changing the layering
/// here.
///
/// Must be called once, early in `main`, before any other `tracing::*`
/// call. Panics if a global subscriber has already been installed --
/// deliberately: a second call means something is wired up twice, and
/// that is a startup bug worth crashing loudly on rather than silently
/// keeping only the first subscriber.
pub fn init_tracing() -> RingBuffer {
    let ring = RingBuffer::new(RING_BUFFER_CAPACITY);
    let ring_layer = RingBufferLayer::new(ring.clone());

    let env_filter = EnvFilter::try_from_env("DUET_LOG").unwrap_or_else(|_| EnvFilter::new("info"));

    let fmt_layer = tracing_subscriber::fmt::layer().with_target(true);

    tracing_subscriber::registry()
        .with(env_filter)
        .with(filter_fn(says_no_text))
        .with(fmt_layer)
        .with(ring_layer)
        .init();

    ring
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text of every line drawn and of every input method stays out of the
    /// log, however much of it is asked for.
    #[test]
    fn no_directive_makes_a_library_log_text() {
        for directives in [
            "trace",
            "cosmic_text=trace",
            "info,cosmic_text::shape=trace",
            "zed_xim::client=trace,wayland_backend=debug,cosmic_text=info",
        ] {
            let ring = RingBuffer::new(RING_BUFFER_CAPACITY);
            let subscriber = tracing_subscriber::registry()
                .with(EnvFilter::new(directives))
                .with(filter_fn(says_no_text))
                .with(RingBufferLayer::new(ring.clone()));
            tracing::subscriber::with_default(subscriber, || {
                tracing::trace!(target: "cosmic_text::shape", "Line LTR: 'hunter2'");
                tracing::debug!(target: "cosmic_text", "hunter2");
                tracing::trace!(target: "zed_xim::client", "<-: Commit hunter2");
                tracing::trace!(target: "zed_xim::x11rb", "->: hunter2");
                tracing::debug!(target: "wayland_backend::rs::client_impl", "hunter2");
                tracing::warn!(target: "cosmic_text::font", "no fonts");
                tracing::info!(target: "duet", "started");
            });
            let kept = format!("{:?}", ring.snapshot());
            assert!(!kept.contains("hunter2"), "{directives}: {kept}");
            assert!(kept.contains("no fonts"), "{directives}: {kept}");
        }
    }

    /// The same through the `log` crate, as those libraries do it: `init`
    /// and `set_default` alike send its records on to the subscriber.
    #[test]
    fn nor_through_the_log_crate() {
        let ring = RingBuffer::new(RING_BUFFER_CAPACITY);
        let _subscriber = tracing_subscriber::registry()
            .with(EnvFilter::new("trace"))
            .with(filter_fn(says_no_text))
            .with(RingBufferLayer::new(ring.clone()))
            .set_default();
        log::trace!(target: "zed_xim::client", "<-: Commit hunter2");
        log::trace!(target: "cosmic_text::shape", "Line LTR: 'hunter2'");
        log::debug!(target: "wayland_backend::rs::client_impl", "hunter2");
        log::warn!(target: "zed_xim::client", "no server");
        log::trace!(target: "calloop", "it is on");
        let kept = format!("{:?}", ring.snapshot());
        assert!(!kept.contains("hunter2"), "{kept}");
        assert!(kept.contains("no server"), "{kept}");
        assert!(kept.contains("it is on"), "{kept}");
    }
}
