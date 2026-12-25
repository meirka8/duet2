// SPDX-License-Identifier: MIT
//! What the formats with *solid* data share (tar over a compressor, 7z):
//! data that can only be decoded from its start, so that going back costs
//! a new pass. The spill cache, the budget for decoder memory, and the
//! container as a blocking reader.

pub(crate) mod budget;
pub(crate) mod source;
pub(crate) mod spill;
