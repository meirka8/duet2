// SPDX-License-Identifier: MIT
//! Duet: wiring, CLI, single-instance activation, application lifecycle.
//!
//! T-3.3.3 wired logging and the crash-file writer (design.md §12).
//! T-4.1.1 adds the GPUI application bootstrap itself -- but per ADR-002
//! (`gpui`/`gpui-component` restricted to `duet-ui` and `duet-widgets`),
//! this crate never imports `gpui` directly: it just calls
//! [`duet_ui::run`], which owns the `Application`, the window, theme
//! init, and the core-to-UI executor wiring.

mod diagnostics;

fn main() {
    // Before anything else: a process started to draw an SVG is no Duet. It
    // reads no configuration, writes no log and never returns from here.
    duet_ui::svg_helper::run_if_requested();

    let ring = diagnostics::init_tracing();
    diagnostics::install_panic_hook(ring, diagnostics::crash_dir());

    // Before anything opens files: batched durability keeps a descriptor
    // per staged copy it vouches for (up to 4096), and a default soft
    // limit of 1024 would leave room for 256.
    match duet_vfs::local::raise_open_file_limit() {
        Ok((before, after)) if before != after => {
            tracing::info!(before, after, "duet: raised the open-file limit")
        }
        Ok((limit, _)) => tracing::info!(limit, "duet: open-file limit unchanged"),
        Err(e) => tracing::warn!(error = %e, "duet: could not raise the open-file limit"),
    }
    tracing::info!("duet: starting GPUI shell");
    duet_ui::run();
}
