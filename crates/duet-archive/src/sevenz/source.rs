// SPDX-License-Identifier: MIT
//! The container as the 7z decoders read it.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

/// Bytes per window.
const WINDOW: usize = 128 * 1024;

/// A BCJ2 block reads four streams in turns.
const WINDOWS: usize = 4;

/// The first error the container itself gave, kept apart from what the
/// decoder made of it: a drive that went away is not a damaged archive, nor
/// a wrong password.
#[derive(Debug, Clone, Default)]
pub(super) struct ContainerError(Arc<Mutex<Option<io::Error>>>);

impl ContainerError {
    pub(super) fn take(&self) -> Option<io::Error> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Keeps `e`; what the decoder gets instead.
    fn keep(&self, e: io::Error) -> io::Error {
        let copy = io::Error::new(e.kind(), "the archive file could not be read");
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(e);
        copy
    }
}

struct Window {
    start: u64,
    buf: Vec<u8>,
    used: u64,
}

/// A few buffered windows over a reader: the decoders read in small pieces
/// and seek before each.
pub(super) struct Windowed<R> {
    inner: R,
    /// Where `inner` is, if known.
    at: Option<u64>,
    windows: Vec<Window>,
    pos: u64,
    size: u64,
    clock: u64,
    failed: ContainerError,
}

impl<R: Read + Seek> Windowed<R> {
    /// `size` is the container's.
    pub(super) fn new(inner: R, size: u64, failed: ContainerError) -> Self {
        Windowed {
            inner,
            at: None,
            windows: Vec::new(),
            pos: 0,
            size,
            clock: 0,
            failed,
        }
    }

    fn fetch(&mut self, buf: &mut Vec<u8>) -> io::Result<()> {
        if self.at != Some(self.pos) {
            self.at = None;
            self.inner.seek(SeekFrom::Start(self.pos))?;
        }
        buf.resize(WINDOW, 0);
        let n = loop {
            match self.inner.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                other => break other?,
            }
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the archive file is shorter than when it was opened",
            ));
        }
        buf.truncate(n);
        self.at = Some(self.pos + n as u64);
        Ok(())
    }
}

impl<R: Read + Seek> Read for Windowed<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.pos >= self.size {
            return Ok(0);
        }
        self.clock += 1;
        let pos = self.pos;
        let holds = |w: &Window| pos >= w.start && pos - w.start < w.buf.len() as u64;
        let i = match self.windows.iter().position(holds) {
            Some(i) => i,
            None => {
                // The window this one continues, else a new or the oldest.
                let i = self
                    .windows
                    .iter()
                    .position(|w| w.start + w.buf.len() as u64 == pos)
                    .or_else(|| {
                        (self.windows.len() == WINDOWS)
                            .then(|| (0..WINDOWS).min_by_key(|&i| self.windows[i].used))
                            .flatten()
                    });
                let mut buf = match i {
                    Some(i) => self.windows.swap_remove(i).buf,
                    None => Vec::new(),
                };
                if let Err(e) = self.fetch(&mut buf) {
                    self.at = None;
                    return Err(self.failed.keep(e));
                }
                self.windows.push(Window {
                    start: pos,
                    buf,
                    used: 0,
                });
                self.windows.len() - 1
            }
        };
        let w = &mut self.windows[i];
        w.used = self.clock;
        let from = (pos - w.start) as usize;
        let n = (w.buf.len() - from).min(out.len());
        out[..n].copy_from_slice(&w.buf[from..from + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for Windowed<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to a negative or overflowing position",
            )
        })?;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_reads_agree_with_the_file() {
        let data: Vec<u8> = (0..2_000_000u32).map(|i| (i * 7 / 5) as u8).collect();
        let mut w = Windowed::new(
            io::Cursor::new(&data),
            data.len() as u64,
            ContainerError::default(),
        );
        // Five streams in turns, one more than there are windows.
        let mut at = [0usize, 400_000, 800_000, 1_200_000, 1_600_000];
        for round in 0..2000 {
            let p = &mut at[round % 5];
            let mut buf = [0u8; 777];
            w.seek(SeekFrom::Start(*p as u64)).unwrap();
            w.read_exact(&mut buf).unwrap();
            assert_eq!(buf[..], data[*p..*p + 777]);
            *p += 777;
        }
        assert!(w.windows.len() <= WINDOWS);
        w.seek(SeekFrom::End(0)).unwrap();
        assert_eq!(w.read(&mut [0; 4]).unwrap(), 0);
        w.seek(SeekFrom::Start(u64::MAX)).unwrap();
        assert_eq!(w.read(&mut [0; 4]).unwrap(), 0);
        assert!(w.seek(SeekFrom::Current(1)).is_err());
    }
}
