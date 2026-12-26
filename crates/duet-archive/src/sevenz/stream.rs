// SPDX-License-Identifier: MIT
//! What a member stream (`solid/stream.rs`) reads a 7z file with: the
//! block's [`Worker`]s. A read takes the stream's worker or the mount's best
//! idle one, and hands the worker back when the member is done. Nothing
//! that a password protects, be it by the archive's encrypted names or as
//! part of an encrypted archive further out, is kept in spill files.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use duet_types::{ErrorKind, VfsError};
use duet_vfs::mount::MountSource;
use tokio::runtime::Handle;

use super::key::KeyedPassword;
use super::worker::{Counters, Failure, Pool, Start, Worker};
use super::{FileInfo, Info};
use crate::solid::budget::{MemBudget, abandoned};
use crate::solid::source::vfs_to_io;
use crate::solid::spill::MemberSpills;
use crate::solid::stream::Unpack;
use crate::zip::WrongPasswordOrDamaged;
use crate::zip::crypto::UsedSecret;

/// The password a member is read with.
#[derive(Clone)]
pub(super) struct Key {
    pub(super) password: KeyedPassword,
    pub(super) used: Arc<UsedSecret>,
    /// Blocks in which a file came out with the right checksum: there, a
    /// wrong one means damage, not a wrong password.
    pub(super) proven: Arc<Mutex<HashSet<usize>>>,
}

impl Key {
    pub(super) fn proven_in(&self, block: usize) -> bool {
        self.proven
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&block)
    }
}

/// What every stream of one mount shares.
pub(super) struct Shared {
    pub(super) pool: Pool,
    pub(super) budget: Arc<MemBudget>,
    pub(super) spills: MemberSpills,
    pub(super) counters: Arc<Counters>,
    /// How far each damaged block can be unpacked: every file behind that
    /// would cost a pass only to fail again. Not kept for encrypted ones,
    /// where another password may do better.
    pub(super) damaged: Mutex<HashMap<usize, (u64, &'static str)>>,
}

/// What the streams of one open share.
pub(super) struct Ctx {
    pub(super) src: MountSource,
    pub(super) info: Arc<Info>,
    pub(super) shared: Arc<Shared>,
    pub(super) handle: Handle,
    pub(super) key: Option<Key>,
}

fn damaged(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the archive is damaged: {what}"),
    )
}

impl Ctx {
    /// Whether a password protects what is read, here or further out:
    /// then none of it goes to the disk.
    fn confidential(&self) -> bool {
        self.key.is_some() || self.src.confidential || self.info.names_encrypted
    }

    /// Reads `buf.len()` bytes at `at` in `block` with `worker`, or a
    /// better one. Blocking.
    pub(super) fn read_block(
        &self,
        worker: &mut Option<Worker>,
        block: usize,
        at: u64,
        len: usize,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<u8>, Failure> {
        if self.key.is_none()
            && let Some((good, what)) = self.damaged().get(&block).copied()
            && at.saturating_add(len as u64) > good
        {
            return Err(Failure::Damaged { what, at: None });
        }
        let serial = self.key.as_ref().map_or(0, |k| k.used.serial);
        let start = Start {
            src: &self.src,
            info: &self.info,
            budget: &self.shared.budget,
            counters: &self.shared.counters,
            handle: &self.handle,
            password: self.key.as_ref().map(|k| &k.password),
            serial,
        };
        loop {
            let mut w = match worker.take() {
                Some(w) if w.can_reach(block, serial, at) => w,
                other => {
                    if let Some(w) = other {
                        self.shared.pool.release(w);
                    }
                    self.shared
                        .pool
                        .acquire(&start, block, at)
                        .map_err(Failure::Io)?
                }
            };
            let was_used = w.was_used();
            match w.read(at, vec![0; len], cancel) {
                Ok(data) => {
                    *worker = Some(w);
                    return Ok(data);
                }
                // It had ended by itself. The next is a new one sooner or
                // later: the pool runs out of old ones.
                Err(Failure::Gone) if was_used => {}
                Err(Failure::Cancelled) => {
                    self.shared.pool.release(w);
                    return Err(Failure::Cancelled);
                }
                Err(Failure::Damaged { what, at }) => {
                    match at {
                        Some(good) if self.key.is_none() => {
                            self.damaged().entry(block).or_insert((good, what));
                        }
                        // One file's checksum: the files after it are
                        // still there to be read.
                        None => self.shared.pool.release(w),
                        _ => {}
                    }
                    return Err(Failure::Damaged { what, at });
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn damaged(&self) -> std::sync::MutexGuard<'_, HashMap<usize, (u64, &'static str)>> {
        self.shared
            .damaged
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// The error a reader of a file in `block` gets.
    fn error(&self, f: Failure, block: usize) -> io::Error {
        match f {
            Failure::Cancelled => abandoned(),
            Failure::Io(e) => e,
            Failure::Refused(m) => vfs_to_io(Box::new(VfsError::new(ErrorKind::Fatal, m))),
            Failure::Gone => io::Error::other("the 7z decoder stopped unexpectedly"),
            Failure::Damaged { what, .. } => match &self.key {
                Some(key) if !key.proven_in(block) => {
                    tracing::debug!(
                        "an encrypted 7z member failed its integrity check; password dropped"
                    );
                    key.used.source.reject(&key.used.mount, key.used.serial);
                    io::Error::new(io::ErrorKind::InvalidData, WrongPasswordOrDamaged)
                }
                _ => damaged(what),
            },
        }
    }

    /// A file was read to its end and is right.
    pub(super) fn proven(&self, file: &FileInfo, block: usize) {
        if let Some(key) = &self.key
            && file.crc.is_some()
        {
            key.proven
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(block);
        }
    }
}

/// One file, unpacked from its block.
pub(super) struct Member {
    pub(super) ctx: Arc<Ctx>,
    /// The file's number in the archive.
    pub(super) file: usize,
    pub(super) block: usize,
}

impl Unpack for Member {
    type Worker = Worker;

    fn size(&self) -> u64 {
        self.ctx.info.files[self.file].size
    }

    fn handle(&self) -> &Handle {
        &self.ctx.handle
    }

    fn spills(&self) -> Option<(&MemberSpills, u64)> {
        (!self.ctx.confidential()).then_some((&self.ctx.shared.spills, self.file as u64))
    }

    fn read(
        &self,
        worker: &mut Option<Worker>,
        at: u64,
        len: usize,
        gone: &Arc<AtomicBool>,
    ) -> io::Result<Vec<u8>> {
        let file = &self.ctx.info.files[self.file];
        let data = self
            .ctx
            .read_block(worker, self.block, file.offset + at, len, gone)
            .map_err(|f| self.ctx.error(f, self.block))?;
        if at + len as u64 == file.size {
            self.ctx.proven(file, self.block);
            // Done with it: the next member's reader can have it now, not
            // only when this stream is dropped.
            if let Some(w) = worker.take() {
                self.ctx.shared.pool.release(w);
            }
        }
        Ok(data)
    }

    fn release(&self, worker: Worker) {
        self.ctx.shared.pool.release(worker);
    }
}
