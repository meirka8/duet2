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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::archives::{Archives, PasswordNeed};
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

/// Ends the reads for one page once the user wants to be elsewhere in the file:
/// a jump deep into a packed file takes as long as unpacking it.
#[derive(Clone)]
pub(crate) struct Leave {
    pub(crate) page: u64,
    /// No page before this one is waited for.
    pub(crate) first_wanted: watch::Receiver<u64>,
}

impl Leave {
    /// Returns once nobody waits for the page.
    async fn left(leave: Option<Self>) {
        if let Some(Leave {
            page,
            mut first_wanted,
        }) = leave
            && first_wanted.wait_for(|first| *first > page).await.is_ok()
        {
            return;
        }
        std::future::pending().await
    }
}

/// Why a read ended for that.
#[derive(Debug)]
struct Left;

impl std::fmt::Display for Left {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another place in the file is wanted")
    }
}

impl std::error::Error for Left {}

/// Whether nobody waits any more for what was read.
pub(crate) fn is_left(err: &std::io::Error) -> bool {
    err.get_ref().is_some_and(|e| e.is::<Left>())
}

#[allow(clippy::large_enum_variant)] // one or two per viewer
enum Reader {
    File(File),
    Member {
        reader: Box<dyn AsyncReadSeek>,
        /// Where `reader` is. A compressed member is cheap to read on and
        /// dear to rewind, so a read that continues does not seek.
        pos: u64,
        runtime: tokio::runtime::Handle,
        stop: StopSignal,
        /// Which password it was opened with, if that is certain.
        password: Option<u64>,
        /// Dropped last: closes the archive when nothing else uses it.
        _lease: MountLease,
    },
}

/// The file behind a view, opened when something is read that is not in the
/// cache.
pub(crate) struct FileSource {
    file: ViewFile,
    stop: StopSignal,
    /// The app's, for the passwords.
    archives: Option<Archives>,
    reader: Option<Reader>,
    len: u64,
    /// Most recently used last.
    cache: Vec<(u64, Arc<Vec<u8>>)>,
    /// Who reads the rest of the file meanwhile ([`Self::for_the_rest`]).
    rest: Option<Rest>,
    /// While a page is read.
    pub(crate) leave: Option<Leave>,
}

/// After this long a read of the view has the one of the rest end if a decoder
/// waits for memory or a program by then: a file packed with a large dictionary
/// can only be unpacked once at a time, few programs unpack RAR archives at a
/// time, and the view would wait for that until it gave up. A
/// read that only takes long doesn't: the other one would begin anew for nothing.
const GIVE_WAY_AFTER: Duration = Duration::from_secs(1);
/// And so often it looks again.
const LOOK_AGAIN: Duration = Duration::from_millis(100);

/// A thread that reads a file to its end, seen from the view of it. Dropped,
/// it ends that.
struct Rest {
    state: Arc<RestState>,
    /// Dropping it ends a read under way.
    reading: Option<watch::Sender<()>>,
}

#[derive(Default)]
pub(crate) struct RestState {
    /// It is to end: no word of it any more.
    pub(crate) stopped: AtomicBool,
    pub(crate) ended: AtomicBool,
}

impl Rest {
    fn is_running(&self) -> bool {
        self.reading.is_some() && !self.state.ended.load(Ordering::Relaxed)
    }

    fn end(&mut self) {
        self.state.stopped.store(true, Ordering::Relaxed);
        self.reading = None;
    }
}

impl Drop for Rest {
    fn drop(&mut self) {
        self.end();
    }
}

impl FileSource {
    /// Opens `file`. Blocking: from the viewer's own threads only.
    pub(crate) fn open(
        file: &ViewFile,
        stop: &StopSignal,
        archives: Option<Archives>,
    ) -> std::io::Result<Self> {
        let (reader, len) = Reader::open(file, stop, archives.as_ref(), &mut None, None)?;
        Ok(Self {
            file: file.clone(),
            stop: stop.clone(),
            archives,
            reader: Some(reader),
            len,
            cache: Vec::new(),
            rest: None,
            leave: None,
        })
    }

    /// The same file for a thread that reads it to its end, which has to end
    /// when the second part says so. In an archive it gets the stream opened
    /// here: this view opens another one only when it needs it, and has the
    /// other thread give way if there is no memory for both. After that the
    /// next one begins anew: by then the view may have been elsewhere in the
    /// file, or read it with another password.
    pub(crate) fn for_the_rest(&mut self) -> (Self, Arc<RestState>) {
        let (reading, stop) = watch::channel(());
        let state = Arc::new(RestState::default());
        let mut reader = match &self.file {
            ViewFile::Local(_) => None,
            ViewFile::Archived { .. } => self.reader.take(),
        };
        let mut cache = self.cache.clone();
        if self.rest.is_some() {
            (reader, cache) = (None, Vec::new());
        }
        if let Some(reader) = &mut reader {
            reader.stop_at(&stop);
        }
        self.rest = Some(Rest {
            state: state.clone(),
            reading: Some(reading),
        });
        let rest = Self {
            file: self.file.clone(),
            stop,
            archives: self.archives.clone(),
            reader,
            len: self.len,
            cache,
            rest: None,
            leave: None,
        };
        (rest, state)
    }

    #[cfg(test)]
    pub(crate) fn name(&self) -> String {
        self.file.name()
    }

    /// Waits while a test holds `gate`, or until it is to stop.
    #[cfg(test)]
    pub(crate) fn wait_for(&self, gate: &std::path::Path) -> std::io::Result<()> {
        match &self.file {
            ViewFile::Local(_) => Ok(()),
            ViewFile::Archived { runtime, .. } => {
                let pass = crate::file_table::listing_gate::pass(gate);
                let leave = self.leave.clone();
                until_stopped(runtime, &self.stop, &mut None, leave, pass).map(|_| ())
            }
        }
    }

    /// The password fits: it was read to its end.
    pub(crate) fn confirm(&self) {
        if let (Some(archives), Some(password), ViewFile::Archived { at, lease, .. }) =
            (&self.archives, self.password(), &self.file)
        {
            archives.confirm(lease, at, password);
        }
    }

    /// Whether that is known of the password it was opened with.
    pub(crate) fn is_confirmed(&self) -> bool {
        match (&self.archives, self.password(), &self.file) {
            (Some(archives), Some(password), ViewFile::Archived { at, lease, .. }) => {
                archives.is_confirmed(lease, at, password)
            }
            _ => false,
        }
    }

    fn password(&self) -> Option<u64> {
        match &self.reader {
            Some(Reader::Member { password, .. }) => *password,
            _ => None,
        }
    }

    /// The thread that read the rest gave way to this view, and is gone.
    pub(crate) fn rest_gave_way(&self) -> bool {
        self.rest
            .as_ref()
            .is_some_and(|rest| rest.reading.is_none() && rest.state.ended.load(Ordering::Relaxed))
    }

    /// It gave way, or is about to end for that.
    pub(crate) fn rest_is_due(&self) -> bool {
        self.rest
            .as_ref()
            .is_some_and(|rest| rest.reading.is_none())
    }

    fn read_at(&mut self, buf: &mut [u8], at: u64) -> std::io::Result<usize> {
        let reader = match &mut self.reader {
            Some(reader) => reader,
            none => {
                let archives = self.archives.as_ref();
                let leave = self.leave.clone();
                let (reader, _) =
                    Reader::open(&self.file, &self.stop, archives, &mut self.rest, leave)?;
                none.insert(reader)
            }
        };
        let read = reader.read_at(buf, at, &mut self.rest, self.leave.clone());
        if read.as_ref().is_err_and(is_left) {
            // It was stopped in the middle of something.
            self.reader = None;
        }
        read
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
            match self.read_at(&mut buf[filled..], start + filled as u64) {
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
    /// `file`, and how long it is. (`rest`: see [`until_stopped`].)
    fn open(
        file: &ViewFile,
        stop: &StopSignal,
        archives: Option<&Archives>,
        rest: &mut Option<Rest>,
        leave: Option<Leave>,
    ) -> std::io::Result<(Self, u64)> {
        let is_a_directory =
            || std::io::Error::new(std::io::ErrorKind::IsADirectory, "is a directory");
        match file {
            ViewFile::Local(path) => {
                let file = File::open(path)?;
                let meta = file.metadata()?;
                if meta.is_dir() {
                    return Err(is_a_directory());
                }
                Ok((Reader::File(file), meta.len()))
            }
            ViewFile::Archived { at, lease, runtime } => {
                let password = async || match archives {
                    Some(archives) => archives.password_serial(at.mount()).await,
                    None => None,
                };
                let open = async {
                    let before = password().await;
                    let meta = lease.fs().stat(at, true).await?;
                    if meta.kind == duet_types::EntryKind::Directory {
                        return Ok(None);
                    }
                    let reader = lease.fs().open_read(at).await?;
                    // The same one all the time, or it isn't known which.
                    let after = password().await;
                    let password = before.filter(|before| after == Some(*before));
                    Ok::<_, Box<VfsError>>(Some((reader, meta.size, password)))
                };
                let (reader, len, password) = until_stopped(runtime, stop, rest, leave, open)?
                    .map_err(|e| std::io::Error::other(*e))?
                    .ok_or_else(is_a_directory)?;
                let reader = Reader::Member {
                    reader,
                    pos: 0,
                    runtime: runtime.clone(),
                    stop: stop.clone(),
                    password,
                    _lease: lease.clone(),
                };
                Ok((reader, len))
            }
        }
    }

    fn stop_at(&mut self, signal: &StopSignal) {
        if let Reader::Member { stop, .. } = self {
            *stop = signal.clone();
        }
    }

    fn read_at(
        &mut self,
        buf: &mut [u8],
        at: u64,
        rest: &mut Option<Rest>,
        leave: Option<Leave>,
    ) -> std::io::Result<usize> {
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
                let n = until_stopped(runtime, stop, rest, leave, read)??;
                *pos = at + n as u64;
                Ok(n)
            }
        }
    }
}

/// Runs `work` to its end on `runtime`, or gives up when the viewer closes or
/// the page it is for is not waited for any more.
/// If that waits for memory or a program, `rest` has to give way ([`GIVE_WAY_AFTER`]).
fn until_stopped<T>(
    runtime: &tokio::runtime::Handle,
    stop: &StopSignal,
    rest: &mut Option<Rest>,
    leave: Option<Leave>,
    work: impl Future<Output = T>,
) -> std::io::Result<T> {
    let mut stop = stop.clone();
    let mut rest = rest.as_mut().filter(|rest| rest.is_running());
    runtime.block_on(async {
        let mut work = std::pin::pin!(work);
        let mut left = std::pin::pin!(Leave::left(leave));
        let mut patience = std::pin::pin!(tokio::time::sleep(GIVE_WAY_AFTER));
        loop {
            tokio::select! {
                done = &mut work => return Ok(done),
                _ = stop.changed() => {
                    return Err(std::io::Error::other("the viewer was closed"));
                }
                () = &mut left => return Err(std::io::Error::other(Left)),
                () = &mut patience, if rest.is_some() => {
                    if !duet_archive::a_decoder_waits() {
                        let next = tokio::time::Instant::now() + LOOK_AGAIN;
                        patience.as_mut().reset(next);
                    } else if let Some(rest) = rest.take() {
                        rest.end();
                    }
                }
            }
        }
    })
}

/// Whether `err` says that there is no memory for it at the moment.
pub(crate) fn is_out_of_memory(err: &std::io::Error) -> bool {
    let vfs = err.get_ref().and_then(|e| e.downcast_ref::<VfsError>());
    err.kind() == std::io::ErrorKind::OutOfMemory
        || vfs.is_some_and(|e| e.kind() == ErrorKind::Memory)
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

/// The same where one page of the file can't be read; what is shown stays.
pub(crate) fn page_error_text(err: &std::io::Error) -> String {
    match is_damaged(err) {
        true => "That part can\u{2019}t be read: the file is damaged or cut short.".to_string(),
        false => read_error_text(err),
    }
}

/// The same of a search.
pub(crate) fn search_error_text(err: &std::io::Error) -> String {
    match is_damaged(err) {
        true => "The search can\u{2019}t go on: the file is damaged or cut short.".to_string(),
        false => read_error_text(err),
    }
}

/// Whether that is sure: a wrong password is no other reason for it.
fn is_damaged(err: &std::io::Error) -> bool {
    use std::io::ErrorKind::{InvalidData, UnexpectedEof};
    matches!(err.kind(), InvalidData | UnexpectedEof)
        && !duet_archive::zip::WrongPasswordOrDamaged::is(err)
}

/// The same where a part of the file is shown, and only the rest can't be read.
pub(crate) fn unread_text(err: &std::io::Error) -> String {
    use std::io::ErrorKind::{InvalidData, UnexpectedEof};
    if is_out_of_memory(err) {
        return "Lines not counted: not enough memory now.".to_string();
    }
    if matches!(err.kind(), InvalidData | UnexpectedEof) {
        return "The file can\u{2019}t be read to its end: it is damaged or cut short.".to_string();
    }
    let vfs = err.get_ref().and_then(|e| e.downcast_ref::<VfsError>());
    match vfs {
        Some(e) if e.kind() == ErrorKind::Retryable => read_error_text(err),
        Some(e) => format!("The file can\u{2019}t be read to its end: {}", e.message()),
        None => format!("The file can\u{2019}t be read to its end: {err}"),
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
        let mut src = FileSource::open(&ViewFile::Local(path), &stop, None).unwrap();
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
            let read = until_stopped(
                &handle,
                &stop,
                &mut None,
                None,
                std::future::pending::<()>(),
            );
            let _ = done.send(read.is_err());
        });
        let wait = std::time::Duration::from_millis(100);
        assert!(ended.recv_timeout(wait).is_err(), "nothing stopped it yet");
        drop(viewer);
        let soon = std::time::Duration::from_secs(5);
        assert_eq!(ended.recv_timeout(soon), Ok(true));
        runtime.shutdown_background();
    }

    /// A read that takes long, but not for want of memory, costs the other one
    /// nothing.
    #[test]
    fn a_slow_read_does_not_end_the_one_of_the_rest() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (_viewer, stop) = watch::channel(());
        let mut rest = Some(Rest {
            state: Arc::default(),
            reading: Some(watch::channel(()).0),
        });
        // (Made on the runtime, where there is a clock.)
        let slow = async { tokio::time::sleep(GIVE_WAY_AFTER + 3 * LOOK_AGAIN).await };
        until_stopped(runtime.handle(), &stop, &mut rest, None, slow).unwrap();
        assert!(rest.unwrap().is_running());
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
    fn why_the_rest_is_not_read_is_said_as_it_is() {
        use std::io::{Error, ErrorKind as Io};
        let vfs = |kind, why| Error::other(VfsError::new(kind, why));
        for (err, says) in [
            (Io::InvalidData.into(), "it is damaged or cut short."),
            (Io::UnexpectedEof.into(), "it is damaged or cut short."),
            (Io::OutOfMemory.into(), "not enough memory now."),
            (vfs(ErrorKind::Memory, "in use"), "not enough memory now."),
            (vfs(ErrorKind::Retryable, "other"), "The archive changed."),
            (
                vfs(ErrorKind::Fatal, "the drive is gone"),
                "its end: the drive is gone",
            ),
        ] {
            let text = unread_text(&err);
            assert!(text.contains(says), "{text}");
        }
    }

    #[test]
    fn a_page_or_a_search_in_a_damaged_file_says_so_in_plain_words() {
        use std::io::{Error, ErrorKind as Io};
        let crc = || Error::new(Io::InvalidData, "the member's CRC-32 is 1, not 2");
        for text in [page_error_text(&crc()), search_error_text(&crc())] {
            assert!(
                text.ends_with(": the file is damaged or cut short."),
                "{text}"
            );
        }
        // What else went wrong is said as it is.
        let gone = || Error::other(VfsError::new(ErrorKind::Fatal, "the drive is gone"));
        for text in [page_error_text(&gone()), search_error_text(&gone())] {
            assert!(text.contains("the drive is gone"), "{text}");
        }
    }

    #[test]
    fn opening_a_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let folder = ViewFile::Local(dir.path().to_path_buf());
        let (_running, stop) = watch::channel(());
        assert!(FileSource::open(&folder, &stop, None).is_err());
    }
}
