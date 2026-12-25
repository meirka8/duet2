// SPDX-License-Identifier: MIT
//! What the hand-written parsers share: numbers out of byte slices, and how
//! an archive that cannot be read is reported.

use std::fmt::Display;

use duet_types::{ErrorKind, VfsError};

/// The archive cannot be opened, for this reason.
pub(crate) fn fatal(message: impl Into<String>) -> Box<VfsError> {
    Box::new(VfsError::new(ErrorKind::Fatal, message))
}

/// `what` ("cabinet") is damaged at `at`.
pub(crate) fn corrupt(what: &str, at: u64, why: impl Display) -> Box<VfsError> {
    fatal(format!("corrupt {what} at offset {at}: {why}"))
}

// These panic past the end of `b`: callers have checked its length.

pub(crate) fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

pub(crate) fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub(crate) fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
