// SPDX-License-Identifier: MIT
//! What the formats with *solid* data share (tar over a compressor, 7z):
//! data that can only be decoded from its start, so that going back costs
//! a new pass. The spill cache, the budget for decoder memory, and the
//! container as a blocking reader.

pub(crate) mod budget;
pub(crate) mod source;
pub(crate) mod spill;
#[cfg(any(feature = "sevenz", feature = "rar"))]
pub(crate) mod stream;

/// Bytes fetched from before the wanted ones when a stream without a spill
/// goes back. A solid stream is unpacked from its start then, so they cost
/// nothing, and the next steps back find them in the buffer.
pub(crate) const BEHIND: usize = 768 * 1024;
