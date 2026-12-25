// SPDX-License-Identifier: MIT
//! The checksums an archive gives for a member, and the check of what comes
//! out against them.

use std::io;

/// What a member's data has to add up to: a CRC-32, a BLAKE2sp, both or
/// nothing.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sums {
    pub(crate) crc: Option<u32>,
    /// Shared: few archives have them, and then every member does.
    #[cfg(feature = "rar")]
    pub(crate) blake2: Option<std::sync::Arc<[u8; 32]>>,
}

impl From<Option<u32>> for Sums {
    fn from(crc: Option<u32>) -> Self {
        Sums {
            crc,
            #[cfg(feature = "rar")]
            blake2: None,
        }
    }
}

pub(crate) fn crc_mismatch(expected: u32, got: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "the member's CRC-32 is {got:08x}, the archive says {expected:08x} \
             (corrupt archive)"
        ),
    )
}

/// Adds up data as it goes by.
pub(crate) struct Check {
    want: Sums,
    crc: crc32fast::Hasher,
    #[cfg(feature = "rar")]
    blake2: Option<Box<blake2s_simd::blake2sp::State>>,
}

impl Check {
    pub(crate) fn new(want: Sums) -> Self {
        Check {
            crc: crc32fast::Hasher::new(),
            #[cfg(feature = "rar")]
            blake2: want.blake2.as_ref().map(|_| Box::default()),
            want,
        }
    }

    /// Begins again.
    pub(crate) fn restart(&mut self) {
        *self = Check::new(std::mem::take(&mut self.want));
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        if self.want.crc.is_some() {
            self.crc.update(data);
        }
        #[cfg(feature = "rar")]
        if let Some(b) = &mut self.blake2 {
            b.update(data);
        }
    }

    /// Whether everything since the beginning is what it should be; begins
    /// again.
    pub(crate) fn finish(&mut self) -> io::Result<()> {
        let crc = std::mem::take(&mut self.crc).finalize();
        if let Some(want) = self.want.crc
            && crc != want
        {
            return Err(crc_mismatch(want, crc));
        }
        #[cfg(feature = "rar")]
        if let (Some(state), Some(want)) = (&mut self.blake2, &self.want.blake2) {
            let sum = std::mem::take(&mut **state).finalize();
            if sum.as_array() != &**want {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the member's BLAKE2 checksum is not the one in the archive (corrupt archive)",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "rar"))]
mod tests {
    use super::*;

    fn hex(s: &str) -> [u8; 32] {
        std::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
    }

    /// Made with Python's `hashlib`, from its BLAKE2s and the published
    /// tree: eight leaves that take 64 bytes in turn, and a root. The bytes
    /// are 0, 1, ... 250, 0, ...
    const VECTORS: &[(usize, &str)] = &[
        (
            0,
            "dd0e891776933f43c7d032b08a917e25741f8aa9a12c12e1cac8801500f2ca4f",
        ),
        (
            1,
            "a6b9eecc25227ad788c99d3f236debc8da408849e9a5178978727a81457f7239",
        ),
        (
            64,
            "52603b6cbfad4966cb044cb267568385cf35f21e6c45cf30aed19832cb51e9f5",
        ),
        (
            65,
            "fff24d3cc729d395daf978b0157306cb495797e6c8dca1731d2f6f81b849baae",
        ),
        (
            511,
            "8e1e8ee1ffa0a01028fff3bff0ae9df2565a82e55a04e9541bb78b9c4778336f",
        ),
        (
            512,
            "8d9e357863298dd8364b7caf4234317f8a49f180d788b7abffb521925f1e1ff1",
        ),
        (
            513,
            "8a4bc3330497e681f15daf24fc496044a1c32bf0a837a210399e1ae4af7e92be",
        ),
        (
            100000,
            "eb7050ea034453a75de798404d87f5568c4c0c6a7cccba79bd5863a40a33d10b",
        ),
    ];

    #[test]
    fn blake2sp_is_what_others_compute() {
        for &(len, want) in VECTORS {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let sums = Sums {
                crc: None,
                blake2: Some(std::sync::Arc::new(hex(want))),
            };
            // At once, in odd pieces, and after a restart.
            let mut check = Check::new(sums);
            check.update(&data);
            check.finish().unwrap();
            data.chunks(77).for_each(|c| check.update(c));
            check.finish().unwrap();
            check.update(b"!");
            check.restart();
            check.update(&data);
            check.finish().unwrap();
            check.update(&data);
            check.update(b"!");
            assert!(check.finish().is_err());
        }
    }

    #[test]
    fn both_have_to_be_right() {
        let of = |crc, blake2| Sums {
            crc: Some(crc),
            blake2: Some(std::sync::Arc::new(hex(blake2))),
        };
        for (sums, fine) in [
            (of(0, VECTORS[0].1), true),
            (of(1, VECTORS[0].1), false),
            (of(0, VECTORS[1].1), false),
        ] {
            assert_eq!(Check::new(sums).finish().is_ok(), fine);
        }
    }
}
