// SPDX-License-Identifier: MIT
//! Checksums of the local copies of archives, so that what is read back is what was
//! written. A drive can take data and lose it when it writes it out: the kernel says
//! so once, to whoever flushes the file next (nobody does), and forgets it with the
//! page; what is then read is whatever was there before. A tar has no checksums of
//! its own, and nobody would ever know.
//!
//! In memory: about 38 bytes for each [`BLOCK`], most of them to find it (59 MiB for
//! an archive of 100 GiB).

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::{PoisonError, RwLock};

/// What has one checksum, at most. All of it is read to check any of it.
pub(crate) const BLOCK: u64 = 64 << 10;

/// Those of one file. No block crosses a multiple of [`BLOCK`], but it can be
/// shorter: what a write leaves of one that it overwrites in part has none any more.
#[derive(Debug, Default)]
pub(crate) struct Sums(RwLock<BTreeMap<u64, Sum>>);

#[derive(Debug, Clone, Copy)]
struct Sum {
    len: u32,
    crc: u32,
}

impl Sum {
    fn and(self, data: &[u8]) -> Sum {
        let mut crc = crc32fast::Hasher::new_with_initial_len(self.crc, u64::from(self.len));
        crc.update(data);
        Sum {
            len: self.len + data.len() as u32,
            crc: crc.finalize(),
        }
    }
}

/// The block that was read and checked last: a small read is one of many.
#[derive(Debug, Default)]
pub(crate) struct Checked {
    at: u64,
    data: Vec<u8>,
}

impl Sums {
    /// `data` was written at `at`.
    pub(crate) fn wrote(&self, mut at: u64, mut data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let mut sums = self.0.write().unwrap_or_else(PoisonError::into_inner);
        let end = at + data.len() as u64;
        let first = at.saturating_sub(BLOCK - 1);
        let overwritten: Vec<u64> = sums
            .range(first..end)
            .filter(|(start, sum)| *start + u64::from(sum.len) > at)
            .map(|(start, _)| *start)
            .collect();
        for start in overwritten {
            sums.remove(&start);
        }
        while !data.is_empty() {
            let room = BLOCK - at % BLOCK;
            let (now, rest) = data.split_at(data.len().min(room as usize));
            let before = sums.range_mut(first..at).next_back();
            match before {
                Some((start, sum))
                    if start + u64::from(sum.len) == at && !at.is_multiple_of(BLOCK) =>
                {
                    *sum = sum.and(now);
                }
                _ => {
                    sums.insert(at, Sum { len: 0, crc: 0 }.and(now));
                }
            }
            (at, data) = (at + now.len() as u64, rest);
        }
    }

    /// Fills `buf` with what was written at `at`.
    ///
    /// # Errors
    /// If something else is there, or not all of it can be checked.
    pub(crate) fn read(
        &self,
        file: &File,
        mut buf: &mut [u8],
        mut at: u64,
        last: &mut Checked,
    ) -> io::Result<()> {
        while !buf.is_empty() {
            let its_end = last.at + last.data.len() as u64;
            if !(last.at..its_end).contains(&at) {
                let sums = self.0.read().unwrap_or_else(PoisonError::into_inner);
                let (start, sum) = sums
                    .range(..=at)
                    .next_back()
                    .map(|(start, sum)| (*start, *sum))
                    .filter(|(start, sum)| start + u64::from(sum.len) > at)
                    .ok_or_else(|| lost("cannot be checked"))?;
                drop(sums);
                let len = sum.len as usize;
                // Where it is wanted, if all of it is.
                if start == at && len <= buf.len() {
                    let (whole, rest) = buf.split_at_mut(len);
                    file.read_exact_at(whole, at)?;
                    check(whole, sum)?;
                    (buf, at) = (rest, at + len as u64);
                    continue;
                }
                let mut data = std::mem::take(&mut last.data);
                data.resize(len, 0);
                file.read_exact_at(&mut data, start)?;
                check(&data, sum)?;
                *last = Checked { at: start, data };
            }
            let from = (at - last.at) as usize;
            let n = buf.len().min(last.data.len() - from);
            let (now, rest) = buf.split_at_mut(n);
            now.copy_from_slice(&last.data[from..from + n]);
            (buf, at) = (rest, at + n as u64);
        }
        Ok(())
    }

    /// The first byte from `at` on that begins a block.
    pub(crate) fn next_block(&self, at: u64) -> Option<u64> {
        let sums = self.0.read().unwrap_or_else(PoisonError::into_inner);
        sums.range(at..).next().map(|(start, _)| *start)
    }
}

fn check(data: &[u8], sum: Sum) -> io::Result<()> {
    match (Sum { len: 0, crc: 0 }).and(data).crc == sum.crc {
        true => Ok(()),
        false => Err(lost("is not what was written")),
    }
}

fn lost(what: &str) -> io::Error {
    io::Error::other(format!(
        "the drive with the cache folder did not keep a local copy: what is there {what}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes and reads of every size, over each other, against a copy in memory.
    #[test]
    fn what_is_read_is_what_was_written_or_an_error() {
        let file = tempfile::tempfile().unwrap();
        let sums = Sums::default();
        const LEN: usize = 5 * BLOCK as usize;
        let mut there = vec![0u8; LEN];
        // Which bytes can be checked.
        let mut known = vec![false; LEN];
        let mut seed = 7u64;
        let mut next = |below: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) as usize % below
        };
        let (mut right, mut refused) = (0, 0);
        for round in 0..3000 {
            let size = [1, 100, 5000, BLOCK as usize, 2 * BLOCK as usize][next(5)];
            let (at, n) = (next(LEN), 1 + next(size));
            let n = n.min(LEN - at);
            if round % 3 == 0 {
                let data = vec![1 + next(255) as u8; n];
                file.write_all_at(&data, at as u64).unwrap();
                sums.wrote(at as u64, &data);
                there[at..at + n].copy_from_slice(&data);
                // (Asked of the sums themselves: `next_block` is tested below.)
                known.fill(false);
                for (start, sum) in sums.0.read().unwrap().iter() {
                    let start = *start as usize;
                    known[start..start + sum.len as usize].fill(true);
                }
                assert!(known[at..at + n].iter().all(|k| *k), "{at} {n}");
                continue;
            }
            let mut got = vec![0; n];
            let read = sums.read(&file, &mut got, at as u64, &mut Checked::default());
            assert_eq!(read.is_ok(), known[at..at + n].iter().all(|k| *k));
            match read {
                Ok(()) => assert!(got == there[at..at + n], "{at} {n}"),
                Err(_) => refused += 1,
            }
            right += usize::from(got == there[at..at + n]);
        }
        assert!(right > 500 && refused > 50, "{right} {refused}");
    }

    #[test]
    fn small_writes_in_a_row_share_a_block() {
        let sums = Sums::default();
        for i in 0..200 {
            sums.wrote(i * 1000, &[1; 1000]);
        }
        assert_eq!(sums.0.read().unwrap().len(), 4);
        assert_eq!(sums.next_block(1), Some(BLOCK));
        assert_eq!(sums.next_block(4 * BLOCK), None);
    }

    /// Any byte that is another one, wherever a read begins or ends.
    #[test]
    fn a_byte_the_drive_lost_is_noticed() {
        let file = tempfile::tempfile().unwrap();
        let sums = Sums::default();
        let data: Vec<u8> = (0..3 * BLOCK as usize).map(|i| (i % 251) as u8).collect();
        file.write_all_at(&data, 0).unwrap();
        sums.wrote(0, &data);
        for bad in [0, BLOCK - 1, BLOCK, 2 * BLOCK + 77] {
            let its = data[bad as usize];
            file.write_all_at(&[its ^ 1], bad).unwrap();
            for (at, n) in [
                (0, data.len()),
                (bad as usize, 1),
                ((bad / BLOCK * BLOCK) as usize, 5),
            ] {
                let mut got = vec![0; n];
                let read = sums.read(&file, &mut got, at as u64, &mut Checked::default());
                assert!(read.is_err(), "{bad} {at} {n}");
            }
            file.write_all_at(&[its], bad).unwrap();
        }
        let mut got = vec![0; data.len()];
        let read = sums.read(&file, &mut got, 0, &mut Checked::default());
        assert!(read.is_ok() && got == data);
    }
}
