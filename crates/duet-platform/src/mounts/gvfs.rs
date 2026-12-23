// SPDX-License-Identifier: MIT
//! GVFS mounts, surfaced through `gvfsd-fuse` (FR-VFS-07).
//!
//! GVFS exposes each of its mounts as a directory under
//! `$XDG_RUNTIME_DIR/gvfs` named after the mount spec, e.g.
//! `sftp:host=example.org,user=me` or `mtp:host=Google_Pixel_7_1A2B3C`.
//! Listing that directory is all Duet needs to *reach* the mounts (ADR-005:
//! no GIO); the names are parsed only to give them a readable label. The
//! directory is a FUSE mount whose daemon can hang, so the listing runs on
//! the blocking pool under a timeout (see `mod.rs`).

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use super::display_text;

/// Most GVFS entries read from the directory.
const MAX_ENTRIES: usize = 1024;

/// What a GVFS mount is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GvfsKind {
    /// A network share or server (sftp, smb, dav, ftp, nfs, afp, ...).
    Network,
    /// A media device: phone or camera over MTP/PTP, an iOS device.
    MediaDevice,
    /// Anything else (archive mounts, `recent:`, ...).
    Other,
}

/// One GVFS mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GvfsMount {
    /// The directory's name, as GVFS wrote it.
    pub name: OsString,
    /// Full path to the mount's directory.
    pub path: PathBuf,
    /// The URI scheme (`sftp`, `smb-share`, `mtp`, ...).
    pub scheme: String,
    /// A readable label (`me@example.org`, `media on nas`).
    pub label: String,
    /// Classification.
    pub kind: GvfsKind,
}

/// `$XDG_RUNTIME_DIR/gvfs`, when the variable is set to an absolute path.
pub fn default_gvfs_dir() -> Option<PathBuf> {
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    runtime.is_absolute().then(|| runtime.join("gvfs"))
}

/// List the GVFS mounts in `dir`. Blocking. A missing directory is an
/// empty list, not an error (GVFS is not running).
pub fn list_gvfs(dir: &Path) -> io::Result<Vec<GvfsMount>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for entry in entries.take(MAX_ENTRIES) {
        let entry = entry?;
        let name = entry.file_name();
        out.push(describe(dir, name));
    }
    out.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.name.cmp(&b.name)));
    Ok(out)
}

fn describe(dir: &Path, name: OsString) -> GvfsMount {
    let path = dir.join(&name);
    let raw = String::from_utf8_lossy(name.as_bytes()).into_owned();
    let (scheme, label) = match parse_spec(&raw) {
        Some((scheme, params)) => {
            let get = |k: &str| {
                params
                    .iter()
                    .find(|(key, _)| key == k)
                    .map(|(_, v)| v.as_str())
            };
            let label = label_for(&scheme, &get).unwrap_or_else(|| raw.clone());
            (scheme, label)
        }
        None => (String::new(), raw.clone()),
    };
    let kind = match scheme.as_str() {
        "sftp" | "ftp" | "ftps" | "dav" | "davs" | "dav+sd" | "davs+sd" | "smb-share"
        | "smb-server" | "nfs" | "afp-volume" | "afp-server" | "google-drive" | "onedrive" => {
            GvfsKind::Network
        }
        "mtp" | "gphoto2" | "afc" => GvfsKind::MediaDevice,
        _ => GvfsKind::Other,
    };
    GvfsMount {
        name,
        path,
        scheme,
        label: display_text(&label),
        kind,
    }
}

fn label_for<'a>(scheme: &str, get: &impl Fn(&str) -> Option<&'a str>) -> Option<String> {
    let host = get("host").or_else(|| get("server"));
    match scheme {
        "smb-share" => {
            let share = get("share")?;
            Some(match host {
                Some(server) => format!("{share} on {server}"),
                None => share.to_owned(),
            })
        }
        "mtp" | "gphoto2" | "afc" => host.map(|h| h.replace('_', " ")),
        _ => {
            let host = host?;
            let mut label = match get("user") {
                Some(user) => format!("{user}@{host}"),
                None => host.to_owned(),
            };
            if let Some(port) = get("port") {
                label.push(':');
                label.push_str(port);
            }
            Some(label)
        }
    }
}

/// Split `scheme:key=value,key=value` (values percent-encoded).
fn parse_spec(raw: &str) -> Option<(String, Vec<(String, String)>)> {
    let (scheme, rest) = raw.split_once(':')?;
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    {
        return None;
    }
    let params = rest
        .split(',')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((k.to_owned(), percent_decode(v)))
        })
        .collect();
    Some((scheme.to_owned(), params))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = bytes.get(i + 1..i + 3)
            && let Ok(hex) = std::str::from_utf8(hex)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(name: &str) -> (String, GvfsKind) {
        let m = describe(Path::new("/run/user/1000/gvfs"), name.into());
        (m.label, m.kind)
    }

    #[test]
    fn labels() {
        assert_eq!(
            label("sftp:host=example.org,user=me"),
            ("me@example.org".into(), GvfsKind::Network)
        );
        assert_eq!(
            label("sftp:host=example.org,port=2222"),
            ("example.org:2222".into(), GvfsKind::Network)
        );
        assert_eq!(
            label("smb-share:server=nas,share=media"),
            ("media on nas".into(), GvfsKind::Network)
        );
        assert_eq!(
            label("mtp:host=Google_Pixel_7_1A2B3C"),
            ("Google Pixel 7 1A2B3C".into(), GvfsKind::MediaDevice)
        );
        assert_eq!(
            label("gphoto2:host=%5Busb%3A001%2C005%5D"),
            ("[usb:001,005]".into(), GvfsKind::MediaDevice)
        );
        assert_eq!(
            label("dav:host=cloud.example.org,ssl=true,user=me,prefix=%2Fremote.php"),
            ("me@cloud.example.org".into(), GvfsKind::Network)
        );
    }

    #[test]
    fn unparseable_names_fall_back_to_the_raw_name() {
        assert_eq!(label("weird name"), ("weird name".into(), GvfsKind::Other));
        assert_eq!(
            label("sftp:nohost"),
            ("sftp:nohost".into(), GvfsKind::Network)
        );
        assert_eq!(label(":host=x"), (":host=x".into(), GvfsKind::Other));
    }

    #[test]
    fn control_characters_are_not_displayed() {
        let (l, _) = label("sftp:host=evil%1B%5B2J%E2%80%AEtxt.exe,user=a");
        assert!(!l.chars().any(|c| c.is_control()));
        assert!(!l.contains('\u{202E}'));
    }

    #[test]
    fn lists_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sftp:host=b.example,user=me")).unwrap();
        fs::create_dir(dir.path().join("smb-share:server=a,share=s")).unwrap();
        let mounts = list_gvfs(dir.path()).unwrap();
        let labels: Vec<_> = mounts.iter().map(|m| m.label.as_str()).collect();
        assert_eq!(labels, ["me@b.example", "s on a"]);
        assert_eq!(
            mounts[0].path,
            dir.path().join("sftp:host=b.example,user=me")
        );
    }

    #[test]
    fn missing_directory_is_empty() {
        assert!(
            list_gvfs(Path::new("/nonexistent/gvfs"))
                .unwrap()
                .is_empty()
        );
    }
}
