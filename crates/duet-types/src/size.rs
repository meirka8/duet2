// SPDX-License-Identifier: MIT
//! How an amount of bytes is written, in the panels and in every message.

use std::fmt::Write as _;

/// `40.0 MB`, counted in 1024s.
pub fn write_byte_count(out: &mut String, bytes: u64) {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes == 0 {
        out.push_str("0 B");
        return;
    }
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        let _ = write!(out, "{bytes} B");
    } else {
        let _ = write!(out, "{size:.1} {}", UNITS[unit]);
    }
}
