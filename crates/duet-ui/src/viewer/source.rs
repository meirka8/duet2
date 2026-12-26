// SPDX-License-Identifier: MIT
//! The bytes behind the viewer (T-5.3.6): a positional reader over the
//! open file with a small LRU of 1 MiB chunks, so scrolling a page up
//! and down re-reads nothing and a long line's forward/backward walks
//! hit memory. Only the worker thread ever touches it -- the UI thread
//! does no I/O (design.md §9.6, the UI-thread guard).
//!
//! [`ByteSource`] is the seam the pure engine (`text.rs`, `search.rs`,
//! `hex.rs`) is written against; `Vec<u8>` implements it for the unit
//! tests, [`FileSource`] for real files and, through the archive's
//! filesystem, for files inside archives ([`ViewFile`]).

use std::fs::File;
use std::io::SeekFrom;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::archives::PasswordNeed;
use duet_types::{ErrorKind, VPath, VfsError};
use duet_vfs::{AsyncReadSeek, MountLease};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::sync::watch;

/// Chunk granularity of the cache and of every streaming scan (the
/// index builder, search).
pub(crate) const CHUNK: u64 = 1 << 20;
/// 64 MiB of cache per open viewer at most.
const CACHE_CHUNKS: usize = 64;

pub(crate) trait ByteSource {
    /// The length at open time. A file that grows afterwards is shown
    /// as it was opened (no `tail -f`); reopen to see the rest.
    fn len(&self) -> u64;
    /// `[offset, offset + len)` clamped to the file; shorter than `len`
    /// only at the end.
    fn read(&mut self, offset: u64, len: usize) -> std::io::Result<Vec<u8>>;
}

impl ByteSource for Vec<u8> {
    fn len(&self) -> u64 {
        Vec::len(self) as u64
    }

    fn read(&mut self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let total = Vec::len(self) as u64;
        let start = offset.min(total) as usize;
        let end = offset.saturating_add(len as u64).min(total) as usize;
        Ok(self[start..end].to_vec())
    }
}

/// What a viewer opens. One per open file, so its size does not matter.
#[derive(Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum ViewFile {
    /// A file on disk.
    Local(PathBuf),
    /// A file inside an archive, read through `lease`, which keeps the
    /// archive open for as long as the viewer shows it.
    Archived {
        at: VPath,
        lease: MountLease,
        runtime: tokio::runtime::Handle,
    },
}

impl ViewFile {
    /// Whether a password that does not fit shows only at the file's end.
    pub(crate) fn may_be_noise(&self) -> bool {
        match self {
            ViewFile::Local(_) => false,
            ViewFile::Archived { at, lease, .. } => {
                let traits = lease.fs().content_traits(at);
                traits.encrypted && traits.checked_at_end
            }
        }
    }

    /// The file's own name, for its extension.
    pub(crate) fn name(&self) -> String {
        match self {
            ViewFile::Local(path) => path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            ViewFile::Archived { at, .. } => at.inner().file_name().unwrap_or_default().to_string(),
        }
    }
}

/// Never sent on; every [`FileSource`] gives up its read when the sender is
/// dropped, however slow the archive behind it is.
pub(crate) type StopSignal = watch::Receiver<()>;

enum Reader {
    File(File),
    Member {
        reader: Box<dyn AsyncReadSeek>,
        /// Where `reader` is. A compressed member is cheap to read on and
        /// dear to rewind, so a read that continues does not seek.
        pos: u64,
        runtime: tokio::runtime::Handle,
        stop: StopSignal,
        /// Dropped last: closes the archive when nothing else uses it.
        _lease: MountLease,
    },
}

pub(crate) struct FileSource {
    reader: Reader,
    len: u64,
    /// Most recently used last.
    cache: Vec<(u64, Arc<Vec<u8>>)>,
}

impl FileSource {
    /// Opens `file`. Blocking: from the viewer's own threads only.
    pub(crate) fn open(file: &ViewFile, stop: &StopSignal) -> std::io::Result<Self> {
        let is_a_directory =
            || std::io::Error::new(std::io::ErrorKind::IsADirectory, "is a directory");
        let (reader, len) = match file {
            ViewFile::Local(path) => {
                let file = File::open(path)?;
                let meta = file.metadata()?;
                if meta.is_dir() {
                    return Err(is_a_directory());
                }
                (Reader::File(file), meta.len())
            }
            ViewFile::Archived { at, lease, runtime } => {
                let open = async {
                    let meta = lease.fs().stat(at, true).await?;
                    if meta.kind == duet_types::EntryKind::Directory {
                        return Ok(None);
                    }
                    let reader = lease.fs().open_read(at).await?;
                    Ok::<_, Box<VfsError>>(Some((reader, meta.size)))
                };
                let (reader, len) = until_stopped(runtime, stop, open)?
                    .map_err(|e| std::io::Error::other(*e))?
                    .ok_or_else(is_a_directory)?;
                let reader = Reader::Member {
                    reader,
                    pos: 0,
                    runtime: runtime.clone(),
                    stop: stop.clone(),
                    _lease: lease.clone(),
                };
                (reader, len)
            }
        };
        Ok(Self {
            reader,
            len,
            cache: Vec::new(),
        })
    }

    fn chunk(&mut self, index: u64) -> std::io::Result<Arc<Vec<u8>>> {
        if let Some(pos) = self.cache.iter().position(|(i, _)| *i == index) {
            let entry = self.cache.remove(pos);
            let data = entry.1.clone();
            self.cache.push(entry);
            return Ok(data);
        }
        let start = index * CHUNK;
        let want = self.len.saturating_sub(start).min(CHUNK) as usize;
        let mut buf = vec![0u8; want];
        let mut filled = 0;
        while filled < want {
            match self
                .reader
                .read_at(&mut buf[filled..], start + filled as u64)
            {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        buf.truncate(filled);
        let data = Arc::new(buf);
        if self.cache.len() >= CACHE_CHUNKS {
            self.cache.remove(0);
        }
        self.cache.push((index, data.clone()));
        Ok(data)
    }
}

impl Reader {
    fn read_at(&mut self, buf: &mut [u8], at: u64) -> std::io::Result<usize> {
        match self {
            Reader::File(file) => file.read_at(buf, at),
            Reader::Member {
                reader,
                pos,
                runtime,
                stop,
                ..
            } => {
                let from = *pos;
                let read = async {
                    if from != at {
                        reader.seek(SeekFrom::Start(at)).await?;
                    }
                    reader.read(buf).await
                };
                // Where a failed read left the stream is anyone's guess:
                // the next one seeks.
                *pos = u64::MAX;
                let n = until_stopped(runtime, stop, read)??;
                *pos = at + n as u64;
                Ok(n)
            }
        }
    }
}

/// Runs `work` to its end on `runtime`, or gives up when the viewer closes.
fn until_stopped<T>(
    runtime: &tokio::runtime::Handle,
    stop: &StopSignal,
    work: impl Future<Output = T>,
) -> std::io::Result<T> {
    let mut stop = stop.clone();
    runtime.block_on(async {
        tokio::select! {
            done = work => Ok(done),
            _ = stop.changed() => Err(std::io::Error::other("the viewer was closed")),
        }
    })
}

/// The password `file` cannot be read without, if that is why it failed.
pub(crate) fn password_need(file: &ViewFile, err: &std::io::Error) -> Option<PasswordNeed> {
    match file {
        ViewFile::Local(_) => None,
        ViewFile::Archived { at, .. } => PasswordNeed::reading(at, err),
    }
}

/// `err` as the viewer says it. What an archive's filesystem reports (it
/// travels inside the `io::Error`) is put in the user's terms.
pub(crate) fn read_error_text(err: &std::io::Error) -> String {
    if duet_archive::zip::WrongPasswordOrDamaged::is(err) {
        return "The password is wrong, or the file is damaged. Close the viewer and open the \
                file again to type another."
            .to_string();
    }
    let vfs = err.get_ref().and_then(|e| e.downcast_ref::<VfsError>());
    match vfs.map(|e| (e.kind(), e)) {
        Some((ErrorKind::Retryable, _)) => {
            "The archive changed. Close the viewer and open the file again.".to_string()
        }
        Some((_, e)) => format!("Can\u{2019}t read this file: {}", e.message()),
        None => format!("Can\u{2019}t read this file: {err}"),
    }
}

impl ByteSource for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read(&mut self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let end = offset.saturating_add(len as u64).min(self.len);
        if offset >= end {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity((end - offset) as usize);
        let mut pos = offset;
        while pos < end {
            let chunk = self.chunk(pos / CHUNK)?;
            let within = (pos % CHUNK) as usize;
            let available = chunk.len().saturating_sub(within);
            let take = ((end - pos) as usize).min(available);
            if take == 0 {
                // The file shrank under us; serve what there is.
                break;
            }
            out.extend_from_slice(&chunk[within..within + take]);
            pos += take as u64;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_source_reads_across_chunk_boundaries_and_clamps_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        let data: Vec<u8> = (0..(CHUNK as usize * 2 + 100))
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(&path, &data).unwrap();
        let (_keep, stop) = watch::channel(());
        let mut src = FileSource::open(&ViewFile::Local(path), &stop).unwrap();
        assert_eq!(src.len(), data.len() as u64);
        let span = src.read(CHUNK - 10, 20).unwrap();
        assert_eq!(span, &data[(CHUNK as usize - 10)..(CHUNK as usize + 10)]);
        let tail = src.read(src.len() - 5, 100).unwrap();
        assert_eq!(tail, &data[data.len() - 5..]);
        assert!(src.read(src.len() + 1, 10).unwrap().is_empty());
        // Second read of the same span is served from the cache.
        assert_eq!(src.read(CHUNK - 10, 20).unwrap(), span);
        assert_eq!(src.cache.len(), 3);
    }

    /// The viewer closes during a read that never ends.
    #[test]
    fn closing_the_viewer_ends_a_read_that_hangs() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (viewer, stop) = watch::channel(());
        let (done, ended) = std::sync::mpsc::channel();
        let handle = runtime.handle().clone();
        std::thread::spawn(move || {
            let read = until_stopped(&handle, &stop, std::future::pending::<()>());
            let _ = done.send(read.is_err());
        });
        let wait = std::time::Duration::from_millis(100);
        assert!(ended.recv_timeout(wait).is_err(), "nothing stopped it yet");
        drop(viewer);
        let soon = std::time::Duration::from_secs(5);
        assert_eq!(ended.recv_timeout(soon), Ok(true));
        runtime.shutdown_background();
    }

    #[test]
    fn a_lack_of_memory_is_said_as_it_is() {
        use std::io::{Error, ErrorKind::OutOfMemory};
        let why = "other files are using the memory. Try again when they are done";
        let shown = format!("Can\u{2019}t read this file: {why}");
        // On opening it, and while it is read.
        let on_open = Error::other(VfsError::new(ErrorKind::Memory, why));
        assert_eq!(read_error_text(&on_open), shown);
        assert_eq!(read_error_text(&Error::new(OutOfMemory, why)), shown);
    }

    #[test]
    fn opening_a_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let folder = ViewFile::Local(dir.path().to_path_buf());
        let (_running, stop) = watch::channel(());
        assert!(FileSource::open(&folder, &stop).is_err());
    }
}
