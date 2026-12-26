// SPDX-License-Identifier: MIT
//! T-6.1.10: a job reads the archives it was planned with
//! ([`Vfs::pinned`]), for every registered format: another version is never
//! mixed in, and a changed archive is recognised as such.

mod cab_util;
mod common;
mod iso_util;
mod rpm_util;
mod sevenz_support;
mod tar_util;
mod zip_support;

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use common::*;
use duet_archive::{ArchiveLimits, Formats};
use duet_types::{
    Caps, ContainerMatch, EntryKind, ErrorKind, MetaPatch, Metadata, Result, UnixPathBuf, VPath,
    VfsError,
};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{ArchiveChanged, MountOptions, Secret, SecretSource};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    LocalFs, Mode, RemoveKind, RenameFlags, Vfs, VolumeStats, WriteOpts,
};
use futures_core::stream::BoxStream;
use tar_util::{Comp, TarW, compress, pattern};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, ReadBuf};

type Files<'a> = &'a [(&'a str, &'a [u8])];

/// An archive to test with: its scheme, the folder its files are in, and
/// how to make one.
struct Kind {
    name: &'static str,
    scheme: &'static str,
    below: &'static str,
    make: fn(Files) -> Vec<u8>,
}

fn tar(files: Files) -> Vec<u8> {
    let mut w = TarW::new();
    for (name, data) in files {
        w.file(name, data);
    }
    w.finish()
}

fn deb(files: Files) -> Vec<u8> {
    let mut out = b"!<arch>\n".to_vec();
    let mut control = TarW::new();
    let control = control.file("./control", b"Package: demo\n").finish();
    for (name, data) in [
        ("debian-binary", b"2.0\n".to_vec()),
        ("control.tar.gz", compress(Comp::Gz, &control)),
        ("data.tar.gz", compress(Comp::Gz, &tar(files))),
    ] {
        out.extend(header(name, &data.len().to_string()));
        out.extend(&data);
        if out.len() % 2 == 1 {
            out.push(b'\n');
        }
    }
    out
}

const KINDS: &[Kind] = &[
    Kind {
        name: "ar",
        scheme: "ar",
        below: "",
        make: |f| {
            let files: Vec<_> = f.iter().map(|(n, d)| (n.as_bytes(), *d)).collect();
            ar_gnu(&files)
        },
    },
    Kind {
        name: "zip",
        scheme: "zip",
        below: "",
        make: |f| {
            let file = |(n, d): &(&str, &[u8])| zip_support::M::file(n, d).deflated();
            zip_support::zip(&f.iter().map(file).collect::<Vec<_>>())
        },
    },
    Kind {
        name: "zip, stored",
        scheme: "zip",
        below: "",
        make: |f| {
            let file = |(n, d): &(&str, &[u8])| zip_support::M::file(n, d);
            zip_support::zip(&f.iter().map(file).collect::<Vec<_>>())
        },
    },
    Kind {
        name: "tar",
        scheme: "tar",
        below: "",
        make: tar,
    },
    Kind {
        name: "tar.gz",
        scheme: "tar",
        below: "",
        make: |f| compress(Comp::Gz, &tar(f)),
    },
    Kind {
        name: "tar.bz2",
        scheme: "tar",
        below: "",
        make: |f| compress(Comp::Bz2, &tar(f)),
    },
    Kind {
        name: "tar.xz",
        scheme: "tar",
        below: "",
        make: |f| compress(Comp::Xz, &tar(f)),
    },
    Kind {
        name: "tar.zst",
        scheme: "tar",
        below: "",
        make: |f| compress(Comp::Zst, &tar(f)),
    },
    Kind {
        name: "deb",
        scheme: "deb",
        below: "data",
        make: deb,
    },
    Kind {
        name: "rpm",
        scheme: "rpm",
        below: "",
        make: |f| {
            let file = |(n, d): &(&str, &[u8])| rpm_util::F::file(&format!("./{n}"), d);
            rpm_util::rpm(&f.iter().map(file).collect::<Vec<_>>(), Comp::Gz)
        },
    },
    Kind {
        name: "iso",
        scheme: "iso",
        below: "",
        make: |f| {
            let file = |(n, d): &(&str, &[u8])| iso_util::N::file(n, d);
            let files: Vec<_> = f.iter().map(file).collect();
            iso_util::iso(iso_util::Names::Rock, &files)
        },
    },
    Kind {
        name: "cab",
        scheme: "cab",
        below: "",
        make: |f| {
            let folder = cab_util::Fo::new(cab_util::Method::MsZip, f);
            cab_util::cab(&[folder], false)
        },
    },
    Kind {
        name: "7z",
        scheme: "sevenz",
        below: "",
        make: |f| {
            let file = |(n, d): &(&str, &[u8])| sevenz_support::E::file(n, *d);
            sevenz_support::sevenz(&[sevenz_support::B::lzma2(f.iter().map(file).collect())])
        },
    },
];

/// A format that is registered is tested here.
#[test]
fn every_registered_format_is_here() {
    let mut have: Vec<_> = KINDS.iter().map(|k| k.scheme).collect();
    let mut wanted = Formats::builtin().schemes();
    have.sort();
    have.dedup();
    wanted.sort();
    assert_eq!(have, wanted);
}

/// Where the archive is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    OnDisk,
    /// In a plain tar on the disk, and read in place.
    InTar,
    /// In a `tar.gz` on the disk, so that a private copy of it is read.
    InTarGz,
}

/// A world with one archive, and its file on the disk.
struct Job {
    w: World,
    vfs: Vfs,
    file: PathBuf,
    root: VPath,
    below: &'static str,
}

fn local(path: &Path) -> VPath {
    VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap())
}

impl Job {
    fn wrap(place: Place, archive: &[u8]) -> Vec<u8> {
        match place {
            Place::OnDisk => archive.to_vec(),
            Place::InTar => tar(&[("inner", archive), ("beside", b"beside")]),
            Place::InTarGz => {
                compress(Comp::Gz, &tar(&[("inner", archive), ("beside", b"beside")]))
            }
        }
    }

    fn new(k: &Kind, place: Place, files: Files) -> Job {
        let w = World::plain();
        std::fs::create_dir(w.dir.path().join("folder")).unwrap();
        let file = w.dir.path().join("folder/container");
        std::fs::write(&file, Self::wrap(place, &(k.make)(files))).unwrap();
        // Older than the change that sets it, as after a copy or a download.
        let f = std::fs::File::options().write(true).open(&file).unwrap();
        let then = std::time::Duration::new(1_700_000_000, 5);
        f.set_modified(std::time::UNIX_EPOCH + then).unwrap();
        let on_disk = local(&file);
        let root = match place {
            Place::OnDisk => nested(k.scheme, on_disk),
            _ => nested(k.scheme, nested("tar", on_disk).join("inner").unwrap()),
        };
        Job {
            vfs: Vfs::new(w.table.clone()),
            w,
            file,
            root,
            below: k.below,
        }
    }

    fn at(&self, name: &str) -> VPath {
        let folder = match self.below {
            "" => self.root.clone(),
            below => self.root.join(below).unwrap(),
        };
        folder.join(name).unwrap()
    }

    fn on(&self, drive: &Drive) {
        let id = duet_types::MountId::local();
        self.w.table.register_root(id, Arc::new(drive.clone()));
    }

    async fn pin(&self) -> Vfs {
        let mounts = [self.root.mount()];
        let options = MountOptions::default();
        self.vfs.pin(mounts, "job", options).await.unwrap()
    }
}

async fn read(fs: &dyn FileSystem, p: &VPath) -> Result<Vec<u8>> {
    let mut r = fs.open_read(p).await?;
    let mut v = Vec::new();
    // As the executor takes a reader's error.
    r.read_to_end(&mut v).await.map_err(VfsError::from_io)?;
    Ok(v)
}

fn ctime(p: &Path) -> (i64, i64) {
    let m = std::fs::metadata(p).unwrap();
    (m.ctime(), m.ctime_nsec())
}

/// `bytes` in the file itself, not in another one in its place, and the
/// modification time put back.
fn rewrite(file: &Path, bytes: &[u8]) {
    let old = ctime(file);
    let modified = std::fs::metadata(file).unwrap().modified().unwrap();
    // Until the kernel's clock shows it.
    while ctime(file) == old {
        std::fs::write(file, bytes).unwrap();
        let f = std::fs::File::options().write(true).open(file).unwrap();
        f.set_modified(modified).unwrap();
    }
}

fn is_changed(what: &str, r: Result<Vec<u8>>, file: &Path) {
    let e = r.expect_err(what);
    assert_eq!(e.kind(), ErrorKind::Fatal, "{what}: not tried again: {e}");
    let why = ArchiveChanged::of(&e).unwrap_or_else(|| panic!("{what}: {e:?}"));
    assert_eq!(why.container, local(file), "{what}");
    assert!(
        e.message().contains("the archive was changed"),
        "{what}: {e}"
    );
}

const X: &[u8] = &[b'x'; 3000];
const Y: &[u8] = &[b'y'; 3000];

/// The archive is replaced, rewritten or gone: what the job had listed
/// stays, nothing of the new version is read as a member of the old one,
/// and the failure says why. The router itself serves the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_archive_is_never_mixed_with_the_old_one() {
    let one: Files = &[("a", X), ("b", Y), ("c", b"last")];
    let two: Files = &[("b", X), ("a", Y), ("c", b"LAST")];
    for k in KINDS {
        for place in [Place::OnDisk, Place::InTar, Place::InTarGz] {
            for how in ["replaced", "rewritten", "deleted", "a file for its folder"] {
                let what = format!("{} {place:?}, {how}", k.name);
                let job = Job::new(k, place, one);
                let pinned = job.pin().await;
                assert_eq!(read(&pinned, &job.at("a")).await.unwrap(), X, "{what}");
                let new = Job::wrap(place, &(k.make)(two));
                let folder = job.file.parent().unwrap();
                match how {
                    "replaced" => {
                        let other = job.w.dir.path().join("other");
                        std::fs::write(&other, &new).unwrap();
                        std::fs::rename(&other, &job.file).unwrap();
                    }
                    "rewritten" => rewrite(&job.file, &new),
                    "deleted" => std::fs::remove_file(&job.file).unwrap(),
                    _ => {
                        std::fs::remove_dir_all(folder).unwrap();
                        std::fs::write(folder, b"").unwrap();
                    }
                }
                if place == Place::InTarGz {
                    // A copy of the inner archive is read, all of it old.
                    assert_eq!(read(&pinned, &job.at("b")).await.unwrap(), Y, "{what}");
                } else {
                    for name in ["b", "a", "c"] {
                        let r = read(&pinned, &job.at(name)).await;
                        is_changed(&format!("{what}, {name}"), r, &job.file);
                        let r = pinned.open_regular(&job.at(name)).await;
                        let r = match r {
                            Ok(Some(mut r)) => {
                                let mut v = Vec::new();
                                let r = r.read_to_end(&mut v).await.map(|_| v);
                                r.map_err(|e| Box::new(VfsError::from_io(e)))
                            }
                            Ok(None) => panic!("{what}"),
                            Err(e) => Err(e),
                        };
                        is_changed(&what, r, &job.file);
                    }
                }
                if place != Place::OnDisk {
                    let beside = nested("tar", local(&job.file)).join("beside").unwrap();
                    is_changed(&what, read(&pinned, &beside).await, &job.file);
                }
                let c = pinned.stat(&job.at("c"), false).await.unwrap();
                assert_eq!((c.kind, c.size), (EntryKind::File, 4), "{what}");
                if ["replaced", "rewritten"].contains(&how) {
                    assert!(!job.w.table.refresh(&pinned.pins()[0]).await.unwrap());
                    let now = read(&job.vfs, &job.at("b")).await.unwrap();
                    assert_eq!(now, X, "{what}: the present one");
                }
                drop(pinned);
                assert_eq!(job.w.table.live(), [], "{what}");
            }
        }
    }
}

/// A member that is being read when its archive is rewritten in place does
/// not come to an end, whatever its decoder made of the bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_read_across_a_rewrite_has_no_end() {
    let [big, other] = [1, 2].map(|seed| pattern(700_000, seed));
    for k in KINDS {
        for place in [Place::OnDisk, Place::InTar] {
            let what = format!("{} {place:?}", k.name);
            let job = Job::new(k, place, &[("first", X), ("big", &big)]);
            let pinned = job.pin().await;
            for changed in [false, true] {
                let mut r = pinned.open_read(&job.at("big")).await.unwrap();
                let mut v = vec![0; 100];
                r.read_exact(&mut v).await.unwrap();
                if changed {
                    let new = (k.make)(&[("first", X), ("big", &other)]);
                    rewrite(&job.file, &Job::wrap(place, &new));
                }
                let end = r.read_to_end(&mut v).await;
                if changed {
                    let end = end.map(|_| v).map_err(|e| Box::new(VfsError::from_io(e)));
                    is_changed(&what, end, &job.file);
                } else {
                    end.unwrap();
                    assert!(v == big, "{what}");
                    // Again, after the end.
                    use tokio::io::AsyncSeekExt;
                    r.seek(std::io::SeekFrom::Start(0)).await.unwrap();
                    v.clear();
                    r.read_to_end(&mut v).await.unwrap();
                    assert!(v == big, "{what}, again");
                }
            }
        }
    }
}

/// What a view is pinned to is all it reads, also when nothing changed but
/// the mount was retired, and it holds the leases for as long as it lives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_has_its_own_archives_and_no_others() {
    let zip = &KINDS[1];
    let job = Job::new(zip, Place::InTar, &[("a", X), ("b", Y)]);
    let beside = nested("tar", local(&job.file)).join("beside").unwrap();
    let pinned = job.pin().await;
    let depths: Vec<_> = pinned.pins().iter().map(|l| l.id().depth()).collect();
    assert_eq!(depths, [2, 1], "the one around it too");
    assert_eq!(read(&pinned, &beside).await.unwrap(), b"beside");

    let other = job.w.dir.path().join("other.zip");
    std::fs::write(&other, (zip.make)(&[("a", X)])).unwrap();
    let elsewhere = nested("zip", local(&other)).join("a").unwrap();
    let e = read(&pinned, &elsewhere).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Fatal);
    assert_eq!(ArchiveChanged::of(&e), None);
    assert!(pinned.caps_for(&elsewhere).is_empty());
    assert!(pinned.content_traits(&elsewhere).encrypted, "who knows");
    // Files on the disk, where a job writes, are reached as ever.
    assert!(pinned.stat(&local(&other), false).await.is_ok());

    // Retired, though it is the same file.
    let place = pinned.read_locality(&job.at("b"));
    assert!(place.is_some());
    assert!(job.w.table.retire(nested("tar", local(&job.file)).mount()));
    assert_eq!(read(&pinned, &job.at("b")).await.unwrap(), Y);
    assert_eq!(pinned.read_locality(&job.at("b")), place);
    let confined = pinned.confined(&[local(job.w.dir.path()).into()]).unwrap();
    assert_eq!(read(&*confined, &job.at("b")).await.unwrap(), Y);
    let e = read(&*confined, &elsewhere).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Fatal, "confined, it is still pinned");

    // Both the old and the new mount: never in one view.
    let old = pinned.pins()[1].clone_as("job");
    let new = job.w.table.mount(job.root.mount(), "job").await.unwrap();
    let e = job.vfs.pinned([old, new]).await.map(|_| ()).unwrap_err();
    assert!(ArchiveChanged::of(&e).is_some(), "{e}");

    let clone = pinned.clone();
    drop((pinned, confined));
    assert!(!job.w.table.live().is_empty());
    drop(clone);
    assert_eq!(job.w.table.live(), []);
}

/// The stamp is of the outermost file, whatever is nested in it, and tells
/// the next run whether the plan holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stamp_says_whether_the_plan_holds() {
    let zip = &KINDS[1];
    for place in [Place::OnDisk, Place::InTar, Place::InTarGz] {
        let job = Job::new(zip, place, &[("a", X), ("b", Y)]);
        let stamp = async || {
            let pinned = job.pin().await;
            let all: Vec<_> = pinned.pins().iter().map(|l| l.container()).collect();
            assert!(all.iter().all(|s| s == &all[0]), "{all:?}");
            all[0].clone().unwrap()
        };
        let was = stamp().await;
        let m = std::fs::metadata(&job.file).unwrap();
        assert_eq!(was.path, local(&job.file));
        let now = duet_vfs::mount::container_stamp(&LocalFs, &was.path).await;
        assert_eq!(now.unwrap(), was, "one way to look at it");
        assert_eq!((was.dev, was.ino), (Some(m.dev()), Some(m.ino())));
        assert_eq!(was.size, m.len());
        assert_eq!(
            was.changed.map(|t| (t.secs, i64::from(t.nanos))),
            Some(ctime(&job.file))
        );
        assert_eq!(was.compare(&stamp().await), ContainerMatch::Same);
        let bytes = std::fs::read(&job.file).unwrap();
        rewrite(&job.file, &bytes);
        assert_eq!(was.compare(&stamp().await), ContainerMatch::Perhaps);
        let other = job.w.dir.path().join("other");
        std::fs::copy(&job.file, &other).unwrap();
        std::fs::rename(&other, &job.file).unwrap();
        assert_eq!(was.compare(&stamp().await), ContainerMatch::Different);
    }
    let w = World::plain();
    let disk = duet_types::MountId::local();
    let disk = w.table.mount(&disk, "job").await.unwrap();
    assert_eq!(disk.container(), None, "not an archive");
}

struct NeverAsk;

#[async_trait]
impl SecretSource for NeverAsk {
    async fn secret(&self, _: &duet_types::MountId, _: u32) -> Option<Secret> {
        panic!("asked for a password");
    }
}

/// A plan can count what needs a password, and what was left out, without
/// asking for one or reading a byte.
#[tokio::test]
async fn encrypted_and_hidden_members_are_counted_for_free() {
    use sevenz_support::encrypted;
    use zip_support::{M, zip};
    let owned = |n: &str| (n.to_owned(), b"some text".to_vec());
    let archives = [
        (
            "zip",
            zip(&[
                M::file("clear", "text"),
                M::file("aes", "text").aes(2),
                M::file("old", "text").zipcrypto(),
                M::file("../up", "text"),
                M::file("/abs", "text"),
            ]),
            vec!["aes", "old"],
            2,
        ),
        (
            "sevenz",
            encrypted(
                &[("", vec![owned("clear")]), ("pw", vec![owned("locked")])],
                false,
            ),
            vec!["locked"],
            0,
        ),
    ];
    let mut links = TarW::new();
    links.file("clear", b"text").symlink("nowhere", "missing");
    let links = ("tar", links.finish(), vec![], 0);
    for (scheme, bytes, locked, hidden) in archives.into_iter().chain([links]) {
        let w = World::plain();
        w.table.set_secret_source(Some(Arc::new(NeverAsk)));
        let file = w.dir.path().join("t");
        std::fs::write(&file, bytes).unwrap();
        let root = nested(scheme, local(&file));
        let vfs = Vfs::new(w.table.clone());
        let options = MountOptions::default();
        let pinned = vfs.pin([root.mount()], "job", options).await.unwrap();
        for name in ["clear"].iter().chain(&locked) {
            let p = root.join(name).unwrap();
            assert!(pinned.stat(&p, false).await.is_ok(), "{scheme} {name}");
            let t = pinned.content_traits(&p);
            assert_eq!(t.encrypted, locked.contains(name), "{scheme} {name}");
            assert!(t.foreign_metadata);
        }
        assert_eq!(pinned.pins()[0].hidden_members(), hidden, "{scheme}");
        let nowhere = pinned.content_traits(&root.join("nowhere").unwrap());
        assert_eq!(nowhere.encrypted, scheme != "tar", "not there, or a link");
    }
}

/// Every hard link counts in full: each would become a file of its own.
/// They cost nothing in the archive, so nothing else holds them back.
#[tokio::test]
async fn hard_links_count_towards_the_total_size() {
    let limits = ArchiveLimits {
        max_total_size: 100_000,
        ..ArchiveLimits::DEFAULT
    };
    let links = |n: usize| {
        let mut w = TarW::new();
        w.file("a", &[1; 10_000]);
        for i in 0..n {
            // Some to the link before, not to the file.
            let to = if i % 2 == 1 {
                format!("l{}", i - 1)
            } else {
                "a".into()
            };
            w.hardlink(&format!("l{i}"), &to);
        }
        w.finish()
    };
    let packages = |n: u32| {
        let mut files: Vec<_> = (0..n)
            .map(|i| rpm_util::F::hard(&format!("./l{i}"), 7, b""))
            .collect();
        files.push(rpm_util::F::hard("./a", 7, [1; 10_000]));
        rpm_util::rpm(&files, Comp::Gz)
    };
    for (scheme, fits, over) in [
        ("tar", links(9), links(10)),
        ("rpm", packages(9), packages(10)),
    ] {
        let w = World::new(MemFs::new(), limits);
        for (name, bytes) in [("fits", fits), ("over", over)] {
            w.remote.put(&format!("/{name}"), &bytes);
            let root = nested(scheme, vp(&format!("sftp://host/{name}")));
            let open = w.table.mount(root.mount(), "job").await;
            if name == "fits" {
                open.unwrap();
            } else {
                let e = open.map(|_| ()).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::Fatal, "{scheme}");
                assert!(
                    e.message().contains("unpacks to more than"),
                    "{scheme}: {e}"
                );
            }
        }
    }
}

// ------------------------------------------------------------ giving up

/// A drive that gives out no more bytes once `hung`.
#[derive(Clone, Default)]
struct Drive(Arc<DriveState>);

type Hook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct DriveState {
    hung: AtomicBool,
    waiting: Mutex<Vec<Waker>>,
    /// Told when a read waits, and when a file is closed.
    news: tokio::sync::Notify,
    open: AtomicUsize,
    read: AtomicU64,
    /// Every look at a file finds another time, and there is no reading in
    /// place.
    restless: AtomicBool,
    /// The time of the last change is the modification time, as on FAT.
    fat: AtomicBool,
    /// No reading in place, but nothing else is odd.
    copied: AtomicBool,
    looks: AtomicU64,
    /// Looks fail, or get no answer at all.
    failing: AtomicBool,
    silent: AtomicBool,
    /// What the system remembers of the file on a server, until it is asked
    /// anew.
    remembered: Mutex<Option<Metadata>>,
    /// Added to the number of every file.
    renumbered: AtomicU64,
    /// What another program does before the look with this number.
    at_look: Mutex<Vec<(u64, Hook)>>,
    /// And once this many bytes were read.
    at_byte: Mutex<Option<(u64, Hook)>>,
}

impl Drive {
    fn hang(&self) {
        self.0.hung.store(true, Ordering::SeqCst);
    }

    /// Memory runs short, and the drive is a FAT one: files that nobody has
    /// open are forgotten and get other numbers.
    fn forget(&self) {
        if self.0.open.load(Ordering::SeqCst) == 0 {
            self.0.renumbered.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn go_on(&self) {
        let mut waiting = self.0.waiting.lock().unwrap();
        self.0.hung.store(false, Ordering::SeqCst);
        waiting.drain(..).for_each(Waker::wake);
    }

    async fn until(&self, done: impl Fn(&DriveState) -> bool) {
        loop {
            let news = self.0.news.notified();
            if done(&self.0) {
                return;
            }
            news.await;
        }
    }

    fn reads_wait(state: &DriveState) -> bool {
        !state.waiting.lock().unwrap().is_empty()
    }
}

struct DriveFile {
    inner: Box<dyn AsyncReadSeek>,
    drive: Drive,
}

impl Drop for DriveFile {
    fn drop(&mut self) {
        self.drive.0.open.fetch_sub(1, Ordering::SeqCst);
        self.drive.0.news.notify_one();
    }
}

impl AsyncRead for DriveFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        {
            let state = &self.drive.0;
            let mut waiting = state.waiting.lock().unwrap();
            if state.hung.load(Ordering::SeqCst) {
                waiting.push(cx.waker().clone());
                state.news.notify_one();
                return Poll::Pending;
            }
        }
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = (buf.filled().len() - before) as u64;
        let all = n + self.drive.0.read.fetch_add(n, Ordering::SeqCst);
        let mut hook = self.drive.0.at_byte.lock().unwrap();
        if hook.as_ref().is_some_and(|(at, _)| all >= *at) {
            (hook.take().unwrap().1)();
        }
        r
    }
}

impl AsyncSeek for DriveFile {
    fn start_seek(mut self: Pin<&mut Self>, p: std::io::SeekFrom) -> std::io::Result<()> {
        Pin::new(&mut self.inner).start_seek(p)
    }
    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
        Pin::new(&mut self.inner).poll_complete(cx)
    }
}

#[async_trait]
impl FileSystem for Drive {
    fn scheme(&self) -> &'static str {
        "file"
    }
    fn caps(&self) -> Caps {
        let copied = [&self.0.restless, &self.0.copied];
        match copied.iter().any(|c| c.load(Ordering::SeqCst)) {
            true => Caps::empty(),
            false => LocalFs.caps(),
        }
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        self.caps() & LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, o: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        LocalFs.read_dir(p, o)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        if self.0.silent.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let n = self.0.looks.fetch_add(1, Ordering::SeqCst);
        let mut hooks = std::mem::take(&mut *self.0.at_look.lock().unwrap());
        for (_, hook) in hooks.extract_if(.., |(at, _)| *at == n) {
            hook();
        }
        self.0.at_look.lock().unwrap().append(&mut hooks);
        if self.0.failing.load(Ordering::SeqCst) {
            let e = VfsError::new(ErrorKind::Retryable, "no answer from the drive");
            return Err(Box::new(e.with_path(p.clone())));
        }
        if let Some(m) = &*self.0.remembered.lock().unwrap() {
            return Ok(m.clone());
        }
        let mut m = LocalFs.stat(p, follow).await?;
        m.ino = m.ino.map(|i| i + self.0.renumbered.load(Ordering::SeqCst));
        if self.0.fat.load(Ordering::SeqCst) {
            m.changed = m.modified;
        }
        if self.0.restless.load(Ordering::SeqCst) {
            m.modified = Some(duet_types::Timestamp::new(n as i64, 0));
        }
        Ok(m)
    }
    async fn stat_fresh(&self, p: &VPath) -> Result<Metadata> {
        *self.0.remembered.lock().unwrap() = None;
        self.stat(p, true).await
    }
    async fn numbers_are_lent(&self, _: &VPath) -> bool {
        self.0.fat.load(Ordering::SeqCst)
    }
    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        let inner = LocalFs.open_read(p).await?;
        self.0.open.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(DriveFile {
            inner,
            drive: self.clone(),
        }))
    }
    async fn open_write(&self, _: &VPath, _: WriteOpts) -> Result<Box<dyn AsyncWriteCommit>> {
        unreachable!()
    }
    async fn create_dir(&self, _: &VPath, _: Option<Mode>) -> Result<()> {
        unreachable!()
    }
    async fn remove(&self, _: &VPath, _: RemoveKind) -> Result<()> {
        unreachable!()
    }
    async fn rename(&self, _: &VPath, _: &VPath, _: RenameFlags) -> Result<()> {
        unreachable!()
    }
    async fn link(&self, _: &VPath, _: &VPath) -> Result<()> {
        unreachable!()
    }
    async fn symlink(&self, _: &str, _: &VPath) -> Result<()> {
        unreachable!()
    }
    async fn set_meta(&self, _: &VPath, _: &MetaPatch) -> Result<()> {
        unreachable!()
    }
    fn watch(&self, _: &VPath) -> Result<BoxStream<'_, ChangeEvent>> {
        unreachable!()
    }
    async fn server_side_copy(
        &self,
        _: &VPath,
        _: &VPath,
        _: &(dyn Fn(u64) -> bool + Send + Sync),
    ) -> Result<CopyOutcome> {
        unreachable!()
    }
}

/// Dropping a read that waits deep in an archive (the last file of a solid
/// one, on a drive that does not answer) returns at once and frees the
/// thread for others; what still worked on it stops within the next few
/// blocks instead of unpacking up to that file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn giving_up_a_pending_read_waits_for_nothing() {
    // Before the last file: 3 MiB that do not get smaller.
    let far: Vec<_> = (0..3).map(|i| incompressible(1 << 20, i)).collect();
    for k in KINDS {
        for place in [Place::OnDisk, Place::InTar] {
            let what = format!("{} {place:?}", k.name);
            let job = Job::new(
                k,
                place,
                &[("a", &far[0]), ("b", &far[1]), ("c", &far[2]), ("z", X)],
            );
            let drive = Drive::default();
            job.on(&drive);
            let pinned = job.pin().await;
            let before = drive.0.read.load(Ordering::SeqCst);
            drive.hang();
            {
                let p = job.at("z");
                let reading = read(&pinned, &p);
                tokio::select! {
                    r = reading => panic!("{what}: {r:?}"),
                    () = drive.until(Drive::reads_wait) => {}
                }
            }
            // Dropped, with the drive still hanging: that this line is
            // reached is the promise. The view goes too, as after a cancel.
            drop(pinned);
            assert_eq!(job.w.table.live(), [], "{what}");
            // Its thread hears of it at once too, but in its own time.
            let let_go = async {
                while !job.w.table.busy().is_empty() {
                    tokio::task::yield_now().await;
                }
            };
            let let_go = tokio::time::timeout(std::time::Duration::from_secs(20), let_go).await;
            assert!(let_go.is_ok(), "{what}: its thread did not let go");
            drive.go_on();
            drive.until(|s| s.open.load(Ordering::SeqCst) == 0).await;
            let after = drive.0.read.load(Ordering::SeqCst) - before;
            assert!(after <= 1 << 20, "{what}: {after} bytes for nobody");
        }
    }
}

/// A remote file that never holds still is copied and read all the same,
/// and its stamp vouches for nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_that_never_holds_still_opens_from_its_copy() {
    let job = Job::new(&KINDS[1], Place::OnDisk, &[("a", X)]);
    let drive = Drive::default();
    drive.0.restless.store(true, Ordering::SeqCst);
    let e = drive.open_regular_with_metadata(&local(&job.file)).await;
    let e = e.map(|_| ()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Retryable, "by itself it says so");
    job.on(&drive);
    let lease = job.w.table.mount(job.root.mount(), "tab").await.unwrap();
    assert_eq!(lease.container().unwrap().changed, None);
    assert_eq!(read(&job.vfs, &job.at("a")).await.unwrap(), X);
    // Not for a job, which would not know what it copies.
    let options = MountOptions::default;
    let e = job.vfs.pin([job.root.mount()], "job", options()).await;
    let e = e.map(|_| ()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Fatal);
    assert_eq!(e.path(), Some(&local(&job.file)));
    assert!(e.message().contains("copy the archive"), "{e}");
    // Nor an archive in it.
    let job = Job::new(&KINDS[1], Place::InTar, &[("a", X)]);
    job.on(&drive);
    assert_eq!(read(&job.vfs, &job.at("a")).await.unwrap(), X);
    let e = job.vfs.pin([job.root.mount()], "job", options()).await;
    assert_eq!(e.map(|_| ()).unwrap_err().kind(), ErrorKind::Fatal);
}

/// `data` as a gzip stream that is as long for any data of this length.
fn stored_gz(data: &[u8]) -> Vec<u8> {
    let mut out = b"\x1f\x8b\x08\0\0\0\0\0\0\xff".to_vec();
    let last = data.chunks(60_000).count() - 1;
    for (i, block) in data.chunks(60_000).enumerate() {
        out.push(u8::from(i == last));
        let len = block.len() as u16;
        out.extend(len.to_le_bytes());
        out.extend((!len).to_le_bytes());
        out.extend(block);
    }
    out.extend(crc32fast::hash(data).to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out
}

/// The archive is rewritten in place while a private copy of it, or of the
/// one inside it, is made. That copy is never looked at again, so it must
/// not be used: half of it is of the old version.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_made_during_a_rewrite_is_not_used() {
    let [one, two] = [1, 2].map(|seed| incompressible(1_000_000, seed));
    for k in KINDS {
        for inner in [false, true] {
            let what = format!(
                "{}, {}",
                k.name,
                ["itself", "the one inside"][usize::from(inner)]
            );
            let version = |data: &[u8]| {
                let archive = (k.make)(&[("m", data)]);
                match inner {
                    true => stored_gz(&tar(&[("inner", &archive)])),
                    false => archive,
                }
            };
            let (old, new) = (version(&one), version(&two));
            let mut job = Job::new(k, Place::OnDisk, &[]);
            rewrite(&job.file, &old);
            if inner {
                let outer = nested("tar", local(&job.file));
                job.root = nested(k.scheme, outer.join("inner").unwrap());
            }
            let drive = Drive::default();
            drive.0.copied.store(!inner, Ordering::SeqCst);
            // The one around it was read once before, for its list.
            let half = old.len() as u64 / 2 + if inner { old.len() as u64 } else { 0 };
            let (file, bytes) = (job.file.clone(), new.clone());
            let hook: Hook = Box::new(move || rewrite(&file, &bytes));
            *drive.0.at_byte.lock().unwrap() = Some((half, hook));
            job.on(&drive);
            let options = MountOptions::default();
            let e = job.vfs.pin([job.root.mount()], "job", options).await;
            assert!(drive.0.at_byte.lock().unwrap().is_none(), "{what}: no test");
            let e = e.map(|_| ()).expect_err(&what);
            if old.len() == new.len() {
                assert_eq!(e.kind(), ErrorKind::Retryable, "{what}: {e}");
                assert!(e.message().contains("changed"), "{what}: {e}");
            }
            assert_eq!(job.w.table.live(), [], "{what}");
            let pinned = job.pin().await;
            let now = read(&pinned, &job.at("m")).await.unwrap();
            assert!(now == two, "{what}: and now the new one, whole");
        }
    }
}

/// The folder is another one only while the archive is copied. The copy is
/// of the other folder's archive, and must not be shown as this one's, now
/// or when it is opened again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_that_was_another_leaves_nothing_behind() {
    let tar = KINDS.iter().find(|k| k.name == "tar").unwrap();
    let job = Job::new(tar, Place::OnDisk, &[("m", X)]);
    let folder = job.file.parent().unwrap().to_path_buf();
    let [other, away] = ["other", "away"].map(|n| job.w.dir.path().join(n));
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("container"), (tar.make)(&[("m", Y)])).unwrap();
    let drive = Drive::default();
    drive.0.copied.store(true, Ordering::SeqCst);
    let (f, o, a) = (folder.clone(), other.clone(), away.clone());
    let there: Hook = Box::new(move || {
        std::fs::rename(&f, &a).unwrap();
        std::fs::rename(&o, &f).unwrap();
    });
    let back: Hook = Box::new(move || {
        std::fs::rename(&folder, &other).unwrap();
        std::fs::rename(&away, &folder).unwrap();
    });
    // The looks: two for the archive as it is, three around the open for
    // the copy, which therefore says which file it is, and one after it.
    *drive.0.at_look.lock().unwrap() = vec![(2, there), (5, back)];
    job.on(&drive);
    let e = job.w.table.mount(job.root.mount(), "tab").await;
    assert_eq!(e.map(|_| ()).unwrap_err().kind(), ErrorKind::Retryable);
    if let Some((_, back)) = drive.0.at_look.lock().unwrap().pop() {
        back();
    }
    for _ in 0..2 {
        let pinned = job.pin().await;
        assert_eq!(read(&pinned, &job.at("m")).await.unwrap(), X);
    }
}

/// A panel shows an archive that was rewritten while it was opened. A job
/// does not read through that mount, but opens the archive anew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_opens_anew_what_was_opened_while_it_changed() {
    let ar = &KINDS[0];
    {
        let place = Place::OnDisk;
        let job = Job::new(ar, place, &[("m", X)]);
        let drive = Drive::default();
        let new = (ar.make)(&[("m", Y)]);
        let file = job.file.clone();
        let hook: Hook = Box::new(move || rewrite(&file, &new));
        *drive.0.at_byte.lock().unwrap() = Some((1, hook));
        job.on(&drive);
        let shown = job.w.table.mount(job.root.mount(), "tab").await.unwrap();
        assert!(drive.0.at_byte.lock().unwrap().is_none(), "no test");
        let e = job
            .vfs
            .pinned([shown.clone()])
            .await
            .map(|_| ())
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Fatal, "{place:?}");
        assert!(e.message().contains("Try again"), "{e}");
        let pinned = job.pin().await;
        assert_eq!(read(&pinned, &job.at("m")).await.unwrap(), Y, "{place:?}");
        drop(shown);
    }
}

/// An archive that a panel shows is replaced. A job that wants the archive
/// gets the present one, at the first try and at every other; one that wants
/// what the panel shows is told that this is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_is_not_given_the_old_version_a_panel_shows() {
    for k in KINDS {
        for place in [Place::OnDisk, Place::InTar, Place::InTarGz] {
            let what = format!("{} {place:?}", k.name);
            let job = Job::new(k, place, &[("a", X), ("old", X)]);
            let shown = job.w.table.mount(job.root.mount(), "tab").await.unwrap();
            let other = job.w.dir.path().join("other");
            let new = Job::wrap(place, &(k.make)(&[("a", Y)]));
            std::fs::write(&other, new).unwrap();
            std::fs::rename(&other, &job.file).unwrap();
            for _ in 0..2 {
                let pinned = job.pin().await;
                assert_eq!(read(&pinned, &job.at("a")).await.unwrap(), Y, "{what}");
                let old = pinned.stat(&job.at("old"), false).await;
                assert_eq!(old.unwrap_err().kind(), ErrorKind::NotFound, "{what}");
            }
            let of_the_panel = job.vfs.pinned([shown]).await;
            let e = of_the_panel.map(|_| ()).unwrap_err();
            assert!(ArchiveChanged::of(&e).is_some(), "{what}: {e}");
        }
    }
}

/// On FAT a file that nobody has open can come back under another number.
/// While a job reads from it that does not happen: it is held open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pinned_archive_keeps_its_number() {
    for place in [Place::OnDisk, Place::InTar] {
        let job = Job::new(&KINDS[1], place, &[("a", X), ("b", Y)]);
        let drive = Drive::default();
        job.on(&drive);
        let pinned = job.pin().await;
        assert_eq!(drive.0.open.load(Ordering::SeqCst), 1, "{place:?}");
        drive.forget();
        assert_eq!(read(&pinned, &job.at("a")).await.unwrap(), X);
        drive.forget();
        assert_eq!(read(&pinned, &job.at("b")).await.unwrap(), Y);
        // Closed on another thread, and until then it is said to be busy.
        drop(pinned);
        drive.until(|s| s.open.load(Ordering::SeqCst) == 0).await;
    }
}

/// The look at the archive at a member's end fails, or gets no answer: that
/// is not the end.
#[tokio::test]
async fn a_failed_look_is_not_the_end() {
    let job = Job::new(&KINDS[3], Place::OnDisk, &[("a", X)]);
    let drive = Drive::default();
    job.on(&drive);
    let pinned = job.pin().await;
    // (A job's reader looks as soon as it has read the last bytes itself.)
    let state = Arc::downgrade(&drive.0);
    let fails = move || {
        let state = state.upgrade().unwrap();
        state.failing.store(true, Ordering::SeqCst);
    };
    let all = drive.0.read.load(Ordering::SeqCst) + X.len() as u64;
    *drive.0.at_byte.lock().unwrap() = Some((all, Box::new(fails)));
    let mut r = pinned.open_read(&job.at("a")).await.unwrap();
    let mut v = vec![0; X.len()];
    r.read_exact(&mut v).await.unwrap();
    assert_eq!(v, X);
    let e = VfsError::from_io(r.read(&mut [0; 10]).await.unwrap_err());
    assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
    assert_eq!(e.path(), Some(&local(&job.file)));
    assert!(e.message().contains("no answer"), "{e}");
    assert!(ArchiveChanged::of(&e).is_none());
    drive.0.failing.store(false, Ordering::SeqCst);
    assert_eq!(r.read(&mut [0; 10]).await.unwrap(), 0, "now it is");
}

/// A look that is given up is waited for by nobody who reads the file again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_that_is_given_up_stops_nobody() {
    let job = Job::new(&KINDS[3], Place::OnDisk, &[("a", X)]);
    let drive = Drive::default();
    job.on(&drive);
    let pinned = job.pin().await;
    drive.0.silent.store(true, Ordering::SeqCst);
    {
        let at = job.at("a");
        let mut reading = std::pin::pin!(read(&pinned, &at));
        tokio::select! {
            biased;
            end = &mut reading => panic!("{end:?}"),
            () = std::future::ready(()) => {}
        }
    }
    drive.0.silent.store(false, Ordering::SeqCst);
    let at = job.at("a");
    let again = read(&pinned, &at);
    let again = tokio::time::timeout(std::time::Duration::from_secs(20), again);
    assert_eq!(again.await.expect("the old look is dropped").unwrap(), X);
    drop(pinned);
    assert_eq!(job.w.table.live(), []);
}

/// The drive does not answer the last look of an opening. That fails, and
/// does not leave a mount that no job may read.
#[tokio::test]
async fn an_opening_without_its_last_look_fails() {
    let mut last = 0;
    for fails in [false, true] {
        let job = Job::new(&KINDS[1], Place::OnDisk, &[("a", X)]);
        let drive = Drive::default();
        job.on(&drive);
        if fails {
            let state = Arc::downgrade(&drive.0);
            let hook: Hook = Box::new(move || {
                let state = state.upgrade().unwrap();
                state.failing.store(true, Ordering::SeqCst);
            });
            drive.0.at_look.lock().unwrap().push((last, hook));
        }
        let opened = job.w.table.mount(job.root.mount(), "tab").await;
        if fails {
            let e = opened.map(|_| ()).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
            assert!(e.message().contains("no answer"), "{e}");
            assert_eq!(job.w.table.live(), []);
            drive.0.failing.store(false, Ordering::SeqCst);
            let lease = job.w.table.mount(job.root.mount(), "tab").await.unwrap();
            job.vfs.pinned([lease]).await.unwrap();
        } else {
            opened.unwrap();
            last = drive.0.looks.load(Ordering::SeqCst) - 1;
        }
    }
}

/// The system still remembers the archive on a server as a panel opened it.
/// For a job the server is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_does_not_go_by_what_is_remembered_of_a_server() {
    let job = Job::new(&KINDS[1], Place::OnDisk, &[("a", X)]);
    let drive = Drive::default();
    job.on(&drive);
    let shown = job.w.table.mount(job.root.mount(), "tab").await.unwrap();
    let was = drive.stat(&local(&job.file), true).await.unwrap();
    rewrite(&job.file, &(KINDS[1].make)(&[("a", Y)]));
    *drive.0.remembered.lock().unwrap() = Some(was);
    assert!(job.w.table.refresh(&shown).await.unwrap(), "a panel does");
    let pinned = job.pin().await;
    assert_eq!(read(&pinned, &job.at("a")).await.unwrap(), Y);
}

#[tokio::test]
async fn a_lease_of_another_table_is_not_pinned() {
    let [here, there] = [1, 2].map(|_| Job::new(&KINDS[1], Place::OnDisk, &[("a", X)]));
    let lease = there
        .w
        .table
        .mount(there.root.mount(), "tab")
        .await
        .unwrap();
    let e = here.vfs.pinned([lease]).await.map(|_| ()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Fatal);
    assert!(e.message().contains("another mount table"), "{e}");
}

/// Six archives in one, which is replaced or rewritten at every moment there
/// is while they are pinned and read. A job may be refused, but what it gets
/// is all of one version.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_archives_in_one_are_of_one_version() {
    let zip = &KINDS[1];
    let version = |c: u8, copied: bool| {
        let inner = (zip.make)(&[("m", &[c; 20_000])]);
        let names: Vec<_> = (0..6).map(|i| format!("i{i}")).collect();
        let files: Vec<_> = names.iter().map(|n| (n.as_str(), &inner[..])).collect();
        match copied {
            true => compress(Comp::Gz, &tar(&files)),
            false => tar(&files),
        }
    };
    for (copied, in_place) in [(false, false), (false, true), (true, false), (true, true)] {
        let (old, new) = (version(b'1', copied), version(b'2', copied));
        // Which looks at the drive it happened before: all of them.
        let mut moment = 0;
        let mut seen = std::collections::BTreeSet::new();
        loop {
            let what = format!("copied {copied}, in place {in_place}, look {moment}");
            let job = Job::new(zip, Place::OnDisk, &[]);
            rewrite(&job.file, &old);
            let other = job.w.dir.path().join("other");
            std::fs::write(&other, &new).unwrap();
            let (file, new) = (job.file.clone(), new.clone());
            let hook: Hook = Box::new(move || match in_place {
                true => rewrite(&file, &new),
                false => std::fs::rename(&other, &file).unwrap(),
            });
            let drive = Drive::default();
            drive.0.at_look.lock().unwrap().push((moment, hook));
            job.on(&drive);
            let outer = nested("tar", local(&job.file));
            let inner = |i| nested("zip", outer.join(&format!("i{i}")).unwrap());
            let inner: Vec<_> = (0..6).map(inner).collect();
            let mounts = inner.iter().map(|p| p.mount());
            let options = MountOptions::default();
            let mut got = std::collections::BTreeSet::new();
            match job.vfs.pin(mounts, "job", options).await {
                Err(e) => {
                    let kind = e.kind();
                    let changed = ArchiveChanged::of(&e).is_some();
                    assert!(changed || kind == ErrorKind::Retryable, "{what}: {e}");
                    seen.insert("refused".to_owned());
                }
                Ok(pinned) => {
                    for root in &inner {
                        match read(&pinned, &root.join("m").unwrap()).await {
                            Ok(v) => {
                                assert_eq!(v.len(), 20_000, "{what}");
                                got.extend(v);
                            }
                            Err(e) => is_changed(&what, Err(e), &job.file),
                        }
                    }
                }
            }
            assert!(got.len() <= 1, "{what}: of two versions");
            seen.extend(got.iter().map(|c| char::from(*c).to_string()));
            assert_eq!(job.w.table.live(), [], "{what}");
            drive.until(|s| s.open.load(Ordering::SeqCst) == 0).await;
            if !drive.0.at_look.lock().unwrap().is_empty() {
                break;
            }
            moment += 1;
        }
        assert!(moment > 20, "{moment}");
        let all = ["1", "2", "refused"].map(String::from);
        assert!(all.iter().all(|s| seen.contains(s)), "{seen:?}");
    }
}

/// FAT keeps one time only. A rewrite that puts it back is not `Same`.
#[tokio::test]
async fn a_rewrite_on_fat_is_never_the_same() {
    let job = Job::new(&KINDS[1], Place::OnDisk, &[("a", X), ("b", Y)]);
    let drive = Drive::default();
    drive.0.fat.store(true, Ordering::SeqCst);
    job.on(&drive);
    let was = job.pin().await.pins()[0].container().unwrap();
    assert!(was.modified.is_some());
    assert_eq!(was.changed, was.modified);
    let bytes = (KINDS[1].make)(&[("a", Y), ("b", X)]);
    rewrite(&job.file, &bytes);
    let now = job.pin().await.pins()[0].container().unwrap();
    assert_eq!(was.compare(&now), ContainerMatch::Perhaps);
}

/// Unplugged and plugged in again, a FAT drive gives its files other numbers: the
/// job goes on out of the same archive all the same. Another drive never does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_number_is_no_new_archive_where_numbers_are_lent() {
    let job = Job::new(&KINDS[1], Place::OnDisk, &[("a", X)]);
    let drive = Drive::default();
    drive.0.fat.store(true, Ordering::SeqCst);
    job.on(&drive);
    let was = job.pin().await.pins()[0].container().unwrap();
    let vfs = duet_vfs::mount::Vfs::new(job.w.table.clone());
    let copy = |size| {
        let step = duet_ops::Step::CopyFile {
            source: job.at("a"),
            dest: local(&job.w.dir.path().join("copy")),
            size,
            conflict: None,
        };
        duet_ops::Plan::new(vec![step], Default::default()).with_containers([was.clone()])
    };
    let mut plan = copy(X.len() as u64);
    drive.0.renumbered.store(5, Ordering::SeqCst);
    let again = duet_ops::pin_archives(&vfs, &mut plan, MountOptions::default()).await;
    assert!(again.is_ok(), "{again:?}");
    assert_ne!(plan.containers.as_slice(), std::slice::from_ref(&was));
    // Each file is looked at then, as nothing else tells.
    let other = duet_ops::pin_archives(&vfs, &mut copy(1), MountOptions::default()).await;
    let is_another = |r| matches!(r, Err(duet_ops::ResumeError::Archive { gone: false, .. }));
    assert!(is_another(other));
    drive.0.fat.store(false, Ordering::SeqCst);
    let mut plan = copy(X.len() as u64);
    let other = duet_ops::pin_archives(&vfs, &mut plan, MountOptions::default()).await;
    assert!(is_another(other));
}

fn incompressible(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let words = std::iter::repeat_with(|| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.to_le_bytes()
    });
    words.take(len / 8).flatten().collect()
}
