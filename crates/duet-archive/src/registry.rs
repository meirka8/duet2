// SPDX-License-Identifier: MIT
//! The set of archive formats: probing a file for one, and registering
//! them all with a mount table.

use std::sync::Arc;

use duet_types::{Caps, Result, VPath};
use duet_vfs::{FileSystem, MountProvider, MountTable};
use tokio::io::AsyncReadExt;

use crate::format::{ArchiveFormat, ArchiveProvider, Probe};
use crate::limits::ArchiveLimits;
use crate::sfx;

/// The scheme of the zip format, which alone can be at a program's end.
const ZIP: &str = "zip";

/// A format with its index type erased, for the registry.
trait AnyFormat: Send + Sync {
    fn scheme(&self) -> &'static str;
    fn probe_len(&self) -> usize;
    fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe;
    fn provider(&self, limits: ArchiveLimits) -> Arc<dyn MountProvider>;
}

struct Erased<F: ArchiveFormat + Clone>(F);

impl<F: ArchiveFormat + Clone> AnyFormat for Erased<F> {
    fn scheme(&self) -> &'static str {
        self.0.scheme()
    }

    fn probe_len(&self) -> usize {
        self.0.probe_len()
    }

    fn probe(&self, head: &[u8], file_name: Option<&str>) -> Probe {
        self.0.probe(head, file_name)
    }

    fn provider(&self, limits: ArchiveLimits) -> Arc<dyn MountProvider> {
        Arc::new(ArchiveProvider::new(self.0.clone(), limits))
    }
}

/// The archive formats Duet knows.
#[derive(Clone, Default)]
pub struct Formats {
    formats: Vec<Arc<dyn AnyFormat>>,
}

impl std::fmt::Debug for Formats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.formats.iter().map(|x| x.scheme()))
            .finish()
    }
}

impl Formats {
    /// No formats.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Every built-in format.
    pub fn builtin() -> Self {
        let formats = Self::empty()
            .with(crate::ar::ArFormat)
            .with(crate::zip::ZipFormat)
            .with(crate::tar::TarFormat::default())
            .with(crate::deb::DebFormat::default())
            .with(crate::rpm::RpmFormat::default())
            .with(crate::iso::IsoFormat);
        #[cfg(feature = "cab")]
        let formats = formats.with(crate::cab::CabFormat::default());
        #[cfg(feature = "sevenz")]
        let formats = formats.with(crate::sevenz::SevenZFormat::default());
        formats
    }

    /// Adds `format` (later additions win ties in [`Self::detect`]).
    pub fn with<F: ArchiveFormat + Clone>(mut self, format: F) -> Self {
        self.formats.push(Arc::new(Erased(format)));
        self
    }

    pub fn schemes(&self) -> Vec<&'static str> {
        self.formats.iter().map(|f| f.scheme()).collect()
    }

    /// Bytes [`Self::detect`] wants to see.
    pub fn probe_len(&self) -> usize {
        self.formats
            .iter()
            .map(|f| f.probe_len())
            .max()
            .unwrap_or(0)
    }

    /// The scheme of the format `head` (a file's first
    /// [`Self::probe_len`] bytes) and `file_name` look most like: magic
    /// bytes beat an extension, a specialised format beats a general one
    /// with the same magic. `None` if nothing matches.
    pub fn detect(&self, head: &[u8], file_name: Option<&str>) -> Option<&'static str> {
        let mut best: Option<(Probe, &'static str)> = None;
        for f in &self.formats {
            let p = f.probe(head, file_name);
            if p > Probe::No && best.is_none_or(|(b, _)| p >= b) {
                best = Some((p, f.scheme()));
            }
        }
        best.map(|(_, s)| s)
    }

    /// Reads the head of `path` in `fs` and [`Self::detect`]s its format.
    /// Runs on the core runtime (it reads the file). `None` for anything
    /// but a regular file (symlinks followed), whatever its name: a FIFO is
    /// not waited for, a device not read.
    ///
    /// A program (`MZ` or ELF) that no format claims by its content is also
    /// checked for a zip archive at its end: a self-extracting archive.
    /// That reads at most 64 KiB more, and is only done where a seek is
    /// cheap (`Caps::RANDOM_READ | Caps::CHEAP_SEEK` for `path`): a program
    /// in a compressed archive or on a stream would have to be read whole,
    /// so it is not recognised there. The router knows the capabilities of
    /// open mounts only: hold a lease on `path`'s when asking through it.
    pub async fn detect_at(
        &self,
        fs: &dyn FileSystem,
        path: &VPath,
    ) -> Result<Option<&'static str>> {
        let mut head = Vec::with_capacity(self.probe_len());
        let io_err = |e| Box::new(duet_types::VfsError::from_io(e).with_path(path.clone()));
        let Some(mut r) = fs.open_regular(path).await? else {
            return Ok(None);
        };
        (&mut r)
            .take(self.probe_len() as u64)
            .read_to_end(&mut head)
            .await
            .map_err(io_err)?;
        let seekable = Caps::RANDOM_READ | Caps::CHEAP_SEEK;
        if sfx::is_program(&head)
            // Not by the name: what a program is called says nothing about
            // what is appended to it.
            && self.detect(&head, None).is_none()
            && self.formats.iter().any(|f| f.scheme() == ZIP)
            && fs.caps_for(path).contains(seekable)
            && sfx::zip_at_the_end(&mut r).await.map_err(io_err)?
        {
            return Ok(Some(ZIP));
        }
        Ok(self.detect(&head, path.inner().file_name()))
    }

    /// Registers a provider for every format with `table`, each enforcing
    /// `limits`.
    pub fn register_all(&self, table: &MountTable, limits: ArchiveLimits) -> Result<()> {
        for f in &self.formats {
            table.register_provider(f.provider(limits))?;
        }
        Ok(())
    }
}

/// Whether `name` ends with `.ext` for one of `exts`, ignoring ASCII case.
pub fn has_extension(name: Option<&str>, exts: &[&str]) -> bool {
    let Some(name) = name else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    exts.iter().any(|e| {
        lower.len() > e.len() + 1
            && lower.ends_with(e)
            && lower.as_bytes()[lower.len() - e.len() - 1] == b'.'
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_matching_ignores_case_and_needs_a_dot() {
        assert!(has_extension(Some("libfoo.A"), &["a"]));
        assert!(has_extension(Some("x.tar.gz"), &["tar.gz"]));
        assert!(!has_extension(Some("a"), &["a"]));
        assert!(!has_extension(Some(".a"), &["a"]));
        assert!(!has_extension(Some("data"), &["a"]));
        assert!(!has_extension(None, &["a"]));
    }

    #[test]
    fn builtin_detects_ar_by_magic_and_extension() {
        let f = Formats::builtin();
        assert_eq!(f.detect(b"!<arch>\n", None), Some("ar"));
        assert_eq!(f.detect(b"!<arch>\n", Some("x.bin")), Some("ar"));
        assert_eq!(f.detect(b"garbage!", Some("lib.a")), Some("ar"));
        assert_eq!(f.detect(b"garbage!", Some("x.txt")), None);
        assert_eq!(f.detect(b"", None), None);
        assert!(f.probe_len() >= 8);
    }
}
