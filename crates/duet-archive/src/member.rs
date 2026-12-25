// SPDX-License-Identifier: MIT
//! `MemberPath` — the one sanitiser every archive format's member names go
//! through (T-6.1.2; design.md §13 "zip-slip and absolute-path members
//! rejected").
//!
//! A member name is attacker-controlled bytes. Nothing in Duet joins one
//! onto a real path: a format hands the raw bytes to [`MemberPath::parse`],
//! and only the components that come out of it ever name an entry of the
//! archive's directory tree. Extraction (T-6.1.9) copies from that tree
//! through the ordinary copy engine, so a name that never became a
//! `MemberPath` can never become a destination.
//!
//! # Policy
//!
//! Rejected (the member is left out of the tree and recorded in
//! [`crate::ArchiveIndex::rejected`] with the reason):
//! - a NUL byte anywhere (C-string truncation tricks);
//! - names that do not decode in the format's [`NameEncoding`];
//! - absolute names (`/etc/passwd`, and `\x` when backslash is a
//!   separator or the name starts with one);
//! - a drive prefix (`C:`, `C:\`, `c:foo`): Windows-made archives;
//! - any `..` component, including one hidden behind a backslash when the
//!   format treats `\` literally (`a\..\..\x` is rejected, since a Windows
//!   extractor would climb with it); for formats where `\` is a separator
//!   (made on Windows), also a component of only dots and whitespace with
//!   two or more dots (`.. `, `..\t`, `...`), which Win32 trims to `..`;
//! - a raw name longer than 4 × `max_path_len` bytes, before it is decoded;
//! - a component longer than `max_component_len` bytes (255), a path longer
//!   than `max_path_len` (4096) or deeper than `max_depth` (256);
//! - a name that is empty once neutralised (`.`, `./`), except a
//!   directory's: that is the archive's root itself, neither listed nor
//!   counted as left out.
//!
//! Neutralised (accepted in normalised form): empty components (`a//b`),
//! `.` components (`./a/./b`), a trailing `/` (taken as "this is a
//! directory"), and, for formats that declare it, `\` as a separator.
//!
//! Accepted names are plain components but not necessarily printable:
//! they may contain newlines and other control characters, bidirectional
//! overrides (U+202E), or start with `-`. Anything that shows a name (the
//! UI) or hands it to a command line must escape it.
//!
//! What the tree does with accepted names (duplicates, a file where a
//! directory is needed, case collisions) is decided in [`crate::index`].

use std::fmt;

use crate::limits::ArchiveLimits;

/// How a format's member names are encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameEncoding {
    /// UTF-8 only; anything else is rejected.
    Utf8,
    /// IBM code page 437 (zip without the UTF-8 flag).
    Cp437,
    /// UTF-8 when the bytes are valid UTF-8, else CP437: Unix archives
    /// whose names are bytes, usually UTF-8 (ar, tar). Every byte string
    /// decodes, so no member is lost to its encoding; a name in another
    /// 8-bit code page shows up mis-decoded rather than not at all.
    Utf8OrCp437,
    /// UTF-8 when valid, else Windows-1252: formats of Windows, whose tools
    /// write names in the system's own ("ANSI") code page. Every byte string
    /// decodes, as above.
    Utf8OrWindows1252,
}

/// How a format's member names are spelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameOptions {
    pub encoding: NameEncoding,
    /// `\` separates components (zip made on Windows). When `false` a
    /// backslash is an ordinary character, except that `..` between
    /// backslashes is still refused.
    pub backslash_is_separator: bool,
}

impl NameOptions {
    pub const UNIX: NameOptions = NameOptions {
        encoding: NameEncoding::Utf8OrCp437,
        backslash_is_separator: false,
    };
}

/// Why a member was left out of an archive's tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RejectReason {
    Nul,
    InvalidEncoding,
    Empty,
    Absolute,
    DrivePrefix,
    Traversal,
    ComponentTooLong {
        len: usize,
        max: usize,
    },
    PathTooLong {
        len: usize,
        max: usize,
    },
    /// Too long, found without measuring all of it: at least `len` bytes.
    PathTooLongAtLeast {
        len: usize,
        max: usize,
    },
    TooDeep {
        depth: usize,
        max: usize,
    },
    /// A later member of the same path replaced this one.
    Shadowed,
    /// The path is also a directory (another member lies below it); the
    /// directory wins.
    NotADirectory,
    /// A symbolic link whose target is unusable (NUL, undecodable, too
    /// long).
    BadLinkTarget,
    /// An update archive's note that a file is to be deleted (a 7z
    /// "anti-item").
    DeleteMarker,
    /// The archive does not say how large the file is, and it takes
    /// unpacking to find out.
    UnknownSize,
    /// A file, link or device whose name ends in `/`, which only a
    /// directory's does.
    NamedAsDirectory,
    /// Something only one format has, put in words that follow "left out: ".
    Other(&'static str),
}

impl fmt::Display for RejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RejectReason::Nul => f.write_str("the name contains a NUL byte"),
            RejectReason::InvalidEncoding => f.write_str("the name is not valid text"),
            RejectReason::Empty => f.write_str("the name is empty"),
            RejectReason::Absolute => f.write_str("the name is an absolute path"),
            RejectReason::DrivePrefix => f.write_str("the name starts with a drive letter"),
            RejectReason::Traversal => {
                f.write_str("the name contains '..' and would point outside the archive")
            }
            RejectReason::ComponentTooLong { len, max } => {
                write!(f, "a name component is {len} bytes long (limit {max})")
            }
            RejectReason::PathTooLong { len, max } => {
                write!(f, "the path is {len} bytes long (limit {max})")
            }
            RejectReason::PathTooLongAtLeast { len, max } => {
                write!(f, "the path is at least {len} bytes long (limit {max})")
            }
            RejectReason::TooDeep { depth, max } => {
                write!(f, "the path is {depth} levels deep (limit {max})")
            }
            RejectReason::Shadowed => {
                f.write_str("a later member with the same name replaces this one")
            }
            RejectReason::NotADirectory => {
                f.write_str("other members lie below it, so it is shown as a directory")
            }
            RejectReason::BadLinkTarget => f.write_str("the link target is not usable"),
            RejectReason::DeleteMarker => {
                f.write_str("it marks a file to be deleted and has no contents")
            }
            RejectReason::UnknownSize => f.write_str("the archive does not say how large it is"),
            RejectReason::NamedAsDirectory => {
                f.write_str("its name is a directory\u{2019}s, and it is not one")
            }
            RejectReason::Other(what) => f.write_str(what),
        }
    }
}

/// A sanitised member path: non-empty, every component a plain name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberPath {
    components: Vec<Box<str>>,
    dir_hint: bool,
}

impl MemberPath {
    /// Sanitises `raw` under `opts` and `limits` (see the module docs for
    /// the policy).
    pub fn parse(
        raw: &[u8],
        opts: &NameOptions,
        limits: &ArchiveLimits,
    ) -> Result<MemberPath, RejectReason> {
        // Before any copy or decode: a name this long cannot be accepted
        // whatever it decodes to (UTF-8 is at most 4 bytes a character).
        if raw.len() > limits.max_path_len.saturating_mul(4) {
            return Err(RejectReason::PathTooLong {
                len: raw.len(),
                max: limits.max_path_len,
            });
        }
        let name = decode_name(raw, opts.encoding)?;
        let unified;
        let name = if opts.backslash_is_separator {
            unified = name.replace('\\', "/");
            unified.as_str()
        } else {
            name.as_str()
        };
        if name.starts_with('/') || name.starts_with('\\') {
            return Err(RejectReason::Absolute);
        }
        let b = name.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return Err(RejectReason::DrivePrefix);
        }
        let mut components: Vec<Box<str>> = Vec::new();
        let mut len = 0usize;
        for c in name.split('/') {
            if c.is_empty() || c == "." {
                continue;
            }
            if c == ".." || (!opts.backslash_is_separator && c.split('\\').any(|p| p == "..")) {
                return Err(RejectReason::Traversal);
            }
            // Windows strips trailing spaces and dots from a component, so
            // `.. `, `..\t` or `...` climb there too; formats made on
            // Windows refuse anything that is only dots and blanks.
            if opts.backslash_is_separator && windows_dot_alias(c) {
                return Err(RejectReason::Traversal);
            }
            if c.len() > limits.max_component_len {
                return Err(RejectReason::ComponentTooLong {
                    len: c.len(),
                    max: limits.max_component_len,
                });
            }
            len += c.len() + 1;
            if len - 1 > limits.max_path_len {
                return Err(RejectReason::PathTooLong {
                    len: name.len(),
                    max: limits.max_path_len,
                });
            }
            if components.len() == limits.max_depth {
                return Err(RejectReason::TooDeep {
                    depth: name
                        .split('/')
                        .filter(|c| !c.is_empty() && *c != ".")
                        .count(),
                    max: limits.max_depth,
                });
            }
            components.push(c.into());
        }
        if components.is_empty() {
            return Err(RejectReason::Empty);
        }
        Ok(MemberPath {
            components,
            dir_hint: name.ends_with('/'),
        })
    }

    /// This path within `folder`, a plain name.
    pub(crate) fn below(mut self, folder: &str) -> MemberPath {
        self.components.insert(0, folder.into());
        self
    }

    /// The components, root first.
    pub fn components(&self) -> &[Box<str>] {
        &self.components
    }

    /// The raw name ended with `/` (zip's and tar's way to mark a
    /// directory).
    pub fn is_dir_hint(&self) -> bool {
        self.dir_hint
    }

    /// Total bytes of the components.
    pub fn name_bytes(&self) -> usize {
        self.components.iter().map(|c| c.len()).sum()
    }
}

impl fmt::Display for MemberPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, c) in self.components.iter().enumerate() {
            if i > 0 {
                f.write_str("/")?;
            }
            f.write_str(c)?;
        }
        Ok(())
    }
}

/// A component Windows would read as `.` or `..` (only dots and
/// whitespace, at least two dots).
fn windows_dot_alias(c: &str) -> bool {
    c.chars().all(|ch| ch == '.' || ch.is_whitespace()) && c.matches('.').count() >= 2
}

/// Decodes raw name bytes. A NUL byte is refused before decoding (CP437
/// would otherwise turn it into a NUL character).
pub fn decode_name(raw: &[u8], encoding: NameEncoding) -> Result<String, RejectReason> {
    if raw.contains(&0) {
        return Err(RejectReason::Nul);
    }
    match encoding {
        NameEncoding::Utf8 => std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| RejectReason::InvalidEncoding),
        NameEncoding::Cp437 => Ok(cp437(raw)),
        NameEncoding::Utf8OrCp437 => match std::str::from_utf8(raw) {
            Ok(s) => Ok(s.to_owned()),
            Err(_) => Ok(cp437(raw)),
        },
        NameEncoding::Utf8OrWindows1252 => match std::str::from_utf8(raw) {
            Ok(s) => Ok(s.to_string()),
            Err(_) => Ok(raw.iter().map(|&b| windows_1252(b)).collect()),
        },
    }
}

/// A symbolic link member's target, decoded and bounded. The target is
/// kept as text and never followed outside the archive (see
/// [`crate::index`]).
pub fn decode_link_target(
    raw: &[u8],
    encoding: NameEncoding,
    limits: &ArchiveLimits,
) -> Result<String, RejectReason> {
    if raw.is_empty() || raw.len() > limits.max_path_len {
        return Err(RejectReason::BadLinkTarget);
    }
    decode_name(raw, encoding).map_err(|_| RejectReason::BadLinkTarget)
}

/// A rejected name in printable form: lossy UTF-8, control characters
/// escaped, at most 256 characters.
pub fn display_raw(raw: &[u8]) -> String {
    const MAX: usize = 256;
    // Never decode more than a bounded prefix of a hostile name.
    let raw = &raw[..raw.len().min(1024)];
    let lossy = String::from_utf8_lossy(raw);
    let mut out = String::new();
    for (n, ch) in lossy.chars().enumerate() {
        if n == MAX {
            out.push('…');
            break;
        }
        if ch.is_control() {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
    out
}

/// The upper half of code page 437 (the lower half is ASCII).
const CP437_HIGH: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', //
    'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', //
    'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', //
    '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐', //
    '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧', //
    '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀', //
    'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩', //
    '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{a0}',
];

fn windows_1252(byte: u8) -> char {
    // As Latin-1 but for these; the five it lacks stay control characters,
    // as Windows has them.
    const FROM_0X80: [char; 32] = [
        '\u{20ac}', '\u{81}', '\u{201a}', '\u{192}', '\u{201e}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{2c6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8d}', '\u{17d}',
        '\u{8f}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}',
        '\u{2014}', '\u{2dc}', '\u{2122}', '\u{161}', '\u{203a}', '\u{153}', '\u{9d}', '\u{17e}',
        '\u{178}',
    ];
    match byte {
        0x80..=0x9f => FROM_0X80[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}

fn cp437(raw: &[u8]) -> String {
    raw.iter()
        .map(|&b| {
            if b < 0x80 {
                b as char
            } else {
                CP437_HIGH[(b - 0x80) as usize]
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const L: ArchiveLimits = ArchiveLimits::DEFAULT;

    fn unix(raw: &str) -> Result<String, RejectReason> {
        MemberPath::parse(raw.as_bytes(), &NameOptions::UNIX, &L).map(|p| p.to_string())
    }

    fn windows(raw: &str) -> Result<String, RejectReason> {
        let o = NameOptions {
            encoding: NameEncoding::Utf8,
            backslash_is_separator: true,
        };
        MemberPath::parse(raw.as_bytes(), &o, &L).map(|p| p.to_string())
    }

    #[test]
    fn ordinary_names_pass_unchanged() {
        assert_eq!(unix("a/b/c.txt").unwrap(), "a/b/c.txt");
        assert_eq!(unix("日本語/ファイル").unwrap(), "日本語/ファイル");
        assert_eq!(unix(".hidden").unwrap(), ".hidden");
        assert_eq!(unix("..hidden").unwrap(), "..hidden");
        assert_eq!(unix("a..b").unwrap(), "a..b");
        assert_eq!(unix("dir:with:colons").unwrap(), "dir:with:colons");
    }

    #[test]
    fn empty_and_dot_components_are_neutralised() {
        assert_eq!(unix("a//b").unwrap(), "a/b");
        assert_eq!(unix("./a/./b/").unwrap(), "a/b");
        assert!(
            MemberPath::parse(b"d/", &NameOptions::UNIX, &L)
                .unwrap()
                .is_dir_hint()
        );
        assert_eq!(unix(""), Err(RejectReason::Empty));
        assert_eq!(unix("."), Err(RejectReason::Empty));
        assert_eq!(unix("./"), Err(RejectReason::Empty));
    }

    #[test]
    fn traversal_is_rejected_wherever_it_hides() {
        for bad in ["..", "../x", "a/../../x", "a/..", "a/b/../c", "./.."] {
            assert_eq!(unix(bad), Err(RejectReason::Traversal), "{bad}");
        }
        // Backslash is literal on Unix formats, but `..` between
        // backslashes still climbs on Windows.
        assert_eq!(unix("a\\..\\..\\x"), Err(RejectReason::Traversal));
        assert_eq!(unix("..\\x"), Err(RejectReason::Traversal));
        assert_eq!(unix("a\\b").unwrap(), "a\\b");
        assert_eq!(windows("a\\..\\x"), Err(RejectReason::Traversal));
        for alias in [".. ", " ..", "..\t", "...", ". .", "a\\.. \\x"] {
            assert_eq!(windows(alias), Err(RejectReason::Traversal), "{alias:?}");
        }
        // Literal-backslash (Unix) formats keep these as ordinary names.
        assert_eq!(unix(".. ").unwrap(), ".. ");
        assert_eq!(windows(".x").unwrap(), ".x");
    }

    #[test]
    fn absolute_and_drive_names_are_rejected() {
        assert_eq!(unix("/etc/passwd"), Err(RejectReason::Absolute));
        assert_eq!(unix("//etc/passwd"), Err(RejectReason::Absolute));
        assert_eq!(unix("\\\\server\\share"), Err(RejectReason::Absolute));
        assert_eq!(windows("\\Windows\\x"), Err(RejectReason::Absolute));
        assert_eq!(unix("C:\\Windows"), Err(RejectReason::DrivePrefix));
        assert_eq!(unix("c:foo"), Err(RejectReason::DrivePrefix));
        assert_eq!(windows("C:/x"), Err(RejectReason::DrivePrefix));
        assert_eq!(windows("dir\\file").unwrap(), "dir/file");
    }

    #[test]
    fn nul_and_bad_encoding_are_rejected() {
        let o = NameOptions::UNIX;
        assert_eq!(
            MemberPath::parse(b"a\0/../../etc", &o, &L),
            Err(RejectReason::Nul)
        );
        let utf8 = NameOptions {
            encoding: NameEncoding::Utf8,
            backslash_is_separator: false,
        };
        assert_eq!(
            MemberPath::parse(b"caf\xe9", &utf8, &L),
            Err(RejectReason::InvalidEncoding)
        );
    }

    #[test]
    fn cp437_decodes_every_high_byte() {
        // "Ç" "ü" "é" in CP437, which is not valid UTF-8.
        let o = NameOptions::UNIX;
        assert_eq!(
            MemberPath::parse(b"\x80\x81\x82.txt", &o, &L)
                .unwrap()
                .to_string(),
            "Çüé.txt"
        );
        assert_eq!(decode_name(b"\xff", NameEncoding::Cp437).unwrap(), "\u{a0}");
        // Valid UTF-8 is preferred.
        assert_eq!(
            decode_name("é".as_bytes(), NameEncoding::Utf8OrCp437).unwrap(),
            "é"
        );
        let windows = |raw: &[u8]| decode_name(raw, NameEncoding::Utf8OrWindows1252).unwrap();
        assert_eq!(windows(b"\x80 M\xfcller\x99.txt"), "€ Müller™.txt");
        assert_eq!(windows("Müller".as_bytes()), "Müller");
        // Such a byte never decodes to a separator.
        for b in 0x80..=0xffu8 {
            for s in [
                decode_name(&[b], NameEncoding::Cp437).unwrap(),
                windows(&[b]),
            ] {
                assert!(!s.contains('/') && !s.contains('\\') && !s.contains('\0'));
            }
        }
    }

    #[test]
    fn length_and_depth_are_capped() {
        let long = "a".repeat(256);
        assert_eq!(
            unix(&long),
            Err(RejectReason::ComponentTooLong { len: 256, max: 255 })
        );
        assert!(unix(&"a".repeat(255)).is_ok());
        let deep = vec!["d"; 257].join("/");
        assert_eq!(
            unix(&deep),
            Err(RejectReason::TooDeep {
                depth: 257,
                max: 256
            })
        );
        assert!(unix(&vec!["d"; 256].join("/")).is_ok());
        let wide = vec!["x".repeat(200); 25].join("/");
        assert!(matches!(unix(&wide), Err(RejectReason::PathTooLong { .. })));
    }

    #[test]
    fn enormous_names_are_refused_before_decoding() {
        let huge = vec![b'a'; L.max_path_len * 4 + 1];
        assert!(matches!(
            MemberPath::parse(&huge, &NameOptions::UNIX, &L),
            Err(RejectReason::PathTooLong { .. })
        ));
        assert!(display_raw(&vec![0xffu8; 16 << 20]).chars().count() <= 257);
    }

    #[test]
    fn display_raw_escapes_controls_and_truncates() {
        assert_eq!(display_raw(b"a\nb\x1b"), "a\\nb\\u{1b}");
        assert_eq!(display_raw(&[b'x'; 300]).chars().count(), 257);
    }

    proptest::proptest! {
        /// Whatever the bytes, an accepted path has only plain components:
        /// no separator, no `.`/`..`, no NUL, nothing empty, within limits.
        #[test]
        fn accepted_paths_are_always_plain(raw in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..64),
                                           backslash in proptest::bool::ANY) {
            let o = NameOptions { encoding: NameEncoding::Utf8OrCp437, backslash_is_separator: backslash };
            if let Ok(p) = MemberPath::parse(&raw, &o, &L) {
                for c in p.components() {
                    proptest::prop_assert!(!c.is_empty());
                    proptest::prop_assert!(&**c != "." && &**c != "..");
                    proptest::prop_assert!(!c.contains('/') && !c.contains('\0'));
                    proptest::prop_assert!(!c.split('\\').any(|x| x == ".."));
                    proptest::prop_assert!(c.len() <= L.max_component_len);
                }
            }
        }

        /// Names made of the dangerous alphabet only are never accepted
        /// with a `..` in them.
        #[test]
        fn dot_slash_soup_never_climbs(raw in "[./\\\\a]{0,24}") {
            if let Ok(p) = MemberPath::parse(raw.as_bytes(), &NameOptions::UNIX, &L) {
                proptest::prop_assert!(!p.to_string().split(['/', '\\']).any(|c| c == ".."));
            }
        }
    }
}
