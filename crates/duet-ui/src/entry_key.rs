// SPDX-License-Identifier: MIT
//! What an entry of a listing is found again by: after a reread, on the way
//! back to a folder, from a search result.
//!
//! A name that is not valid UTF-8 is listed with `U+FFFD` in the place of
//! what cannot be shown (`duet_types::Metadata::name_is_lossy`), and another
//! file can really have that name. The key of such an entry is its name with
//! a NUL after it, which no name has, so a key never leads to the look-alike.
//! Two names that are both not valid and look the same have one key: no
//! command works on either.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::Path;

use duet_index::EntryStore;
use duet_types::EntryId;

const LOSSY: char = '\0';

/// The key of an entry listed as `name`.
pub(crate) fn entry_key(name: &str, lossy: bool) -> Cow<'_, str> {
    if lossy {
        Cow::Owned(format!("{name}{LOSSY}"))
    } else {
        Cow::Borrowed(name)
    }
}

/// The key of entry `id`.
pub(crate) fn key_of(entries: &EntryStore, id: EntryId) -> Cow<'_, str> {
    entry_key(entries.name(id), entries.flags(id).name_lossy())
}

/// The key of the entry that is really called `name`, or, in a flat listing,
/// has that path.
pub(crate) fn os_key(name: &OsStr) -> String {
    match name.to_str() {
        Some(name) => name.to_string(),
        None => entry_key(&name.to_string_lossy(), true).into_owned(),
    }
}

/// Whether the entry's name is not what it is listed as.
pub(crate) fn is_lossy(key: &str) -> bool {
    key.ends_with(LOSSY)
}

/// What the entry is listed as.
pub(crate) fn listed_name(key: &str) -> &str {
    key.trim_end_matches(LOSSY)
}

/// The key of the entry `key` of `folder`, in a flat listing from above it.
pub(crate) fn below(folder: &Path, key: &str) -> String {
    if folder.as_os_str().is_empty() {
        return key.to_string();
    }
    let path = format!("{}/{}", folder.to_string_lossy(), listed_name(key));
    entry_key(&path, is_lossy(key) || folder.to_str().is_none()).into_owned()
}

/// The key of the folder at the top that an entry of a flat listing is in, or
/// of the entry itself. Which part of a path is not valid is not known: a
/// first one that may be it is taken for it.
pub(crate) fn top_of(key: &str) -> String {
    let path = listed_name(key);
    let top = path.split('/').next().unwrap_or(path);
    let lossy = is_lossy(key) && top.contains(char::REPLACEMENT_CHARACTER);
    entry_key(top, lossy).into_owned()
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt as _;

    use super::*;

    #[test]
    fn a_key_tells_a_name_from_its_look_alike() {
        let broken = os_key(OsStr::from_bytes(b"a\xffb"));
        let real = os_key(OsStr::new("a\u{FFFD}b"));
        assert_eq!(real, "a\u{FFFD}b");
        assert_ne!(broken, real);
        assert_eq!(listed_name(&broken), real);
        assert!(is_lossy(&broken) && !is_lossy(&real));
    }

    #[test]
    fn keys_of_flat_listings() {
        let folder = Path::new(OsStr::from_bytes(b"d\xff"));
        let inside = below(folder, "f");
        assert_eq!(inside, os_key(folder.join("f").as_os_str()));
        assert_eq!(below(Path::new(""), "f"), "f");
        assert_eq!(below(Path::new("d"), "f"), "d/f");
        assert_eq!(top_of(&inside), os_key(folder.as_os_str()));
        assert_eq!(top_of("d\u{FFFD}/f"), "d\u{FFFD}");
        let file = os_key(OsStr::from_bytes(b"d/f\xff"));
        assert_eq!(top_of(&file), "d");
    }
}
