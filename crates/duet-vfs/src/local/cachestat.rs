// SPDX-License-Identifier: MIT
//! `cachestat(2)` (Linux 6.5+): how much of an open file's page cache is
//! dirty or under writeback. For a progress display only -- see
//! [`crate::SyncHandle::pending_bytes`]; durability is `fdatasync`'s word.
//!
//! Neither `rustix` nor `libc` wraps the call on every architecture yet, so
//! it is made through `libc::syscall` with the number from the kernel's
//! generic syscall table, on the architectures that use that table's 451.
//! Elsewhere it reports [`PendingBytes::Unsupported`] without trying.

use std::os::fd::{AsRawFd, BorrowedFd};

use crate::PendingBytes;

/// `struct cachestat_range` (include/uapi/linux/mman.h).
#[repr(C)]
struct CachestatRange {
    off: u64,
    /// `0`: to the end of the file.
    len: u64,
}

/// `struct cachestat` (include/uapi/linux/mman.h), in pages.
#[repr(C)]
#[derive(Default)]
struct Cachestat {
    nr_cache: u64,
    nr_dirty: u64,
    nr_writeback: u64,
    nr_evicted: u64,
    nr_recently_evicted: u64,
}

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "loongarch64",
        target_arch = "powerpc64",
        target_arch = "s390x"
    )
))]
const SYS_CACHESTAT: Option<libc::c_long> = Some(451);
#[cfg(not(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "loongarch64",
        target_arch = "powerpc64",
        target_arch = "s390x"
    )
)))]
const SYS_CACHESTAT: Option<libc::c_long> = None;

fn page_size() -> u64 {
    static PAGE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *PAGE.get_or_init(|| {
        // SAFETY: `sysconf` reads a constant; `_SC_PAGESIZE` is valid.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        u64::try_from(size).ok().filter(|&s| s > 0).unwrap_or(4096)
    })
}

/// Dirty plus writeback bytes of the whole file behind `fd`.
pub(super) fn pending_bytes(fd: BorrowedFd<'_>) -> PendingBytes {
    let Some(nr) = SYS_CACHESTAT else {
        return PendingBytes::Unsupported;
    };
    let range = CachestatRange { off: 0, len: 0 };
    let mut stat = Cachestat::default();
    // SAFETY: `fd` is a live descriptor for the duration of the borrow;
    // `range` and `stat` are valid, properly laid out (`repr(C)`, the
    // kernel's uapi layout) and outlive the call; flags must be 0. The
    // kernel only writes `stat`.
    let rc = unsafe {
        libc::syscall(
            nr,
            fd.as_raw_fd(),
            &range as *const CachestatRange,
            &mut stat as *mut Cachestat,
            0u32,
        )
    };
    if rc == 0 {
        let pages = stat.nr_dirty.saturating_add(stat.nr_writeback);
        return PendingBytes::Bytes(pages.saturating_mul(page_size()));
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::EPERM | libc::EACCES) => PendingBytes::Refused,
        // ENOSYS (older kernel), EOPNOTSUPP (hugetlbfs), anything else.
        _ => PendingBytes::Unsupported,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::AsFd;

    use super::*;

    /// A file just written is reported with at most its own size pending,
    /// and nothing once `fdatasync` has returned -- or the kernel cannot
    /// tell at all (older than 6.5, a filesystem without a page cache).
    #[test]
    fn a_written_file_drains_to_nothing_pending_after_fdatasync() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("f.bin");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&vec![1u8; 1 << 20]).unwrap();
        match pending_bytes(file.as_fd()) {
            PendingBytes::Bytes(n) => assert!(n <= (1 << 20) + page_size(), "{n}"),
            other => {
                eprintln!("cachestat unavailable here: {other:?}");
                return;
            }
        }
        file.sync_data().unwrap();
        assert_eq!(pending_bytes(file.as_fd()), PendingBytes::Bytes(0));
    }
}
