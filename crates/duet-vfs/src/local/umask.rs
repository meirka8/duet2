// SPDX-License-Identifier: MIT
//! The file mode creation mask of this process.

/// The umask. The kernel tells it without setting it (`umask(2)` cannot, and
/// another thread may be creating a file) in `/proc/self/status` since Linux
/// 4.7. Without that, 0o077: nobody else gets a permission by a guess.
pub fn umask() -> u32 {
    super::assert_not_ui_thread();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    parse(&status).unwrap_or(0o077)
}

fn parse(status: &str) -> Option<u32> {
    let mask = status.lines().find_map(|l| l.strip_prefix("Umask:"))?;
    u32::from_str_radix(mask.trim(), 8).ok()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn it_is_the_one_new_files_get() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, b"").unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o666 & !super::umask());
        assert_eq!(super::parse("Name:\tx\nUmask:\t0027\n"), Some(0o027));
        assert_eq!(super::parse("Name:\tx\n"), None);
    }
}
