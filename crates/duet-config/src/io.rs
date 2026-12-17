// SPDX-License-Identifier: MIT
//! Crash-safe file I/O primitives shared by every config-file kind.
//!
//! A config save must never leave `settings.toml` half-written if the
//! process is killed mid-write (NFR-08's data-safety posture applies here
//! too, even though the blast radius of a corrupted *config* file is much
//! smaller than user data). [`atomic_write`] gets there by:
//!
//! 1. Opening the parent directory once, and doing every subsequent
//!    filesystem operation `*at`-relative to that one directory file
//!    descriptor (`openat`, `renameat2`) rather than re-resolving the full
//!    path each time.
//! 2. Writing the new content to a sibling temp file, then `fsync`-ing it
//!    (data reaches disk before anything references it by its final name).
//! 3. `renameat2`-ing the temp file over the target. `rename(2)` within a
//!    single directory is atomic on Linux: a reader always sees either the
//!    fully-old or fully-new file, never a partial write.
//! 4. `fsync`-ing the directory itself, so the rename's directory-entry
//!    update is durable too (without this, a crash right after the rename
//!    can -- on some filesystems -- lose the rename despite the file
//!    content itself being safely on disk).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use rustix::fd::AsFd;
use rustix::fs::{Mode, OFlags, RenameFlags};

use crate::error::{ConfigError, Result};

/// Reads a file to a `String`, mapping I/O failures to [`ConfigError::Read`].
pub fn read_to_string(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })
}

/// Atomically overwrites (or creates) `path` with `contents`.
///
/// See the module docs for the write-temp / fsync / renameat2 / fsync-dir
/// sequence this performs. Three details on top of it:
///
/// - **Symlinks are kept.** When `path` is a symlink (a dotfiles repo
///   linking `settings.toml`, say) the link is followed to the real file,
///   and the temp file is written in *that* file's directory and renamed
///   over it, so the link still points at the new content instead of
///   being replaced by a regular file.
/// - **The existing file's mode is kept** (and its owner, where the
///   process may set it): the temp file gets them before the rename, so a
///   `0600` file stays `0600`.
/// - **No temp file is left behind** on any error after it was created.
///
/// The target's parent directory is created if it does not exist.
pub fn atomic_write(path: &Path, contents: &str) -> Result<()> {
    let write_err = |source: std::io::Error| ConfigError::Write {
        path: path.to_path_buf(),
        source,
    };
    let target = resolve_symlinks(path).map_err(write_err)?;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(write_err)?;

    let file_name = target.file_name().ok_or_else(|| {
        write_err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "config path has no file name",
        ))
    })?;
    let tmp_name = tmp_file_name(file_name);

    let dir_fd = rustix::fs::open(parent, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())
        .map_err(|e| write_err(e.into()))?;
    // The file being replaced, if any: its mode and owner carry over.
    let existing = rustix::fs::statat(&dir_fd, file_name, rustix::fs::AtFlags::empty()).ok();

    let tmp_fd = rustix::fs::openat(
        &dir_fd,
        &tmp_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH,
    )
    .map_err(|e| write_err(e.into()))?;

    // From here on the temp file exists: remove it on any failure.
    let result = (|| -> std::io::Result<()> {
        if let Some(stat) = &existing {
            let mode = Mode::from_raw_mode(stat.st_mode) & Mode::from_raw_mode(0o7777);
            rustix::fs::fchmod(&tmp_fd, mode)?;
            let (uid, gid) = (stat.st_uid, stat.st_gid);
            // Best effort: an unprivileged process may only keep its own
            // owner and groups it belongs to; EPERM leaves the defaults.
            match rustix::fs::fchown(
                &tmp_fd,
                Some(rustix::fs::Uid::from_raw(uid)),
                Some(rustix::fs::Gid::from_raw(gid)),
            ) {
                Ok(()) | Err(rustix::io::Errno::PERM) => {}
                Err(err) => return Err(err.into()),
            }
        }
        let mut file = std::fs::File::from(tmp_fd);
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        // Atomically replace the target with the temp file.
        rustix::fs::renameat_with(&dir_fd, &tmp_name, &dir_fd, file_name, RenameFlags::empty())?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = rustix::fs::unlinkat(&dir_fd, &tmp_name, rustix::fs::AtFlags::empty());
        return Err(write_err(err));
    }
    // Make the directory-entry update itself durable.
    rustix::fs::fsync(dir_fd.as_fd()).map_err(|e| write_err(e.into()))?;
    Ok(())
}

/// `path` with every symlink in its final component followed (up to 40
/// hops, the kernel's own limit), so a write lands on the real file. A
/// path that does not exist yet, or is not a link, comes back unchanged;
/// a dangling link resolves to the file it names.
fn resolve_symlinks(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = std::fs::read_link(&current)?;
                current = match current.parent() {
                    Some(dir) if link.is_relative() => dir.join(link),
                    _ => link,
                };
            }
            Ok(_) => return Ok(current),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(current),
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::other("too many levels of symbolic links"))
}

/// Writes `contents` verbatim to a new backup file, fsync'd for durability,
/// per `docs/config-schema.md`'s migration backup naming
/// (`<file>.v<N>.bak-<unix_ts>`).
pub fn write_backup(backup_path: &Path, contents: &str) -> Result<()> {
    let mut file = std::fs::File::create(backup_path).map_err(|source| ConfigError::Backup {
        path: backup_path.to_path_buf(),
        source,
    })?;
    file.write_all(contents.as_bytes())
        .map_err(|source| ConfigError::Backup {
            path: backup_path.to_path_buf(),
            source,
        })?;
    file.sync_all().map_err(|source| ConfigError::Backup {
        path: backup_path.to_path_buf(),
        source,
    })?;
    Ok(())
}

/// Builds `<original>.v<schema_version>.bak-<unix_ts>` next to `path`, per
/// `docs/config-schema.md`'s migration section.
pub fn backup_path(path: &Path, from_version: u32, unix_ts: u64) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    path.with_file_name(format!("{file_name}.v{from_version}.bak-{unix_ts}"))
}

fn tmp_file_name(file_name: &std::ffi::OsStr) -> std::ffi::OsString {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut name = file_name.to_os_string();
    name.push(format!(".tmp-{pid}-{nanos}"));
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_then_read_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        atomic_write(&path, "schema_version = 1\n").unwrap();
        assert_eq!(read_to_string(&path).unwrap(), "schema_version = 1\n");

        // Overwrite: no leftover temp files, content fully replaced.
        atomic_write(&path, "schema_version = 2\n").unwrap();
        assert_eq!(read_to_string(&path).unwrap(), "schema_version = 2\n");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp file(s) leaked: {leftovers:?}");
    }

    /// A symlinked config file stays a symlink, and the file it points
    /// at gets the new content.
    #[test]
    fn atomic_write_through_a_symlink_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("dotfiles");
        std::fs::create_dir(&real_dir).unwrap();
        let real = real_dir.join("settings.toml");
        std::fs::write(&real, "old\n").unwrap();
        let link = dir.path().join("settings.toml");
        std::os::unix::fs::symlink("dotfiles/settings.toml", &link).unwrap();

        atomic_write(&link, "new\n").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new\n");
        let leftovers = std::fs::read_dir(&real_dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp-")
            })
            .count();
        assert_eq!(leftovers, 0);
    }

    /// A `0600` file stays `0600` after a rewrite.
    #[test]
    fn atomic_write_keeps_the_existing_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        atomic_write(&path, "new\n").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600);
    }

    /// A failed rename (the target name is a non-empty directory) leaves
    /// no temp file behind.
    #[test]
    fn a_failed_write_removes_its_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), "x").unwrap();
        assert!(atomic_write(&path, "new\n").is_err());
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp-")
            })
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn backup_path_matches_documented_naming() {
        let p = backup_path(
            Path::new("/home/x/.config/duet/settings.toml"),
            0,
            1_700_000_000,
        );
        assert_eq!(
            p,
            PathBuf::from("/home/x/.config/duet/settings.toml.v0.bak-1700000000")
        );
    }
}
