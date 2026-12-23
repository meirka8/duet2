// SPDX-License-Identifier: MIT
//! Archive backends do not live here: they are in `crates/duet-archive`
//! (ADR-008), which registers each format with the mount table
//! ([`crate::mount`]) through `MountProvider`.
