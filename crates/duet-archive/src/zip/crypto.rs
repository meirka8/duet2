// SPDX-License-Identifier: MIT
//! Decryption of zip members: WinZip AES (AE-1, AE-2) and the original
//! PKWARE stream cipher ("ZipCrypto").
//!
//! - [`Body`]: a member's bytes as the decompressor or [`StoredMember`]
//!   sees them, whatever protects them.
//! - [`AesReader`]: AES in counter mode, so a seek costs nothing. It
//!   authenticates the *ciphertext* as it passes, in order; the member
//!   stream above reads every byte before it hands out the last one or
//!   reports an end, then calls [`Body::finish`], which compares the code
//!   (in constant time). A pass that starts over at the first byte is
//!   authenticated anew.
//! - [`ZipCryptoReader`]: each byte's key depends on all plaintext before
//!   it, so a forward seek decrypts and discards, a backward one starts
//!   over. No authentication: only the member's CRC-32.
//! - [`EncryptedMember`]: the outermost layer. A password is only known to
//!   be right once the data checks out (ZipCrypto's quick check passes 1
//!   wrong password in 256, AES's 1 in 65 536), so any corruption found
//!   while reading is reported as [`WrongPasswordOrDamaged`] and the
//!   password dropped from the source it came from. An error of the
//!   container itself (I/O, cut short) is passed on and costs nothing.
//!
//! # What the formats do not protect
//!
//! Neither authenticates the header: a changed method, size or AE version
//! goes unnoticed by the code itself, and is caught, if at all, by the
//! size and CRC checks. Names and sizes are readable without a password.
//!
//! A reader that stops or seeks before the end has seen data nobody has
//! vouched for yet. After a check, a seek that does not go back to the
//! first byte reads the container again without a new one; the framework's
//! check that the container is the indexed file (`VerifyingFs`) is made
//! when a member is opened.
//!
//! An archive *inside* an encrypted member is read by jumping about in it.
//! The mount table therefore reads such a member through once before it
//! parses it (`ArchiveFormat::is_encrypted` becomes
//! `ContentTraits::checked_at_end`), on every open of the nested mount: for
//! a large member that is a full read before anything is shown.
//!
//! That check holds for the moment it is made. While the nested archive is
//! open, the outermost container is compared with what was indexed (size,
//! modification time, ctime, device, inode) each time a member of the
//! nested one is opened, and each time a compressed tar takes up a decoder.
//! For a local file the ctime also gives away a rewrite that put the
//! modification time back; the open then fails with `Retryable`. Bytes that
//! were changed are still served as genuine
//!
//! - to a stream that was open already: it reads on without looking (a file
//!   renamed over the old one does not reach it, a rewrite in place does,
//!   unless a checksum of the nested format's own catches it);
//! - after a rewrite in place at the same size within one tick of the
//!   filesystem's clock (one between the comparison and the open is seen:
//!   the file is compared again once it is open), or when a folder above
//!   the file, or a symlink the file was opened through, is swapped away
//!   and back in that moment;
//! - where there is no ctime to trust: a remote server that swaps the
//!   content, or a rewrite there with the modification time put back. A
//!   remote backend must spill the container or verify again before nested
//!   archives open from it (a requirement of T-7.1.1).
//!
//! Listings and `stat` answer from the index and never look. A nested
//! archive that was copied (below) reads its copy, which was checked, and
//! needs to notice nothing.
//!
//! # What reaches the disk
//!
//! Reading a member writes nothing. An archive inside an encrypted member
//! that cannot seek cheaply (deflated, or ZipCrypto) is copied, decrypted,
//! to the mount table's spill area; a compressed tar inside an encrypted
//! member keeps parts of its decompressed stream in scratch files there.
//! Those files are mode 0600 in a 0700 directory, have no name (unlinked
//! while still empty) and are closed with the nested mount's last lease,
//! or by the kernel if Duet dies. (On NFS the client keeps such a file under
//! a `.nfs*` name until it is closed.) The nested mount's index goes with
//! its last lease too. The files' blocks are not overwritten: freed space on
//! an unencrypted disk can hold the plaintext until it is reused. Swap and
//! hibernation can hold it, and keys, too.
//!
//! # Secrets in memory
//!
//! The derived AES keys, the key schedule, the key stream buffer and the
//! ZipCrypto state live on the heap and are wiped on drop; the box moves,
//! not the keys. Not wiped, because the digest 0.10 generation has no
//! support for it: the HMAC state (enough to forge a code, not to decrypt)
//! and what PBKDF2 and the key expansion leave on the stack.
//!
//! [`StoredMember`]: super::stream::StoredMember

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};

use aes::{Aes128, Aes192, Aes256};
use ctr::Ctr128LE;
use ctr::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use duet_types::{MountId, VfsError};
use duet_vfs::AsyncReadSeek;
use duet_vfs::mount::SecretSource;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
use zeroize::Zeroizing;

use super::stream::{INPUT, SKIP_PER_POLL};
use crate::io::{RangeReader, seek_target};

/// A member encrypted with a password that passed the quick check failed
/// its integrity check: the password is wrong after all, or the file is
/// damaged. The inner error of the `io::Error` a member stream returns
/// (`InvalidData`): see [`WrongPasswordOrDamaged::is`]. The password was
/// dropped from the session cache, so opening the member again fails with
/// `NeedsPassword`. Anything read from the stream so far is not to be
/// trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrongPasswordOrDamaged;

impl WrongPasswordOrDamaged {
    /// Whether a read failed for this reason.
    pub fn is(e: &io::Error) -> bool {
        e.get_ref().is_some_and(|inner| inner.is::<Self>())
    }

    /// Whether an operation failed because a read inside it did: opening
    /// an archive nested in an encrypted member, for one.
    pub fn caused(e: &VfsError) -> bool {
        let mut cause = std::error::Error::source(e);
        while let Some(c) = cause {
            if c.is::<Self>() || c.downcast_ref::<io::Error>().is_some_and(Self::is) {
                return true;
            }
            cause = c.source();
        }
        false
    }
}

impl fmt::Display for WrongPasswordOrDamaged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("wrong password or damaged file")
    }
}

impl std::error::Error for WrongPasswordOrDamaged {}

// ---------------------------------------------------------------- AES

/// Bytes of the password verifier after the salt.
pub(crate) const AES_VERIFIER: usize = 2;
/// Bytes of the authentication code after the data (HMAC-SHA1, truncated).
pub(crate) const AES_CODE: usize = 10;
/// PBKDF2 iterations, fixed by the format.
const AES_ROUNDS: u32 = 1000;

/// A WinZip AES key size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AesStrength {
    Aes128,
    Aes192,
    Aes256,
}

impl AesStrength {
    /// From the extra field's strength byte.
    pub(crate) fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(AesStrength::Aes128),
            2 => Some(AesStrength::Aes192),
            3 => Some(AesStrength::Aes256),
            _ => None,
        }
    }

    fn key_len(self) -> usize {
        match self {
            AesStrength::Aes128 => 16,
            AesStrength::Aes192 => 24,
            AesStrength::Aes256 => 32,
        }
    }

    pub(crate) fn salt_len(self) -> usize {
        self.key_len() / 2
    }

    /// What encryption adds to a member's size.
    pub(crate) fn overhead(self) -> u64 {
        (self.salt_len() + AES_VERIFIER + AES_CODE) as u64
    }
}

/// The ciphers wipe their key schedule on drop (their `zeroize` feature).
enum AesCtr {
    Aes128(Ctr128LE<Aes128>),
    Aes192(Ctr128LE<Aes192>),
    Aes256(Ctr128LE<Aes256>),
}

impl AesCtr {
    fn new(strength: AesStrength, key: &[u8]) -> Option<Self> {
        // A 128-bit little-endian counter starting at 1.
        let iv = 1u128.to_le_bytes();
        Some(match strength {
            AesStrength::Aes128 => AesCtr::Aes128(Ctr128LE::new_from_slices(key, &iv).ok()?),
            AesStrength::Aes192 => AesCtr::Aes192(Ctr128LE::new_from_slices(key, &iv).ok()?),
            AesStrength::Aes256 => AesCtr::Aes256(Ctr128LE::new_from_slices(key, &iv).ok()?),
        })
    }

    /// Decrypts `data`, which starts `at` bytes into the member.
    fn apply(&mut self, at: u64, data: &mut [u8]) -> io::Result<()> {
        fn run<C: StreamCipher + StreamCipherSeek>(
            c: &mut C,
            at: u64,
            data: &mut [u8],
        ) -> Result<(), ctr::cipher::StreamCipherError> {
            if c.try_current_pos::<u64>().ok() != Some(at) {
                c.try_seek(at)?;
            }
            c.try_apply_keystream(data)
        }
        match self {
            AesCtr::Aes128(c) => run(c, at, data),
            AesCtr::Aes192(c) => run(c, at, data),
            AesCtr::Aes256(c) => run(c, at, data),
        }
        .map_err(|_| io::Error::other("the member is too long for its cipher"))
    }
}

/// What a password and a member's salt give: the cipher and the
/// authenticator.
pub(crate) struct AesKeys {
    cipher: AesCtr,
    /// Nothing authenticated yet: every pass starts from a clone.
    mac: Hmac<Sha1>,
}

impl AesKeys {
    /// `None` if the password does not match the member's verifier (which
    /// the file states in the clear, so the comparison hides nothing).
    pub(crate) fn derive(
        strength: AesStrength,
        password: &[u8],
        salt: &[u8],
        verifier: [u8; AES_VERIFIER],
    ) -> Option<Box<Self>> {
        let k = strength.key_len();
        // Encryption key, authentication key, verifier.
        let mut out = Zeroizing::new([0u8; 2 * 32 + AES_VERIFIER]);
        let out = &mut out[..2 * k + AES_VERIFIER];
        pbkdf2::pbkdf2_hmac::<Sha1>(password, salt, AES_ROUNDS, out);
        if out[2 * k..] != verifier {
            return None;
        }
        Some(Box::new(AesKeys {
            cipher: AesCtr::new(strength, &out[..k])?,
            mac: Hmac::new_from_slice(&out[k..2 * k]).ok()?,
        }))
    }
}

/// The plaintext of an AES member (still compressed, if it is).
pub(crate) struct AesReader {
    /// The ciphertext alone: no salt, verifier or code.
    raw: RangeReader,
    keys: Box<AesKeys>,
    /// The authenticator of this pass.
    mac: Hmac<Sha1>,
    code: [u8; AES_CODE],
    /// Ciphertext bytes authenticated so far, contiguously from 0.
    seen: u64,
    verified: bool,
}

impl AesReader {
    fn finish(&mut self) -> io::Result<()> {
        if self.verified {
            return Ok(());
        }
        if self.seen != self.raw.len() {
            return Err(io::Error::other(
                "the member's end was reached before all of it was authenticated",
            ));
        }
        // Constant time (`hmac` compares through `subtle`).
        self.mac
            .clone()
            .verify_truncated_left(&self.code)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the member's authentication code does not match",
                )
            })?;
        self.verified = true;
        Ok(())
    }
}

impl AsyncRead for AesReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let at = this.raw.position();
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.raw).poll_read(cx, buf))?;
        let data = &mut buf.filled_mut()[before..];
        if data.is_empty() {
            return Poll::Ready(Ok(()));
        }
        if at == 0 && this.seen > 0 {
            // From the top: what is read now is authenticated, not what
            // was read last time.
            this.mac = this.keys.mac.clone();
            this.seen = 0;
            this.verified = false;
        }
        // The part of this read that continues what was authenticated.
        if let Some(fresh) = this
            .seen
            .checked_sub(at)
            .and_then(|skip| data.get(usize::try_from(skip).ok()?..))
        {
            this.mac.update(fresh);
            this.seen += fresh.len() as u64;
        }
        if let Err(e) = this.keys.cipher.apply(at, data) {
            buf.set_filled(before);
            return Poll::Ready(Err(e));
        }
        Poll::Ready(Ok(()))
    }
}

// ---------------------------------------------------------- ZipCrypto

/// Bytes of the encryption header before the data.
pub(crate) const ZIPCRYPTO_HEADER: usize = 12;

const CRC_TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

fn crc_byte(crc: u32, b: u8) -> u32 {
    CRC_TABLE[usize::from(crc as u8 ^ b)] ^ (crc >> 8)
}

/// The cipher's state.
#[derive(Clone)]
pub(crate) struct ZipCryptoKeys(Box<Zeroizing<[u32; 3]>>);

impl ZipCryptoKeys {
    fn new(password: &[u8]) -> Self {
        let mut k = ZipCryptoKeys(Box::new(Zeroizing::new([
            0x1234_5678,
            0x2345_6789,
            0x3456_7890,
        ])));
        for &b in password {
            k.update(b);
        }
        k
    }

    fn update(&mut self, plain: u8) {
        let [k0, k1, k2] = &mut **self.0;
        *k0 = crc_byte(*k0, plain);
        *k1 = k1
            .wrapping_add(*k0 & 0xff)
            .wrapping_mul(134_775_813)
            .wrapping_add(1);
        *k2 = crc_byte(*k2, (*k1 >> 24) as u8);
    }

    fn decrypt(&mut self, data: &mut [u8]) {
        for b in data {
            let t = (self.0[2] | 2) & 0xffff;
            *b ^= ((t.wrapping_mul(t ^ 1)) >> 8) as u8;
            self.update(*b);
        }
    }

    /// The state after the member's encryption header, or `None` if the
    /// header's last byte is not `check` (a wrong password; 1 in 256
    /// passes).
    pub(crate) fn unlock(
        password: &[u8],
        mut header: [u8; ZIPCRYPTO_HEADER],
        check: u8,
    ) -> Option<Self> {
        let mut k = Self::new(password);
        k.decrypt(&mut header);
        (header[ZIPCRYPTO_HEADER - 1] == check).then_some(k)
    }
}

/// The plaintext of a ZipCrypto member (still compressed, if it is).
pub(crate) struct ZipCryptoReader {
    /// The data after the encryption header.
    raw: RangeReader,
    /// The state at the first data byte, to start over from.
    start: ZipCryptoKeys,
    /// The state at `raw`'s position.
    now: ZipCryptoKeys,
    /// The stream's logical position.
    target: u64,
    /// `raw` is being rewound to the first byte.
    rewinding: bool,
    scratch: Zeroizing<Vec<u8>>,
}

impl AsyncRead for ZipCryptoReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.target >= this.raw.len() || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let mut skipped = 0u64;
        loop {
            if this.rewinding {
                ready!(Pin::new(&mut this.raw).poll_complete(cx))?;
                this.now = this.start.clone();
                this.rewinding = false;
            }
            let at = this.raw.position();
            if this.target < at {
                Pin::new(&mut this.raw).start_seek(io::SeekFrom::Start(0))?;
                this.rewinding = true;
                continue;
            }
            if this.target == at {
                let before = buf.filled().len();
                ready!(Pin::new(&mut this.raw).poll_read(cx, buf))?;
                let data = &mut buf.filled_mut()[before..];
                this.now.decrypt(data);
                this.target += data.len() as u64;
                return Poll::Ready(Ok(()));
            }
            // A forward seek: decrypt and discard.
            if skipped >= SKIP_PER_POLL {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if this.scratch.is_empty() {
                this.scratch = Zeroizing::new(vec![0u8; INPUT]);
            }
            let gap = usize::try_from(this.target - at).unwrap_or(usize::MAX);
            let n = gap.min(this.scratch.len());
            let mut rb = ReadBuf::new(&mut this.scratch[..n]);
            ready!(Pin::new(&mut this.raw).poll_read(cx, &mut rb))?;
            let data = rb.filled_mut();
            this.now.decrypt(data);
            skipped += data.len() as u64;
        }
    }
}

// --------------------------------------------------------------- Body

/// A member's bytes, decrypted if they need to be.
pub(crate) enum Body {
    Plain(RangeReader),
    Aes(Box<AesReader>),
    ZipCrypto(Box<ZipCryptoReader>),
}

impl Body {
    /// `raw` is the ciphertext alone, `code` the authentication code after
    /// it.
    pub(crate) fn aes(raw: RangeReader, keys: Box<AesKeys>, code: [u8; AES_CODE]) -> Self {
        Body::Aes(Box::new(AesReader {
            raw,
            mac: keys.mac.clone(),
            keys,
            code,
            seen: 0,
            verified: false,
        }))
    }

    /// `raw` starts after the encryption header.
    pub(crate) fn zipcrypto(raw: RangeReader, keys: ZipCryptoKeys) -> Self {
        Body::ZipCrypto(Box::new(ZipCryptoReader {
            raw,
            now: keys.clone(),
            start: keys,
            target: 0,
            rewinding: false,
            scratch: Zeroizing::new(Vec::new()),
        }))
    }

    pub(crate) fn len(&self) -> u64 {
        match self {
            Body::Plain(r) => r.len(),
            Body::Aes(r) => r.raw.len(),
            Body::ZipCrypto(r) => r.raw.len(),
        }
    }

    /// Whether the member is decrypted: nothing that touches its last byte
    /// is handed out before the check.
    pub(crate) fn is_encrypted(&self) -> bool {
        !matches!(self, Body::Plain(_))
    }

    /// Whether [`Self::finish`] needs every byte to have been read.
    pub(crate) fn is_authenticated(&self) -> bool {
        matches!(self, Body::Aes(_))
    }

    /// Checks the authentication code, once every byte was read (skipping
    /// none). A body without one passes.
    pub(crate) fn finish(&mut self) -> io::Result<()> {
        match self {
            Body::Aes(r) => r.finish(),
            Body::Plain(_) | Body::ZipCrypto(_) => Ok(()),
        }
    }
}

impl AsyncRead for Body {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Body::Plain(r) => Pin::new(r).poll_read(cx, buf),
            Body::Aes(r) => Pin::new(r).poll_read(cx, buf),
            Body::ZipCrypto(r) => Pin::new(r).poll_read(cx, buf),
        }
    }
}

impl AsyncSeek for Body {
    fn start_seek(self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        match self.get_mut() {
            Body::Plain(r) => Pin::new(r).start_seek(position),
            Body::Aes(r) => Pin::new(&mut r.raw).start_seek(position),
            Body::ZipCrypto(r) => {
                // The work happens on the next read.
                r.target = seek_target(position, r.target, r.raw.len())?;
                Ok(())
            }
        }
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        match self.get_mut() {
            Body::Plain(r) => Pin::new(r).poll_complete(cx),
            Body::Aes(r) => Pin::new(&mut r.raw).poll_complete(cx),
            Body::ZipCrypto(r) => Poll::Ready(Ok(r.target)),
        }
    }
}

// ---------------------------------------------------- EncryptedMember

/// The password a member was opened with, by name only.
pub(crate) struct UsedSecret {
    pub(crate) source: Arc<dyn SecretSource>,
    pub(crate) mount: MountId,
    pub(crate) serial: u64,
}

/// A decrypted member: corruption becomes [`WrongPasswordOrDamaged`] and
/// drops the password. Errors of the container itself pass unchanged.
pub(crate) struct EncryptedMember {
    pub(crate) inner: Box<dyn AsyncReadSeek>,
    /// Taken when reported.
    pub(crate) used: Option<UsedSecret>,
    /// The container's reader failed ([`RangeReader::failure_flag`]).
    pub(crate) container_failed: Arc<AtomicBool>,
}

impl AsyncRead for EncryptedMember {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let r = ready!(Pin::new(&mut self.inner).poll_read(cx, buf));
        Poll::Ready(r.map_err(|e| {
            let corrupt = matches!(
                e.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
            );
            if !corrupt || self.container_failed.load(Ordering::Relaxed) {
                return e;
            }
            if let Some(u) = self.used.take() {
                tracing::debug!(
                    "an encrypted zip member failed its integrity check; password dropped"
                );
                u.source.reject(&u.mount, u.serial);
            }
            io::Error::new(io::ErrorKind::InvalidData, WrongPasswordOrDamaged)
        }))
    }
}

impl AsyncSeek for EncryptedMember {
    fn start_seek(mut self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        Pin::new(&mut self.inner).start_seek(position)
    }

    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Pin::new(&mut self.inner).poll_complete(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6070's PBKDF2-HMAC-SHA1 vector at 4096 rounds, to pin the
    /// primitive, then the format's own split of its output.
    #[test]
    fn pbkdf2_vector() {
        let mut out = [0u8; 20];
        pbkdf2::pbkdf2_hmac::<Sha1>(b"password", b"salt", 4096, &mut out);
        assert_eq!(
            out,
            [
                0x4b, 0x00, 0x79, 0x01, 0xb7, 0x65, 0x48, 0x9a, 0xbe, 0xad, 0x49, 0xd9, 0x26, 0xf7,
                0x21, 0xd0, 0x65, 0xa4, 0x29, 0xc1
            ]
        );
    }

    #[test]
    fn aes_layout() {
        for (b, salt, over) in [(1, 8, 20), (2, 12, 24), (3, 16, 28)] {
            let s = AesStrength::from_byte(b).unwrap();
            assert_eq!((s.salt_len(), s.overhead()), (salt, over));
        }
        assert_eq!(AesStrength::from_byte(0), None);
        assert_eq!(AesStrength::from_byte(4), None);
    }

    #[test]
    fn crc_table_agrees_with_crc32fast() {
        let crc = b"123456789".iter().fold(u32::MAX, |c, &b| crc_byte(c, b));
        assert_eq!(!crc, crc32fast::hash(b"123456789"));
    }
}
