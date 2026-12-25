// SPDX-License-Identifier: MIT
//! Resource limits for untrusted archives (T-6.1.2, design.md §13).
//!
//! An archive is attacker-controlled input. Its index is built in memory,
//! so every quantity a crafted header can inflate is capped here: the
//! member count, the bytes of names kept, the declared uncompressed total,
//! the compression ratio, and the length and depth of a member path. A
//! breach fails the whole open with `ErrorKind::Fatal` and a message that
//! names the limit, never a panic or an allocation the header asked for.

use duet_types::{ErrorKind, VfsError};

/// Caps on what one archive may make the index hold.
///
/// The defaults are generous for real archives (a Linux source tarball has
/// ~90k members, a large Android image ~300k) and bound the index's
/// memory. Measured at the caps: **700–830 MB of index** (the safety
/// audit's hostile `ar` archives built to hit `max_members`, `max_nodes`
/// and `max_name_bytes` together, through the real provider; peak process
/// RSS 0.84–0.96 GB, which includes the archive itself held twice by the
/// test harness). Our own synthetic measurement
/// (`index::tests::worst_case_index_memory`, release, 2M nodes with 60-byte
/// names, 8-byte locators, names only partly using `max_name_bytes`)
/// grew the process by ~590 MiB, a lower bound. Formats with larger
/// locators add to it (a 32-byte zip locator: ~50 MB at 2M files). Lower
/// the limits to lower that ceiling.
///
/// Format-specific tables have fixed caps of their own on top: the tar
/// family keeps at most 1 000 000 sparse-map entries per archive (24 bytes
/// each, 24 MB; `tar::MAX_SPARSE_TOTAL`), at most 16 MiB of gzip
/// checkpoint windows and 8192 checkpoints, and decoder memory is
/// budgeted per mount (`tar::TarFormat::decoder_memory`, 512 MiB). A 7z
/// keeps its parsed headers (some 200 bytes per member) for as long as its
/// index, within `sevenz::header_limit`, and has the same decoder budget.
///
/// Those are limits per archive. What all open ones hold together, their
/// decoders and their indexes, is limited in `solid/budget.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLimits {
    /// Members (files, directories, links, and the format's own special
    /// members such as an `ar` symbol table) one archive may have.
    pub max_members: u64,
    /// Nodes in the tree: members plus the implicit parent directories
    /// their paths create. Without it a few megabytes of deep unique paths
    /// sharing one `ar` name table make tens of millions of nodes.
    pub max_nodes: u64,
    /// Bytes of names (one per node) and link targets kept in the index.
    pub max_name_bytes: u64,
    /// Sum of the members' declared uncompressed sizes.
    pub max_total_size: u64,
    /// The largest uncompressed : compressed ratio a member may declare,
    /// and the whole archive may add up to (against the container's size),
    /// once it is past [`Self::ratio_floor`].
    pub max_ratio: u64,
    /// Sizes up to this are exempt from the ratio check: a 1 MiB file of
    /// zeros compressing to 1 KiB is ordinary, not a bomb.
    pub ratio_floor: u64,
    /// The bytes of one member path (all components and separators).
    pub max_path_len: usize,
    /// The bytes of one path component (Linux `NAME_MAX`).
    pub max_component_len: usize,
    /// Components in one member path.
    pub max_depth: usize,
    /// The bytes of a format's own name table (an `ar` `//` member) read
    /// into memory.
    pub max_name_table: u64,
}

impl ArchiveLimits {
    pub const DEFAULT: ArchiveLimits = ArchiveLimits {
        max_members: 1_000_000,
        max_nodes: 2_000_000,
        max_name_bytes: 256 * 1024 * 1024,
        max_total_size: 1 << 40,
        max_ratio: 1000,
        ratio_floor: 64 * 1024 * 1024,
        max_path_len: 4096,
        max_component_len: 255,
        max_depth: 256,
        max_name_table: 16 * 1024 * 1024,
    };
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// An archive is over a limit the user can raise: `what` it does, whole and
/// starting with "it", and the setting in `[vfs]`. Shown after
/// "“a.zip” can't be opened: ".
fn over(what: String, setting: &str) -> Box<VfsError> {
    Box::new(VfsError::new(
        ErrorKind::Fatal,
        format!(
            "{what}. To open it, raise {setting} under [vfs] in settings.toml, then restart Duet."
        ),
    ))
}

impl ArchiveLimits {
    /// The most `max_members` the settings allow.
    pub const MOST_MEMBERS: u64 = 2_000_000;

    pub(crate) fn over_members(&self) -> Box<VfsError> {
        let what = format!("it has more than {} entries", self.max_members);
        if self.max_members >= Self::MOST_MEMBERS {
            return Box::new(VfsError::new(
                ErrorKind::Fatal,
                format!("{what}. Duet can\u{2019}t open archives that large."),
            ));
        }
        over(what, "archive_max_members")
    }

    pub(crate) fn over_total_size(&self) -> Box<VfsError> {
        let what = format!("it unpacks to more than {} bytes", self.max_total_size);
        over(what, "archive_max_total_size")
    }

    /// The most `max_ratio` the settings allow.
    pub const MOST_RATIO: u64 = 1_000_000;

    pub(crate) fn over_ratio(&self) -> Box<VfsError> {
        let what = format!(
            "it expands more than {} times, as a decompression bomb would",
            self.max_ratio
        );
        if self.max_ratio >= Self::MOST_RATIO {
            return Box::new(VfsError::new(
                ErrorKind::Fatal,
                format!("{what}. Duet can\u{2019}t open such archives."),
            ));
        }
        over(what, "archive_max_ratio")
    }
}

/// Whether `uncompressed` bytes from `compressed` exceeds `limits`' ratio.
pub(crate) fn ratio_exceeded(limits: &ArchiveLimits, uncompressed: u64, compressed: u64) -> bool {
    if uncompressed <= limits.ratio_floor {
        return false;
    }
    // `compressed * max_ratio` saturates: a zero-byte compressed stream
    // declaring a large output is always over.
    uncompressed > compressed.saturating_mul(limits.max_ratio)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Raising a setting that is at its maximum already is no advice.
    #[test]
    fn a_limit_at_its_maximum_is_not_to_be_raised() {
        let limits = |max_members, max_ratio| ArchiveLimits {
            max_members,
            max_ratio,
            ..ArchiveLimits::DEFAULT
        };
        let (members, ratio) = (ArchiveLimits::MOST_MEMBERS, ArchiveLimits::MOST_RATIO);
        let most = limits(members, ratio);
        let text = "it has more than 2000000 entries. Duet can\u{2019}t open archives that large.";
        assert!(most.over_members().to_string().contains(text));
        assert!(!most.over_ratio().to_string().contains("raise"));
        let less = limits(members - 1, ratio - 1);
        assert!(
            less.over_members()
                .to_string()
                .contains("raise archive_max_members")
        );
        assert!(
            less.over_ratio()
                .to_string()
                .contains("raise archive_max_ratio")
        );
    }

    #[test]
    fn ratio_floor_exempts_small_members() {
        let l = ArchiveLimits::DEFAULT;
        assert!(!ratio_exceeded(&l, l.ratio_floor, 0));
        assert!(ratio_exceeded(&l, l.ratio_floor + 1, 0));
    }

    #[test]
    fn ratio_is_checked_past_the_floor() {
        let l = ArchiveLimits::DEFAULT;
        let big = 10 * l.ratio_floor;
        assert!(!ratio_exceeded(&l, big, big / l.max_ratio + 1));
        assert!(ratio_exceeded(&l, big, big / l.max_ratio - 1));
        assert!(!ratio_exceeded(&l, u64::MAX, u64::MAX));
    }
}
