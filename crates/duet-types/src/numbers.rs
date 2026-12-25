// SPDX-License-Identifier: MIT
//! On which filesystems an entry keeps its number (inode).

/// What an entry's number says on a filesystem ([`numbers_on`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Numbers {
    /// It is the entry's own for as long as the entry exists.
    Kept,
    /// Not certain: some FUSE drivers keep them (ntfs-3g), some do not
    /// (sshfs). Another number is no proof of another file, and no proof
    /// that the drive cannot be recognised either.
    Unsure,
    /// The kernel gives an entry one when it loads it, and another one when
    /// it loads it again after dropping it from its cache, or after the
    /// drive was mounted again.
    Lent,
}

/// The one list of them, by `statfs` magic number (`f_type`).
pub fn numbers_on(f_type: i64) -> Numbers {
    /// FAT12, FAT16 and FAT32.
    const FAT: i64 = 0x4d44;
    const EXFAT: i64 = 0x2011_bab0;
    const FUSE: i64 = 0x6573_5546;
    match f_type {
        FAT | EXFAT => Numbers::Lent,
        FUSE => Numbers::Unsure,
        _ => Numbers::Kept,
    }
}

/// Whether an entry is certain to keep its number for as long as it exists.
pub fn numbers_last(f_type: i64) -> bool {
    numbers_on(f_type) == Numbers::Kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_numbers_that_are_kept_last() {
        for (f_type, numbers) in [
            (0xef53, Numbers::Kept),
            (0x9123_683e, Numbers::Kept),
            (0x7366_746e, Numbers::Kept),
            (0x6573_5546, Numbers::Unsure),
            (0x4d44, Numbers::Lent),
            (0x2011_bab0, Numbers::Lent),
        ] {
            assert_eq!(numbers_on(f_type), numbers, "{f_type:x}");
            assert_eq!(numbers_last(f_type), numbers == Numbers::Kept);
        }
    }
}
