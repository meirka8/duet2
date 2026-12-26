// SPDX-License-Identifier: MIT
//! Finding out whether a password fits before files are read with it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use duet_types::{ErrorKind, Result, VfsError};
use duet_vfs::mount::{MountSource, Secret};
use sevenz_rust2::Password;
use tokio::runtime::Handle;
use zeroize::Zeroizing;

use super::key::KeyedPassword;
use super::stream::{Ctx, Key};
use super::worker::Failure;
use super::{Info, SevenZFormat, SevenZState, fatal};
use crate::zip::crypto::UsedSecret;
use crate::zip::{MAX_ATTEMPTS, ask};

/// The most that is unpacked to check a password before a file is read.
pub const PASSWORD_TRIAL: u64 = 16 << 20;

/// The longest password a 7z is tried with, in bytes of UTF-8. The work of
/// making a key grows with the length, and the archive says by how much.
pub const LONGEST_PASSWORD: usize = 512;

/// Unpacked per step of a password trial.
const TRIAL_STEP: usize = 256 * 1024;

/// The password as 7z hashes it; `None` for one that cannot be right.
pub(super) fn utf16(secret: &Secret) -> Option<KeyedPassword> {
    let text = std::str::from_utf8(secret.expose()).ok()?;
    if text.len() > LONGEST_PASSWORD {
        return None;
    }
    // The capacity is never outgrown, so no copy is left behind.
    let mut bytes = Zeroizing::new(Vec::with_capacity(text.len() * 2));
    let mut unit = [0u16; 2];
    for c in text.chars() {
        for u in c.encode_utf16(&mut unit) {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
    }
    (!bytes.is_empty()).then(|| Password::from_raw(&bytes).into())
}

/// Sets a flag when dropped: ends a password trial whose caller is gone.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Whether a password can be tried on file `f`.
fn cheap(info: &Info, f: usize) -> bool {
    let f = &info.files[f];
    f.offset.saturating_add(f.size) <= PASSWORD_TRIAL
}

impl SevenZFormat {
    /// The file to try a password on before reading from `block`: one of
    /// its own if that is cheap (blocks may have different passwords), else
    /// the archive's cheapest.
    fn trial_for(info: &Info, block: usize) -> Option<usize> {
        Self::own_trial(info, block).or_else(|| info.trial.filter(|&f| cheap(info, f)))
    }

    /// A cheap file with a checksum in `block`.
    pub(super) fn own_trial(info: &Info, block: usize) -> Option<usize> {
        let first = info.archive.stream_map.block_first_file_index[block];
        info.files[first..]
            .iter()
            .take_while(|f| f.offset <= PASSWORD_TRIAL)
            .take_while(|f| f.block.is_none_or(|b| b as usize == block))
            .position(|f| f.crc.is_some() && f.size > 0)
            .map(|i| first + i)
            .filter(|&f| cheap(info, f))
    }

    /// Whether `key` opens file `trial`.
    async fn fits(
        src: &MountSource,
        state: &SevenZState,
        info: &Arc<Info>,
        key: &Key,
        trial: usize,
    ) -> Result<bool> {
        let ctx = Ctx {
            src: src.clone(),
            info: info.clone(),
            shared: state.shared.clone(),
            handle: Handle::current(),
            key: Some(key.clone()),
        };
        // Dropped with this future.
        let guard = CancelOnDrop(Arc::default());
        let cancel = guard.0.clone();
        ctx.handle
            .clone()
            .spawn_blocking(move || Self::try_password(&ctx, trial, &cancel))
            .await
            .map_err(|e| fatal(format!("checking the password failed: {e}")))?
    }

    /// Unpacks file `trial` with the context's password. Blocking.
    fn try_password(ctx: &Ctx, trial: usize, cancel: &Arc<AtomicBool>) -> Result<bool> {
        let file = ctx.info.files[trial];
        let block = file.block.unwrap_or(0) as usize;
        let mut worker = None;
        let mut done = 0;
        while done < file.size {
            let n = (file.size - done).min(TRIAL_STEP as u64) as usize;
            match ctx.read_block(&mut worker, block, file.offset + done, n, cancel) {
                Ok(_) => done += n as u64,
                Err(Failure::Damaged { .. }) => return Ok(false),
                Err(Failure::Io(e)) => return Err(Box::new(VfsError::from_io(e))),
                Err(Failure::Cancelled) => return Err(fatal("the read was abandoned")),
                Err(Failure::Refused(m)) => return Err(fatal(m)),
                Err(Failure::Gone) => {
                    return Err(fatal("the 7z decoder stopped unexpectedly"));
                }
            }
        }
        ctx.proven(&file, block);
        if let Some(w) = worker {
            ctx.shared.pool.release(w);
        }
        Ok(true)
    }

    /// The password for reading from `block`, tried out if that is cheap.
    /// `proven`: it has to be, in that very block.
    pub(super) async fn unlock(
        src: &MountSource,
        state: &SevenZState,
        info: &Arc<Info>,
        block: usize,
        proven: bool,
    ) -> Result<Key> {
        let needs = || {
            Box::new(VfsError::new(
                ErrorKind::NeedsPassword,
                "this 7z member is protected by AES-256 encryption",
            ))
        };
        let source = src.options.secrets.clone().ok_or_else(needs)?;
        let mut known = state.key.lock().await;
        for attempt in 0..MAX_ATTEMPTS {
            let Some(secret) = ask(src, attempt).await else {
                if attempt == 0 {
                    // Forgotten since: no copy is kept here either.
                    *known = None;
                    return Err(needs());
                }
                break;
            };
            if let Some(key) = known.as_ref().filter(|k| k.used.serial == secret.serial()) {
                if proven
                    && !key.proven_in(block)
                    && let Some(trial) = Self::own_trial(info, block)
                    && !Self::fits(src, state, info, key, trial).await?
                {
                    continue;
                }
                return Ok(key.clone());
            }
            let Some(password) = utf16(&secret) else {
                continue;
            };
            let key = Key {
                password,
                used: Arc::new(UsedSecret {
                    source: source.clone(),
                    mount: src.id.clone(),
                    serial: secret.serial(),
                }),
                proven: Arc::default(),
            };
            drop(secret);
            if let Some(trial) = Self::trial_for(info, block)
                && !Self::fits(src, state, info, &key, trial).await?
            {
                continue;
            }
            *known = Some(key.clone());
            return Ok(key);
        }
        Err(Box::new(VfsError::new(
            ErrorKind::BadPassword,
            "the password does not open this 7z member",
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_convert() {
        let p = utf16(&Secret::from_slice("a\u{e9}\u{1f600}".as_bytes())).unwrap();
        assert_eq!(p.as_slice(), [0x61, 0, 0xe9, 0, 0x3d, 0xd8, 0x00, 0xde]);
        assert!(utf16(&Secret::from_slice(b"")).is_none());
        assert!(utf16(&Secret::from_slice(b"\xff")).is_none());
        let long = |n| utf16(&Secret::from_slice("w".repeat(n).as_bytes()));
        assert!(long(LONGEST_PASSWORD).is_some());
        assert!(long(LONGEST_PASSWORD + 1).is_none());
    }
}
