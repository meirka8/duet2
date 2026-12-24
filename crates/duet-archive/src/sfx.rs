//! Self-extracting archives: a zip appended to a program.
//!
//! Such a file starts like the program it is (`MZ`, `\x7fELF`), so its
//! first bytes say nothing about the zip. The zip parser finds the archive
//! from the end of the file whatever precedes it; [`zip_at_the_end`] looks
//! at the same place, to tell a self-extracting archive from any other
//! program without parsing it.
//!
//! The reads are bounded whatever the file holds: the last 64 KiB and a
//! little (where the end record can be), then at most
//! [`MAX_CHECKS`] times four bytes, to see that the record points at a
//! directory: the signature alone also occurs in programs that handle zips.

use std::io::SeekFrom;

use duet_vfs::AsyncReadSeek;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const END_SIG: [u8; 4] = *b"PK\x05\x06";
const END_LEN: usize = 22;
const LOCATOR_SIG: [u8; 4] = *b"PK\x06\x07";
const LOCATOR_LEN: usize = 20;
const END64_SIG: [u8; 4] = *b"PK\x06\x06";
const END64_LEN: u64 = 56;
const HEADER_SIG: [u8; 4] = *b"PK\x01\x02";

/// The most of the file's end that is read: a zip64 locator, the end
/// record and the longest comment.
pub(crate) const TAIL_MAX: u64 = (LOCATOR_LEN + END_LEN + u16::MAX as usize) as u64;

/// How many places a directory may be looked for at (where the record says,
/// and where it is with a program in front).
pub(crate) const MAX_CHECKS: usize = 2;

/// Whether `head` starts a program: DOS/Windows or ELF.
pub(crate) fn is_program(head: &[u8]) -> bool {
    head.starts_with(b"MZ") || head.starts_with(b"\x7fELF")
}

fn u32_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u32_at(b, at) | (u32_at(b, at + 4) << 32)
}

/// What must be found where, for the end record in `tail` (the last bytes
/// of a file, from offset `tail_at` on) to be real. The record is chosen
/// as the zip parser chooses it: the last one whose comment ends the file,
/// else the last one that fits (a signature appended to the program may
/// follow). An archive with no members is not reported: there is nothing
/// in it to browse, and nothing to check it by.
fn checks(tail: &[u8], tail_at: u64) -> Vec<(u64, [u8; 4])> {
    let mut found = None;
    for i in (0..(tail.len() + 1).saturating_sub(END_LEN)).rev() {
        if tail[i..i + 4] != END_SIG {
            continue;
        }
        let comment = usize::from(u16::from_le_bytes([tail[i + 20], tail[i + 21]]));
        let end = i + END_LEN + comment;
        if end == tail.len() {
            found = Some(i);
            break;
        }
        if end < tail.len() && found.is_none() {
            found = Some(i);
        }
    }
    let Some(i) = found else {
        return Vec::new();
    };
    let record_at = tail_at + i as u64;
    let mut at = Vec::with_capacity(MAX_CHECKS);
    if let Some(l) = i.checked_sub(LOCATOR_LEN)
        && tail[l..l + 4] == LOCATOR_SIG
    {
        // Zip64: the real end record is where the locator says, or right
        // before the locator.
        at.push((u64_at(tail, l + 8), END64_SIG));
        if let Some(before) = (record_at - LOCATOR_LEN as u64).checked_sub(END64_LEN) {
            at.push((before, END64_SIG));
        }
    } else {
        let (size, offset) = (u32_at(tail, i + 12), u32_at(tail, i + 16));
        if size > 0 && offset + size <= record_at {
            at.push((record_at - size, HEADER_SIG));
            at.push((offset, HEADER_SIG));
        }
    }
    at.retain(|&(pos, _)| pos.checked_add(4).is_some_and(|end| end <= record_at));
    at.dedup();
    at
}

/// Whether a zip archive ends the file `r` reads. See the module
/// documentation for what is read.
pub(crate) async fn zip_at_the_end(r: &mut Box<dyn AsyncReadSeek>) -> std::io::Result<bool> {
    let size = r.seek(SeekFrom::End(0)).await?;
    let tail_at = size - size.min(TAIL_MAX);
    r.seek(SeekFrom::Start(tail_at)).await?;
    let mut tail = Vec::with_capacity((size - tail_at) as usize);
    // `take`: a file still growing must not be read past what was sized.
    (&mut *r)
        .take(size - tail_at)
        .read_to_end(&mut tail)
        .await?;
    for (pos, sig) in checks(&tail, tail_at) {
        r.seek(SeekFrom::Start(pos)).await?;
        let mut got = [0u8; 4];
        match r.read_exact(&mut got).await {
            Ok(_) if got == sig => return Ok(true),
            Ok(_) => {}
            // It shrank under the read: not an archive now.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::task::{Context, Poll};

    use proptest::prelude::*;
    use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};

    use super::*;

    #[test]
    fn programs_are_told_by_their_first_bytes() {
        assert!(is_program(b"MZ\x90\x00"));
        assert!(is_program(b"\x7fELF\x02"));
        assert!(!is_program(b"M"));
        assert!(!is_program(b"PK\x03\x04"));
        assert!(!is_program(b""));
    }

    /// Counts the bytes handed out.
    struct Counting(std::io::Cursor<Vec<u8>>, Arc<AtomicU64>);

    impl AsyncRead for Counting {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let r = Pin::new(&mut self.0).poll_read(cx, buf);
            self.1
                .fetch_add((buf.filled().len() - before) as u64, Ordering::SeqCst);
            r
        }
    }

    impl AsyncSeek for Counting {
        fn start_seek(mut self: Pin<&mut Self>, pos: SeekFrom) -> std::io::Result<()> {
            Pin::new(&mut self.0).start_seek(pos)
        }

        fn poll_complete(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<u64>> {
            Pin::new(&mut self.0).poll_complete(cx)
        }
    }

    /// Megabytes that are nothing but end records, each plausible: still
    /// one tail and a few signatures are read.
    #[tokio::test]
    async fn the_reads_are_bounded_whatever_the_file_holds() {
        let mut one = END_SIG.to_vec();
        one.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0, 46, 0, 0, 0, 9, 0, 0, 0, 0, 0]);
        assert_eq!(one.len(), END_LEN);
        let read = Arc::new(AtomicU64::new(0));
        let file = Counting(std::io::Cursor::new(one.repeat(200_000)), read.clone());
        let mut r: Box<dyn AsyncReadSeek> = Box::new(file);
        assert!(!zip_at_the_end(&mut r).await.unwrap());
        let most = TAIL_MAX + 4 * MAX_CHECKS as u64;
        let read = read.load(Ordering::SeqCst);
        assert!(read <= most, "{read} bytes read, {most} allowed");
    }

    proptest! {
        #[test]
        fn checks_never_panic_and_stay_few_and_inside_the_file(
            mut tail in proptest::collection::vec(any::<u8>(), 0..200),
            tail_at in 0u64..u64::MAX / 2,
            record in 0usize..200,
            locator in any::<bool>(),
        ) {
            if record + 4 <= tail.len() {
                tail[record..record + 4].copy_from_slice(&END_SIG);
                if locator && record >= LOCATOR_LEN {
                    tail[record - LOCATOR_LEN..record - LOCATOR_LEN + 4]
                        .copy_from_slice(&LOCATOR_SIG);
                }
            }
            let c = checks(&tail, tail_at);
            prop_assert!(c.len() <= MAX_CHECKS);
            prop_assert!(c.iter().all(|(p, _)| p + 4 <= tail_at + tail.len() as u64));
        }
    }
}
