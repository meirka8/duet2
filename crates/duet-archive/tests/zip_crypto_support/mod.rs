// SPDX-License-Identifier: MIT
//! Shared by the encrypted-zip tests: the fixtures, an archive opened with
//! a password cache, and a container whose bytes and errors change under
//! an open reader.

#![allow(dead_code)]

use std::io::{self, SeekFrom};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_trait::async_trait;
use duet_types::{Caps, MetaPatch, Metadata, Result, VPath, VfsError};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{PasswordCache, Secret};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    Mode, RemoveKind, RenameFlags, VolumeStats, WriteOpts,
};
use futures_core::stream::BoxStream;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, ReadBuf};

use crate::common::{World, nested, sftp_root, vp};
use crate::zip_support::{M, PASSWORD};

pub fn fixture(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/zip/encrypted")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

pub fn big_text() -> Vec<u8> {
    b"compressible line\n".repeat(2000)
}

/// The larger member of a fixture, and its CRC-32 (of `mid.bin`, as
/// Info-ZIP recorded it).
pub fn large(fixture: &str) -> &'static str {
    if fixture.contains("stored") {
        "mid.bin"
    } else {
        "big.txt"
    }
}

/// One archive in a world with a password cache.
pub struct Opened {
    pub w: World,
    pub cache: PasswordCache,
    pub root: VPath,
}

impl Opened {
    pub fn new(bytes: &[u8]) -> Opened {
        let w = World::plain();
        let cache = PasswordCache::new();
        w.table.set_secret_source(Some(Arc::new(cache.clone())));
        w.remote.put("/a/t.zip", bytes);
        Opened {
            w,
            cache,
            root: nested("zip", vp("sftp://host/a/t.zip")),
        }
    }

    pub fn unlocked(bytes: &[u8]) -> Opened {
        let o = Self::new(bytes);
        o.password(PASSWORD);
        o
    }

    pub fn password(&self, p: &str) {
        self.cache
            .set(self.root.mount(), Secret::from_slice(p.as_bytes()))
            .unwrap();
    }

    pub fn at(&self, name: &str) -> VPath {
        self.root.join(name).unwrap()
    }

    pub async fn open(&self, name: &str) -> duet_types::Result<Box<dyn duet_vfs::AsyncReadSeek>> {
        self.w.vfs.open_read(&self.at(name)).await
    }

    pub async fn open_err(&self, name: &str) -> Box<VfsError> {
        self.open(name).await.err().expect("must not open")
    }

    pub async fn read(&self, name: &str) -> std::io::Result<Vec<u8>> {
        let mut r = self
            .open(name)
            .await
            .unwrap_or_else(|e| panic!("opening {name}: {e}"));
        let mut v = Vec::new();
        r.read_to_end(&mut v).await?;
        Ok(v)
    }
}

/// Where `name`'s data (encryption header included) is in `zip`.
pub fn data_range(zip: &[u8], name: &str) -> std::ops::Range<usize> {
    let le16 = |at: usize| usize::from(u16::from_le_bytes([zip[at], zip[at + 1]]));
    let le32 = |at: usize| le16(at) | le16(at + 2) << 16;
    let mut at = zip
        .windows(4)
        .position(|w| w == b"PK\x01\x02")
        .expect("a directory");
    loop {
        assert_eq!(&zip[at..at + 4], b"PK\x01\x02", "no member {name}");
        let n = le16(at + 28);
        if &zip[at + 46..at + 46 + n] == name.as_bytes() {
            let (csize, local) = (le32(at + 20), le32(at + 42));
            let start = local + 30 + le16(local + 26) + le16(local + 28);
            return start..start + csize;
        }
        at += 46 + n + le16(at + 30) + le16(at + 32);
    }
}

/// AES member `name` of `zip` as a member to write again: its encrypted
/// bytes and what the directory says of them.
pub fn member_of(zip: &[u8], name: &str) -> M {
    let payload = zip[data_range(zip, name)].to_vec();
    let at = zip
        .windows(46 + name.len())
        .position(|w| w.starts_with(b"PK\x01\x02") && w.ends_with(name.as_bytes()))
        .unwrap();
    let le32 = |i: usize| u32::from_le_bytes(zip[at + i..at + i + 4].try_into().unwrap());
    let extra = &zip[at + 46 + name.len()..];
    let aes = extra
        .windows(4)
        .position(|w| w == [0x01, 0x99, 7, 0])
        .unwrap();
    M::file(name, b"").with(|m| {
        m.method = 99;
        m.flags = 1;
        m.crc = Some(le32(16));
        m.local_crc = m.crc;
        m.usize = Some(u64::from(le32(24)));
        m.cd_extra = extra[aes..aes + 11].to_vec();
        m.payload = Some(payload);
    })
}

/// What a [`LiveFs`] reader finds at the moment it reads.
pub struct Live {
    pub bytes: Vec<u8>,
    /// From this container offset on: an error of this kind, or (`None`)
    /// the end of the file.
    pub fault: Option<(u64, Option<io::ErrorKind>)>,
    /// Reads from this container offset on do not come back.
    pub stall: Option<u64>,
    /// Bytes given out so far.
    pub given: u64,
}

/// A `MemFs` whose readers see changes made after they were opened, while
/// `stat` keeps answering as when the archive was stored.
#[derive(Clone)]
pub struct LiveFs {
    pub inner: MemFs,
    pub live: Arc<Mutex<Live>>,
}

struct LiveReader {
    live: Arc<Mutex<Live>>,
    pos: u64,
    /// A read was left unfinished: as with `tokio::fs::File`, no seek may
    /// start before `poll_complete` was called.
    busy: bool,
}

impl AsyncRead for LiveReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let live = self.live.clone();
        let mut live = live.lock().unwrap();
        if live.stall.is_some_and(|at| self.pos >= at) {
            self.busy = true;
            return Poll::Pending;
        }
        self.busy = false;
        let mut end = live.bytes.len() as u64;
        if let Some(at) = live.stall {
            end = end.min(at);
        }
        if let Some((at, kind)) = live.fault {
            if self.pos >= at {
                return Poll::Ready(match kind {
                    Some(k) => Err(k.into()),
                    None => Ok(()),
                });
            }
            end = end.min(at);
        }
        let from = self.pos.min(end) as usize;
        let n = buf.remaining().min(end as usize - from);
        buf.put_slice(&live.bytes[from..from + n]);
        self.pos += n as u64;
        live.given += n as u64;
        Poll::Ready(Ok(()))
    }
}

impl AsyncSeek for LiveReader {
    fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        if self.busy {
            return Err(io::Error::other("other file operation is pending"));
        }
        let len = self.live.lock().unwrap().bytes.len() as u64;
        self.pos = match position {
            SeekFrom::Start(n) => n,
            SeekFrom::End(d) => len.checked_add_signed(d).unwrap(),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d).unwrap(),
        };
        Ok(())
    }

    fn poll_complete(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        self.busy = false;
        Poll::Ready(Ok(self.pos))
    }
}

/// An archive on a [`LiveFs`], unlocked and held open.
pub async fn opened_live(bytes: &[u8]) -> (Opened, Arc<Mutex<Live>>, duet_vfs::MountLease) {
    let o = Opened::unlocked(bytes);
    let live = Arc::new(Mutex::new(Live {
        bytes: bytes.to_vec(),
        fault: None,
        stall: None,
        given: 0,
    }));
    o.w.table.register_root(
        sftp_root(),
        Arc::new(LiveFs {
            inner: o.w.remote.clone(),
            live: live.clone(),
        }),
    );
    let tab = o.w.table.mount(o.root.mount(), "tab").await.unwrap();
    (o, live, tab)
}

#[async_trait]
impl FileSystem for LiveFs {
    fn scheme(&self) -> &'static str {
        self.inner.scheme()
    }
    fn caps(&self) -> Caps {
        self.inner.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        self.inner.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, opts: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        self.inner.read_dir(p, opts)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        self.inner.stat(p, follow).await
    }
    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        self.inner.volume_stats(p).await
    }
    async fn open_read(&self, _p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        Ok(Box::new(LiveReader {
            live: self.live.clone(),
            pos: 0,
            busy: false,
        }))
    }
    async fn open_write(&self, p: &VPath, o: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        self.inner.open_write(p, o).await
    }
    async fn create_dir(&self, p: &VPath, mode: Option<Mode>) -> Result<()> {
        self.inner.create_dir(p, mode).await
    }
    async fn remove(&self, p: &VPath, kind: RemoveKind) -> Result<()> {
        self.inner.remove(p, kind).await
    }
    async fn rename(&self, from: &VPath, to: &VPath, flags: RenameFlags) -> Result<()> {
        self.inner.rename(from, to, flags).await
    }
    async fn link(&self, source: &VPath, dest: &VPath) -> Result<()> {
        self.inner.link(source, dest).await
    }
    async fn symlink(&self, target: &str, link_path: &VPath) -> Result<()> {
        self.inner.symlink(target, link_path).await
    }
    async fn set_meta(&self, p: &VPath, m: &MetaPatch) -> Result<()> {
        self.inner.set_meta(p, m).await
    }
    fn watch(&self, p: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        self.inner.watch(p)
    }
    async fn server_side_copy(
        &self,
        from: &VPath,
        to: &VPath,
        on_progress: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        self.inner.server_side_copy(from, to, on_progress).await
    }
}
