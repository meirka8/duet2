// SPDX-License-Identifier: MIT
//! T-6.1.1: the mount table, leases, the index cache, the nesting cap,
//! spilling, and the router, with `MemFs` standing in for `sftp:` and a
//! toy archive format standing in for zip.
//!
//! The toy format ("toyzip") is one line per member, `path<TAB>hex(bytes)`.
//! Its provider seeks to the end before reading (as a zip reader goes to
//! the central directory first), so it cannot work on a forward-only
//! parent: that is what makes the spill path observable.

use std::collections::BTreeMap;
use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::Poll;

use async_trait::async_trait;
use duet_types::{
    Authority, Caps, ErrorKind, MountId, Result, Scheme, UnixPathBuf, VPath, VfsError,
};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{MountOptions, MountSource, Secret, SecretSource};
use duet_vfs::{
    CopyOutcome, FileSystem, ListOpts, MountLease, MountTable, MountTableConfig, RemoveKind,
    RenameFlags, TypedProvider, Vfs,
};
use futures_util::{FutureExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

// ------------------------------------------------------------ toy format

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// Builds a toy archive from `(member path, content)` pairs.
fn toy(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = String::new();
    for (p, c) in members {
        out.push_str(&format!("{p}\t{}\n", hex(c)));
    }
    out.into_bytes()
}

struct ToyProvider {
    scheme: &'static str,
    needs: Caps,
    parses: AtomicUsize,
    /// Makes `revalidate` reject cached indexes.
    distrust: AtomicBool,
}

impl ToyProvider {
    fn new(scheme: &'static str) -> Arc<Self> {
        Arc::new(ToyProvider {
            scheme,
            needs: Caps::RANDOM_READ | Caps::CHEAP_SEEK,
            parses: AtomicUsize::new(0),
            distrust: AtomicBool::new(false),
        })
    }

    fn streaming(scheme: &'static str) -> Arc<Self> {
        Arc::new(ToyProvider {
            scheme,
            needs: Caps::empty(),
            parses: AtomicUsize::new(0),
            distrust: AtomicBool::new(false),
        })
    }

    fn parses(&self) -> usize {
        self.parses.load(Ordering::SeqCst)
    }
}

type Members = BTreeMap<String, Vec<u8>>;

#[async_trait]
impl TypedProvider for ToyProvider {
    type Index = Members;

    fn scheme(&self) -> &'static str {
        self.scheme
    }

    fn required_parent_caps(&self) -> Caps {
        self.needs
    }

    async fn open_index(&self, src: &MountSource) -> Result<Arc<Members>> {
        self.parses.fetch_add(1, Ordering::SeqCst);
        let mut r = src.fs.open_read(&src.path).await?;
        if self.needs.contains(Caps::RANDOM_READ) {
            // Directory-at-the-end formats look at the end first.
            let end = r
                .seek(std::io::SeekFrom::End(0))
                .await
                .map_err(VfsError::from_io)?;
            assert_eq!(end, src.size);
            r.seek(std::io::SeekFrom::Start(0))
                .await
                .map_err(VfsError::from_io)?;
        }
        let mut text = String::new();
        r.read_to_string(&mut text)
            .await
            .map_err(VfsError::from_io)?;
        let mut members = BTreeMap::new();
        for line in text.lines() {
            let (p, h) = line
                .split_once('\t')
                .ok_or_else(|| VfsError::new(ErrorKind::Fatal, "toyzip: bad line"))?;
            members.insert(p.to_string(), unhex(h));
        }
        if let Some(pw) = members.get(".password") {
            // An "encrypted" toy archive: ask for the secret.
            let source = src
                .options
                .secrets
                .as_ref()
                .ok_or_else(|| VfsError::new(ErrorKind::NeedsPassword, "toyzip: encrypted"))?;
            let secret = source
                .secret(&src.id, 0)
                .await
                .ok_or_else(|| VfsError::new(ErrorKind::NeedsPassword, "toyzip: declined"))?;
            if secret.expose() != pw.as_slice() {
                return Err(Box::new(VfsError::new(ErrorKind::BadPassword, "toyzip")));
            }
        }
        Ok(Arc::new(members))
    }

    async fn revalidate(&self, _src: &MountSource, _index: &Arc<Members>) -> Result<bool> {
        Ok(!self.distrust.load(Ordering::SeqCst))
    }

    fn hidden_members(&self, _: &Members) -> u64 {
        0
    }

    fn index_bytes(&self, index: &Members) -> u64 {
        index.values().map(|c| c.len() as u64).sum()
    }

    fn index_confidential(&self, _: &Members) -> bool {
        false
    }

    fn instantiate(&self, _src: MountSource, members: Arc<Members>) -> Result<Arc<dyn FileSystem>> {
        let fs = MemFs::new();
        for (p, c) in members.iter() {
            fs.put(&format!("/{p}"), c);
        }
        Ok(Arc::new(fs))
    }
}

// ------------------------------------------------------------ fixture

struct World {
    table: MountTable,
    vfs: Vfs,
    remote: MemFs,
    zip: Arc<ToyProvider>,
    _cache: tempfile::TempDir,
}

fn sftp_root() -> MountId {
    MountId::Root {
        scheme: Scheme::new("sftp").unwrap(),
        authority: Some(Authority::host_only("host")),
    }
}

fn world_with(config: impl FnOnce(&mut MountTableConfig), remote: MemFs) -> World {
    let cache = tempfile::tempdir().unwrap();
    let mut cfg = MountTableConfig {
        spill_root: Some(cache.path().join("mounts")),
        ..MountTableConfig::default()
    };
    config(&mut cfg);
    let table = MountTable::new(cfg);
    table.register_root(sftp_root(), Arc::new(remote.clone()));
    let zip = ToyProvider::new("zip");
    table.register_provider(zip.clone()).unwrap();
    World {
        vfs: Vfs::new(table.clone()),
        table,
        remote,
        zip,
        _cache: cache,
    }
}

fn world() -> World {
    world_with(|_| {}, MemFs::new())
}

fn vp(s: &str) -> VPath {
    VPath::from_str(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

async fn read(fs: &dyn FileSystem, p: &VPath) -> Vec<u8> {
    let mut r = fs.open_read(p).await.unwrap();
    let mut out = Vec::new();
    r.read_to_end(&mut out).await.unwrap();
    out
}

fn expect_err<T>(r: Result<T>) -> Box<VfsError> {
    match r {
        Ok(_) => panic!("expected an error"),
        Err(e) => e,
    }
}

// ------------------------------------------------------------ resolution

#[tokio::test]
async fn zip_on_sftp_resolves_through_the_router() {
    let w = world();
    w.remote
        .put("/srv/a.zip", &toy(&[("docs/x.txt", b"hello")]));
    let p = vp("zip:sftp://host/srv/a.zip!/docs/x.txt");
    assert_eq!(p.to_string(), "zip:sftp://host/srv/a.zip!/docs/x.txt");
    assert_eq!(read(&w.vfs, &p).await, b"hello");

    let dir = vp("zip:sftp://host/srv/a.zip!/docs");
    let mut names = Vec::new();
    let mut s = w.vfs.read_dir(&dir, ListOpts::names_only());
    while let Some(chunk) = s.next().await {
        names.extend(chunk.unwrap().into_iter().map(|e| e.name));
    }
    assert_eq!(names, ["x.txt"]);
    drop(s);
    assert!(w.table.live().is_empty(), "call-scoped leases all released");
}

#[tokio::test]
async fn zip_in_zip_on_sftp_resolves_and_a_child_holds_its_parent() {
    let w = world();
    let inner = toy(&[("deep.txt", b"bottom")]);
    w.remote.put(
        "/srv/outer.zip",
        &toy(&[("inner.zip", &inner), ("top.txt", b"t")]),
    );
    let p = vp("zip:zip:sftp://host/srv/outer.zip!/inner.zip!/deep.txt");
    assert_eq!(p.mount().depth(), 2);

    let lease = w.table.mount(p.mount(), "tab").await.unwrap();
    assert_eq!(read(lease.fs().as_ref(), &p).await, b"bottom");
    let live = w.table.live();
    assert_eq!(live.len(), 2);
    assert_eq!(live[0].id, *p.mount().parent().unwrap().mount());
    assert_eq!(live[0].leases, 1);
    assert_eq!(live[0].holders, ["child"]);
    assert_eq!(live[1].id, *p.mount());
    assert_eq!(live[1].holders, ["tab"]);

    drop(lease);
    assert!(w.table.live().is_empty(), "the child released its parent");
    assert_eq!(w.table.cached_indexes(), 2);
}

#[tokio::test]
async fn local_root_and_nested_on_file_work_too() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("a.zip"), toy(&[("f", b"local")])).unwrap();
    let w = world();
    w.table
        .register_root(MountId::local(), Arc::new(duet_vfs::LocalFs));
    let zip =
        VPath::local(UnixPathBuf::from_os_lossy(tmp.path().join("a.zip").as_os_str()).unwrap());
    let member = VPath::new(
        MountId::Nested {
            scheme: Scheme::new("zip").unwrap(),
            parent: Arc::new(zip),
        },
        UnixPathBuf::new("/f").unwrap(),
    );
    assert_eq!(read(&w.vfs, &member).await, b"local");
}

// ------------------------------------------------------------ lifecycle

#[tokio::test]
async fn a_mount_is_torn_down_when_its_last_lease_goes() {
    let w = world();
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    let id = vp("zip:sftp://host/a.zip!/").mount().clone();

    let tab = w.table.mount(&id, "tab").await.unwrap();
    let job = tab.clone_as("job");
    let viewer = w.table.mount(&id, "viewer").await.unwrap();
    let live = w.table.live();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].leases, 3);
    let mut holders = live[0].holders.clone();
    holders.sort();
    assert_eq!(holders, ["job", "tab", "viewer"]);
    assert_eq!(w.zip.parses(), 1, "one parse for three users");

    drop(tab);
    drop(viewer);
    assert_eq!(w.table.live()[0].leases, 1);
    drop(job);
    assert!(w.table.live().is_empty());
}

#[tokio::test]
async fn reentering_an_unchanged_archive_reuses_the_cached_index() {
    let w = world();
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    let p = vp("zip:sftp://host/a.zip!/f");
    assert_eq!(read(&w.vfs, &p).await, b"1");
    assert_eq!(read(&w.vfs, &p).await, b"1");
    assert_eq!(w.zip.parses(), 1, "second entry served from the LRU");

    // Changing the container invalidates the cached index.
    w.remote.put("/a.zip", &toy(&[("f", b"22")]));
    assert_eq!(read(&w.vfs, &p).await, b"22");
    assert_eq!(w.zip.parses(), 2);
}

#[tokio::test]
async fn the_index_cache_is_bounded_and_evicts_the_oldest() {
    let w = world_with(|c| c.index_cache = 2, MemFs::new());
    for n in ["a", "b", "c"] {
        w.remote
            .put(&format!("/{n}.zip"), &toy(&[("f", n.as_bytes())]));
        let p = vp(&format!("zip:sftp://host/{n}.zip!/f"));
        assert_eq!(read(&w.vfs, &p).await, n.as_bytes());
    }
    assert_eq!(w.table.cached_indexes(), 2);
    assert_eq!(w.zip.parses(), 3);
    // `c` and `b` are cached; `a` was evicted.
    read(&w.vfs, &vp("zip:sftp://host/c.zip!/f")).await;
    read(&w.vfs, &vp("zip:sftp://host/b.zip!/f")).await;
    assert_eq!(w.zip.parses(), 3);
    read(&w.vfs, &vp("zip:sftp://host/a.zip!/f")).await;
    assert_eq!(w.zip.parses(), 4);
}

/// By the providers' estimates, not only by number: the toy format's is the
/// bytes of its members.
#[tokio::test]
async fn the_index_cache_is_bounded_by_size() {
    let w = world_with(|c| c.index_cache_bytes = 100, MemFs::new());
    let open = async |n: &str, size: usize| {
        w.remote
            .put(&format!("/{n}.zip"), &toy(&[("f", &vec![0; size])]));
        let p = vp(&format!("zip:sftp://host/{n}.zip!/f"));
        assert_eq!(read(&w.vfs, &p).await.len(), size);
        (w.table.cached_indexes(), w.table.cached_index_bytes())
    };
    assert_eq!(open("a", 40).await, (1, 40));
    assert_eq!(open("b", 60).await, (2, 100));
    // Too large on its own: not kept, and nothing made room for it.
    assert_eq!(open("large", 101).await, (2, 100));
    let reenter = async |n: &str| {
        let p = vp(&format!("zip:sftp://host/{n}.zip!/f"));
        read(&w.vfs, &p).await;
        w.zip.parses()
    };
    assert_eq!(reenter("large").await, 4);
    assert_eq!(reenter("a").await, 4, "small ones are still there");
    assert_eq!(reenter("b").await, 4);
    // The oldest goes for a newer one.
    assert_eq!(open("c", 30).await, (2, 90));
    assert_eq!(reenter("b").await, 5);
    assert_eq!(reenter("a").await, 6);
}

#[tokio::test]
async fn concurrent_opens_of_one_archive_share_one_mount() {
    let w = world();
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    let id = vp("zip:sftp://host/a.zip!/").mount().clone();
    let (a, b) = tokio::join!(w.table.mount(&id, "tab"), w.table.mount(&id, "job"));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(Arc::ptr_eq(a.fs(), b.fs()));
    assert_eq!(w.table.live().len(), 1);
    assert_eq!(w.table.live()[0].leases, 2);
    drop((a, b));
    assert!(w.table.live().is_empty());
}

#[tokio::test]
async fn open_handles_and_streams_keep_their_mount_open() {
    let w = world();
    let many: Vec<(String, Vec<u8>)> = (0..300)
        .map(|i| (format!("d/{i:03}"), vec![b'x']))
        .collect();
    let refs: Vec<(&str, &[u8])> = many
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_slice()))
        .collect();
    w.remote.put("/a.zip", &toy(&refs));

    let mut reader = w
        .vfs
        .open_read(&vp("zip:sftp://host/a.zip!/d/000"))
        .await
        .unwrap();
    assert_eq!(w.table.live().len(), 1, "reader holds the mount");
    let mut b = Vec::new();
    reader.read_to_end(&mut b).await.unwrap();
    drop(reader);
    assert!(w.table.live().is_empty());

    let mut stream = w
        .vfs
        .read_dir(&vp("zip:sftp://host/a.zip!/d"), ListOpts::names_only());
    let first = stream.next().await.unwrap().unwrap();
    assert!(!first.is_empty());
    assert_eq!(
        w.table.live().len(),
        1,
        "an unfinished listing holds the mount"
    );
    let mut total = first.len();
    while let Some(chunk) = stream.next().await {
        total += chunk.unwrap().len();
    }
    assert_eq!(total, 300);
    drop(stream);
    assert!(w.table.live().is_empty());
}

#[tokio::test]
async fn leak_report_names_the_holders_of_open_mounts() {
    let w = world();
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    assert_eq!(w.table.leak_report(), None);
    let lease = w
        .table
        .mount(vp("zip:sftp://host/a.zip!/").mount(), "viewer")
        .await
        .unwrap();
    if cfg!(debug_assertions) {
        let report = w.table.leak_report().expect("an open mount is reported");
        assert!(report.contains("zip:sftp://host/a.zip"), "{report}");
        assert!(report.contains("viewer"), "{report}");
    }
    drop(lease);
    assert_eq!(w.table.leak_report(), None);
}

/// The log gets it, and a name in an archive can be encrypted.
#[tokio::test]
async fn leak_report_names_nothing_inside_an_archive() {
    let w = world();
    let inner = toy(&[("f", b"1")]);
    w.remote.put("/a.zip", &toy(&[("okapi.zip", &inner)]));
    let deep = vp("zip:zip:sftp://host/a.zip!/okapi.zip!/");
    let _lease = w.table.mount(deep.mount(), "viewer").await.unwrap();
    if cfg!(debug_assertions) {
        let report = w.table.leak_report().expect("an open mount is reported");
        assert!(
            report.contains("inside sftp://host/a.zip (1 lease(s): viewer)"),
            "{report}"
        );
        assert!(!report.contains("okapi"), "{report}");
    }
}

#[test]
fn a_lease_dropped_on_the_ui_thread_defers_its_teardown_to_the_next_reap() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let w = world_with(|c| c.index_cache = 0, MemFs::new().with_caps(Caps::empty()));
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    let lease = rt
        .block_on(w.table.mount(vp("zip:sftp://host/a.zip!/").mount(), "tab"))
        .unwrap();
    assert!(w.table.live()[0].spilled);
    assert!(w.table.spill_bytes() > 0);
    // The lease's own reference counts too: a filesystem may hold the
    // copy open by itself, and whichever reference goes last closes it.
    let fs = Arc::downgrade(lease.fs());
    let held = fs.strong_count();

    std::thread::scope(|s| {
        s.spawn(move || {
            duet_vfs::local::mark_ui_thread();
            drop(lease);
        });
    });
    assert!(w.table.live().is_empty(), "torn down at once");
    assert!(
        w.table.spill_bytes() > 0,
        "closing the copy waits for a non-UI thread"
    );
    assert_eq!(fs.strong_count(), held, "nothing dropped on the UI thread");
    w.table.reap();
    assert_eq!(fs.strong_count(), 0);
    assert_eq!(w.table.spill_bytes(), 0);
}

/// The same for a lease on a retired mount, and for a lease on a root that
/// was replaced: each is what keeps its filesystem open.
#[test]
fn the_last_lease_on_a_retired_mount_or_replaced_root_closes_nothing_on_the_ui_thread() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let forward_only = || MemFs::new().with_caps(Caps::empty());
    let w = world_with(|_| {}, forward_only());
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    let id = vp("zip:sftp://host/a.zip!/").mount().clone();
    let root = w.table.try_lease(&sftp_root(), "tab").unwrap();
    let nested = rt.block_on(w.table.mount(&id, "tab")).unwrap();
    let copy = w.table.spill_bytes();
    assert!(copy > 0);
    assert!(w.table.retire(&id));
    let mount = Arc::downgrade(nested.fs());
    let mount_held = mount.strong_count();

    let on_ui = |lease: MountLease| {
        std::thread::scope(|s| {
            s.spawn(move || {
                duet_vfs::local::mark_ui_thread();
                drop(lease);
            });
        });
    };
    on_ui(nested);
    assert!(w.table.live().is_empty(), "torn down at once");
    assert_eq!(mount.strong_count(), mount_held);
    assert_eq!(w.table.spill_bytes(), copy);
    w.table.reap();
    assert_eq!(mount.strong_count(), 0);
    assert_eq!(w.table.spill_bytes(), 0);
    assert_eq!(w.table.cached_indexes(), 0);

    // Still registered: nothing to put off.
    let fs = Arc::downgrade(root.fs());
    on_ui(root.clone());
    assert_eq!(fs.strong_count(), 2, "the table's and `root`'s");
    w.table.register_root(sftp_root(), Arc::new(forward_only()));
    assert_eq!(fs.strong_count(), 1);
    on_ui(root);
    assert_eq!(fs.strong_count(), 1, "closed on the UI thread");
    w.table.reap();
    assert_eq!(fs.strong_count(), 0);
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

// ------------------------------------------------------------ limits & errors

#[tokio::test]
async fn nesting_deeper_than_max_nesting_is_a_clear_fatal_error() {
    let w = world_with(|c| c.max_nesting = 2, MemFs::new());
    let p = vp("zip:zip:zip:sftp://host/a.zip!/b.zip!/c.zip!/x");
    assert_eq!(p.mount().depth(), 3);
    let err = expect_err(w.vfs.stat(&p, false).await);
    assert_eq!(err.kind(), ErrorKind::Fatal);
    let msg = err.to_string();
    assert!(msg.contains("nested 3 levels deep"), "{msg}");
    assert!(msg.contains("vfs.max_nesting"), "{msg}");
    assert_eq!(w.zip.parses(), 0, "refused before anything was read");
}

#[tokio::test]
async fn default_max_nesting_is_five() {
    let w = world();
    assert_eq!(w.table.config().max_nesting, 5);
    let mut s = String::from("sftp://host/a.zip");
    for _ in 0..6 {
        s = format!("zip:{s}!/a.zip");
    }
    let err = expect_err(w.vfs.stat(&vp(&s), false).await);
    assert!(err.to_string().contains("nested 6 levels deep"), "{err}");
}

#[tokio::test]
async fn opening_a_directory_or_an_unknown_scheme_fails_cleanly() {
    let w = world();
    w.remote.put("/dir/f", b"x");
    let err = expect_err(w.vfs.stat(&vp("zip:sftp://host/dir!/"), false).await);
    assert_eq!(err.kind(), ErrorKind::Conflict);

    w.remote.put("/a.rar", b"x");
    let err = expect_err(w.vfs.stat(&vp("rar:sftp://host/a.rar!/"), false).await);
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert!(err.to_string().contains("'rar:'"), "{err}");

    let err = expect_err(w.vfs.stat(&vp("sftp://other/x"), false).await);
    assert_eq!(err.kind(), ErrorKind::Fatal);

    let err = expect_err(
        w.vfs
            .stat(&vp("zip:sftp://host/missing.zip!/"), false)
            .await,
    );
    assert_eq!(err.kind(), ErrorKind::NotFound);
    assert!(w.table.live().is_empty());
}

#[tokio::test]
async fn a_corrupt_container_leaves_nothing_open() {
    let w = world();
    w.remote.put("/bad.zip", b"no tab here\n");
    let err = expect_err(w.vfs.stat(&vp("zip:sftp://host/bad.zip!/"), false).await);
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert!(w.table.live().is_empty());
    assert_eq!(w.table.cached_indexes(), 0);
}

// ------------------------------------------------------------ spill

#[tokio::test]
async fn a_parent_without_random_read_is_spilled_locally() {
    let w = world_with(|_| {}, MemFs::new().with_caps(Caps::empty()));
    w.remote.put("/a.zip", &toy(&[("f", b"spilled")]));
    let p = vp("zip:sftp://host/a.zip!/f");

    let lease = w.table.mount(p.mount(), "tab").await.unwrap();
    assert!(w.table.live()[0].spilled);
    assert_eq!(read(lease.fs().as_ref(), &p).await, b"spilled");
    let root = w.table.spill_root().unwrap().to_path_buf();
    let size = w.table.spill_bytes();
    assert!(size > 0);
    // Its mode is checked where it is made (`spill.rs`).
    assert!(
        !walk(&root)
            .iter()
            .any(|p| p.extension().is_some_and(|e| e == "bin")),
        "the copy has no name, even while it is in use"
    );

    drop(lease);
    assert_eq!(
        w.table.spill_bytes(),
        size,
        "the cached index keeps its spill file"
    );
    // Re-entering reuses both.
    assert_eq!(read(&w.vfs, &p).await, b"spilled");
    assert_eq!(w.zip.parses(), 1);

    w.table.shutdown();
    assert_eq!(
        walk(&root).len(),
        0,
        "shutdown removes this instance's spill directory"
    );
}

#[tokio::test]
async fn without_random_read_and_without_spilling_the_provider_sees_the_failure() {
    let w = world_with(
        |c| c.spill_root = None,
        MemFs::new().with_caps(Caps::empty()),
    );
    w.remote.put("/a.zip", &toy(&[("f", b"x")]));
    let err = expect_err(w.vfs.stat(&vp("zip:sftp://host/a.zip!/f"), false).await);
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert!(err.to_string().contains("XDG_CACHE_HOME"), "{err}");
}

#[tokio::test]
async fn a_streaming_provider_is_not_spilled() {
    let w = world_with(|_| {}, MemFs::new().with_caps(Caps::empty()));
    let tar = ToyProvider::streaming("tar");
    w.table.register_provider(tar.clone()).unwrap();
    w.remote.put("/a.tar", &toy(&[("f", b"streamed")]));
    let p = vp("tar:sftp://host/a.tar!/f");
    let lease = w.table.mount(p.mount(), "tab").await.unwrap();
    assert!(!w.table.live()[0].spilled);
    assert_eq!(read(lease.fs().as_ref(), &p).await, b"streamed");
}

#[tokio::test]
async fn startup_sweep_through_the_table() {
    let w = world();
    let root = w.table.spill_root().unwrap().to_path_buf();
    let stale = root.join(format!("{}-4242-0", duet_vfs::mount::spill_host_tag()));
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("spill-0.bin"), b"old").unwrap();
    assert_eq!(w.table.sweep_stale_spills().unwrap(), 1);
    assert!(!stale.exists());
}

// ------------------------------------------------------------ router

#[tokio::test]
async fn router_caps_follow_the_backend_of_each_path() {
    let w = world();
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    assert_eq!(w.vfs.caps(), Caps::empty());
    assert_eq!(
        w.vfs.caps_for(&vp("sftp://host/a.zip")),
        MemFs::DEFAULT_CAPS
    );
    let inside = vp("zip:sftp://host/a.zip!/f");
    assert_eq!(
        w.vfs.caps_for(&inside),
        Caps::empty(),
        "closed mount claims nothing"
    );
    let lease = w.table.mount(inside.mount(), "tab").await.unwrap();
    assert_eq!(w.vfs.caps_for(&inside), MemFs::DEFAULT_CAPS);
    assert_eq!(w.vfs.read_locality(&inside), None);
    drop(lease);
}

#[tokio::test]
async fn router_refuses_cross_mount_rename_and_declines_cross_mount_copy() {
    let w = world();
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    w.remote.put("/g", b"g");
    let inside = vp("zip:sftp://host/a.zip!/f");
    let outside = vp("sftp://host/g2");
    let err = w
        .vfs
        .rename(&inside, &outside, RenameFlags::empty())
        .await
        .unwrap_err();
    assert_eq!(
        err.kind(),
        ErrorKind::CrossMount,
        "recognisable, like EXDEV"
    );
    let outcome = w
        .vfs
        .server_side_copy(&inside, &outside, &|_| false)
        .await
        .unwrap();
    assert_eq!(outcome, CopyOutcome::Unsupported);
    // Same-mount rename goes through.
    w.vfs
        .rename(&vp("sftp://host/g"), &outside, RenameFlags::empty())
        .await
        .unwrap();
    assert_eq!(w.remote.get("/g2").as_deref(), Some(&b"g"[..]));
}

#[tokio::test]
async fn router_writes_through_to_the_backend() {
    let w = world();
    w.remote.put("/dir/keep", b"");
    let p = vp("sftp://host/dir/new.txt");
    let mut h = w
        .vfs
        .open_write(&p, duet_vfs::WriteOpts::create_new())
        .await
        .unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut h, b"written")
        .await
        .unwrap();
    h.commit().await.unwrap();
    assert_eq!(
        w.remote.get("/dir/new.txt").as_deref(),
        Some(&b"written"[..])
    );
}

// ------------------------------------------------------------ review fixes

/// Conformance rule for every nested mount (moves to `duet_vfs::conformance`
/// with B4): `..` never climbs out of an archive, and one container file is
/// one mount however its path is spelled.
#[tokio::test]
async fn dotdot_cannot_escape_a_nested_mount_and_spellings_share_one_mount() {
    let w = world();
    w.remote.put("/srv/a.zip", &toy(&[("d/f", b"in")]));
    w.remote.put("/srv/secret", b"outside");

    let escape = vp("zip:sftp://host/srv/a.zip!/../secret");
    assert_eq!(
        expect_err(w.vfs.open_read(&escape).await).kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        expect_err(
            w.vfs
                .stat(&vp("zip:sftp://host/srv/a.zip!/d/../../x"), false)
                .await
        )
        .kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        read(&w.vfs, &vp("zip:sftp://host/srv/a.zip!/d/../d/f")).await,
        b"in"
    );

    let a = w
        .table
        .mount(vp("zip:sftp://host/srv/a.zip!/").mount(), "tab")
        .await
        .unwrap();
    let b = w
        .table
        .mount(vp("zip:sftp://host/srv/x/../a.zip!/").mount(), "tab")
        .await
        .unwrap();
    assert_eq!(a.id(), b.id());
    assert_eq!(w.table.live().len(), 1);
    assert_eq!(w.table.live()[0].leases, 2);
}

#[tokio::test]
async fn register_provider_validates_the_scheme_and_drops_its_cached_indexes() {
    let w = world();
    let err = w
        .table
        .register_provider(ToyProvider::new("7z"))
        .err()
        .expect("7z is not a URI scheme");
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert!(
        w.table
            .register_provider(ToyProvider::new("sevenz"))
            .is_ok()
    );

    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    read(&w.vfs, &vp("zip:sftp://host/a.zip!/f")).await;
    assert_eq!(w.table.cached_indexes(), 1);
    let replacement = ToyProvider::new("zip");
    let old = w.table.register_provider(replacement.clone()).unwrap();
    assert!(old.is_some());
    assert_eq!(w.table.cached_indexes(), 0, "a new provider parses afresh");
    read(&w.vfs, &vp("zip:sftp://host/a.zip!/f")).await;
    assert_eq!(replacement.parses(), 1);
}

#[tokio::test]
async fn a_cached_index_is_reused_only_for_the_same_file_and_a_fine_mtime() {
    let w = world();
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    let p = vp("zip:sftp://host/a.zip!/f");
    read(&w.vfs, &p).await;
    // Same size and content, but a new file (new inode): parse again.
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    read(&w.vfs, &p).await;
    assert_eq!(w.zip.parses(), 2);

    // A whole-second mtime cannot tell two writes in one second apart.
    w.vfs
        .set_meta(
            &vp("sftp://host/a.zip"),
            &duet_types::MetaPatch::default()
                .with_modified(duet_types::Timestamp::new(1_700_000_000, 0)),
        )
        .await
        .unwrap();
    read(&w.vfs, &p).await;
    read(&w.vfs, &p).await;
    assert_eq!(w.zip.parses(), 4, "no reuse with a coarse mtime");

    // A provider's anchor re-check can refuse an index the fingerprint allows.
    w.remote.put("/b.zip", &toy(&[("f", b"1")]));
    let q = vp("zip:sftp://host/b.zip!/f");
    read(&w.vfs, &q).await;
    w.zip.distrust.store(true, Ordering::SeqCst);
    read(&w.vfs, &q).await;
    assert_eq!(w.zip.parses(), 6);
}

#[tokio::test]
async fn a_missing_capability_a_spill_cannot_provide_is_a_clear_error() {
    let w = world();
    let picky = Arc::new(ToyProvider {
        scheme: "picky",
        needs: Caps::RANDOM_READ | Caps::WATCH,
        parses: AtomicUsize::new(0),
        distrust: AtomicBool::new(false),
    });
    w.table.register_provider(picky.clone()).unwrap();
    w.remote.put("/a.picky", &toy(&[("f", b"1")]));
    let err = expect_err(w.vfs.stat(&vp("picky:sftp://host/a.picky!/f"), false).await);
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert!(err.to_string().contains("WATCH"), "{err}");
    assert_eq!(picky.parses(), 0);
}

#[tokio::test]
async fn a_parent_without_cheap_seek_is_spilled_too() {
    let w = world_with(|_| {}, MemFs::new().with_caps(Caps::RANDOM_READ));
    w.remote.put("/a.zip", &toy(&[("f", b"x")]));
    let lease = w
        .table
        .mount(vp("zip:sftp://host/a.zip!/").mount(), "tab")
        .await
        .unwrap();
    assert!(w.table.live()[0].spilled);
    drop(lease);
}

#[tokio::test]
async fn spills_stay_within_the_budget_and_cached_copies_make_room() {
    let one = toy(&[("f", &[7u8; 100])]);
    let size = one.len() as u64;
    let w = world_with(
        |c| c.spill_budget = Some(size + size / 2),
        MemFs::new().with_caps(Caps::empty()),
    );
    w.remote.put("/a.zip", &one);
    w.remote.put("/b.zip", &one);
    let a = vp("zip:sftp://host/a.zip!/f");
    let b = vp("zip:sftp://host/b.zip!/f");

    let held = w.table.mount(a.mount(), "tab").await.unwrap();
    assert_eq!(w.table.spill_bytes(), size);
    let err = expect_err(w.table.mount(b.mount(), "tab").await);
    assert_eq!(err.kind(), ErrorKind::Space);
    assert!(err.to_string().contains("allowance"), "{err}");

    drop(held); // a's copy now belongs to its cached index only
    let held_b = w.table.mount(b.mount(), "tab").await.unwrap();
    assert_eq!(
        w.table.spill_bytes(),
        size,
        "a's cached copy was dropped for b"
    );
    drop(held_b);
    // a's index is still cached: re-entering re-spills without re-parsing.
    let before = w.zip.parses();
    assert_eq!(read(&w.vfs, &a).await, [7u8; 100]);
    assert_eq!(w.zip.parses(), before);
}

#[test]
fn mounting_on_the_ui_thread_is_refused() {
    let w = world();
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    let err = std::thread::scope(|s| {
        s.spawn(|| {
            duet_vfs::local::mark_ui_thread();
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            rt.block_on(w.table.mount(vp("zip:sftp://host/a.zip!/").mount(), "tab"))
                .unwrap_err()
        })
        .join()
        .unwrap()
    });
    assert_eq!(err.kind(), ErrorKind::Fatal);
    assert!(err.to_string().contains("UI thread"), "{err}");
}

struct Answer(Option<&'static [u8]>);

#[async_trait]
impl SecretSource for Answer {
    async fn secret(&self, _mount: &MountId, _attempt: u32) -> Option<Secret> {
        self.0.map(Secret::from_slice)
    }
}

#[tokio::test]
async fn encrypted_containers_ask_for_a_secret_through_mount_options() {
    let w = world();
    w.remote.put(
        "/e.zip",
        &toy(&[(".password", b"hunter2"), ("f", b"plain")]),
    );
    let id = vp("zip:sftp://host/e.zip!/").mount().clone();

    let err = expect_err(w.table.mount(&id, "tab").await);
    assert_eq!(err.kind(), ErrorKind::NeedsPassword);

    let with = |answer| MountOptions {
        secrets: Some(Arc::new(Answer(answer))),
        ..MountOptions::default()
    };
    let err = expect_err(w.table.mount_with(&id, "tab", with(Some(b"nope"))).await);
    assert_eq!(err.kind(), ErrorKind::BadPassword);
    let err = expect_err(w.table.mount_with(&id, "tab", with(None)).await);
    assert_eq!(err.kind(), ErrorKind::NeedsPassword);
    let lease = w
        .table
        .mount_with(&id, "tab", with(Some(b"hunter2")))
        .await
        .unwrap();
    assert_eq!(
        read(lease.fs().as_ref(), &vp("zip:sftp://host/e.zip!/f")).await,
        b"plain"
    );
    assert_eq!(
        format!("{:?}", Secret::from_slice(b"x")),
        "Secret(<redacted>)"
    );
}

#[tokio::test]
async fn a_cancelled_open_fails_retryably_and_leaves_nothing_behind() {
    let w = world_with(|_| {}, MemFs::new().with_caps(Caps::empty()));
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    let options = MountOptions::default();
    options.cancel.cancel();
    let err = expect_err(
        w.table
            .mount_with(vp("zip:sftp://host/a.zip!/").mount(), "tab", options)
            .await,
    );
    assert_eq!(err.kind(), ErrorKind::Retryable);
    assert!(w.table.live().is_empty());
    assert_eq!(w.table.spill_bytes(), 0);
    assert_eq!(w.zip.parses(), 0);
}

// ------------------------------------------------------------ retiring

#[tokio::test]
async fn a_retired_mount_and_its_replacement_coexist_and_each_goes_with_its_last_lease() {
    let w = world();
    w.remote.put("/a.zip", &toy(&[("f", b"old")]));
    let f = vp("zip:sftp://host/a.zip!/f");
    let id = f.mount().clone();
    let old = w.table.mount(&id, "tab").await.unwrap();
    assert!(w.table.is_current(&old).await.unwrap());

    w.remote.put("/a.zip", &toy(&[("f", b"new!")]));
    assert!(!w.table.is_current(&old).await.unwrap());
    // Until it is retired, everyone still gets the old one.
    assert_eq!(read(&w.vfs, &f).await, b"old");

    assert!(w.table.retire(&id));
    assert!(!w.table.retire(&id), "nothing of that id is live any more");
    assert!(w.table.try_lease(&id, "call").is_none());
    let new = w.table.mount(&id, "tab").await.unwrap();
    assert_eq!(read(old.fs().as_ref(), &f).await, b"old");
    assert_eq!(read(new.fs().as_ref(), &f).await, b"new!");
    assert_eq!(
        read(&w.vfs, &f).await,
        b"new!",
        "the router uses the new one"
    );
    assert!(w.table.is_current(&new).await.unwrap());
    assert!(!w.table.is_current(&old).await.unwrap());

    // A clone of an old lease is on the old mount, not on the new one.
    let old2 = old.clone_as("viewer");
    assert!(Arc::ptr_eq(old.fs(), old2.fs()));
    let live = w.table.live();
    assert_eq!(live.len(), 2);
    assert_eq!((live[0].retired, live[0].leases), (true, 2));
    assert_eq!((live[1].retired, live[1].leases), (false, 1));

    drop(old);
    assert_eq!(read(old2.fs().as_ref(), &f).await, b"old");
    drop(old2);
    let live = w.table.live();
    assert_eq!(live.len(), 1, "only the retired one went");
    assert!(!live[0].retired);
    assert_eq!(live[0].leases, 1);
    assert_eq!(w.table.cached_indexes(), 0, "a retired index is not cached");
    drop(new);
    assert!(w.table.live().is_empty());
    assert_eq!(w.table.cached_indexes(), 1);
    assert_eq!(w.zip.parses(), 2);
}

#[tokio::test]
async fn the_replacement_may_go_before_the_retired_mount() {
    let w = world();
    w.remote.put("/a.zip", &toy(&[("f", b"old")]));
    let f = vp("zip:sftp://host/a.zip!/f");
    let old = w.table.mount(f.mount(), "tab").await.unwrap();
    w.remote.put("/a.zip", &toy(&[("f", b"new!")]));
    w.table.retire(f.mount());
    let new = w.table.mount(f.mount(), "tab").await.unwrap();
    drop(new);
    assert_eq!(w.table.cached_indexes(), 1);
    drop(old);
    assert!(w.table.live().is_empty());
    // The cached index is still the new one's.
    assert_eq!(read(&w.vfs, &f).await, b"new!");
    assert_eq!(w.zip.parses(), 2);
}

#[tokio::test]
async fn retiring_a_container_retires_the_archives_inside_it() {
    let w = world();
    let outer = |text: &[u8]| toy(&[("inner.zip", &toy(&[("f", text)]))]);
    w.remote.put("/o.zip", &outer(b"old"));
    let f = vp("zip:zip:sftp://host/o.zip!/inner.zip!/f");
    let outer_id = f.mount().parent().unwrap().mount().clone();
    let old = w.table.mount(f.mount(), "tab").await.unwrap();
    assert!(w.table.is_current(&old).await.unwrap());

    w.remote.put("/o.zip", &outer(b"new!"));
    assert!(
        !w.table.is_current(&old).await.unwrap(),
        "the change is one level out"
    );
    assert!(w.table.retire(&outer_id));
    assert!(w.table.live().iter().all(|m| m.retired));

    let new = w.table.mount(f.mount(), "tab").await.unwrap();
    assert_eq!(read(new.fs().as_ref(), &f).await, b"new!");
    assert_eq!(read(old.fs().as_ref(), &f).await, b"old");
    assert_eq!(w.table.live().len(), 4);
    drop(old);
    let live = w.table.live();
    assert_eq!(live.len(), 2, "the old child released the old parent");
    assert!(live.iter().all(|m| !m.retired && m.leases == 1));
    drop(new);
    assert!(w.table.live().is_empty());
}

#[tokio::test]
async fn retiring_leaves_other_archives_alone() {
    let w = world();
    for n in ["a", "ab"] {
        w.remote.put(&format!("/{n}.zip"), &toy(&[("f", b"1")]));
    }
    let a = vp("zip:sftp://host/a.zip!/f");
    let ab = vp("zip:sftp://host/ab.zip!/f");
    read(&w.vfs, &a).await;
    let held = w.table.mount(ab.mount(), "tab").await.unwrap();
    // Not open, only cached: the cached index goes.
    assert!(!w.table.retire(a.mount()));
    assert_eq!(w.table.cached_indexes(), 0);
    assert!(!w.table.live()[0].retired);
    read(&w.vfs, &a).await;
    assert_eq!(w.zip.parses(), 3, "a was parsed again");
    drop(held);
}

/// Two tabs on one archive both notice the change; the second must not
/// throw away what the first reopened (or they would do so for ever).
#[tokio::test]
async fn refresh_retires_a_changed_archive_once() {
    let w = world();
    let outer = |text: &[u8]| toy(&[("inner.zip", &toy(&[("f", text)]))]);
    w.remote.put("/o.zip", &outer(b"old"));
    let f = vp("zip:zip:sftp://host/o.zip!/inner.zip!/f");
    let tab1 = w.table.mount(f.mount(), "tab").await.unwrap();
    let tab2 = tab1.clone();
    assert!(w.table.refresh(&tab1).await.unwrap());
    assert!(!w.table.live()[0].retired);

    w.remote.put("/o.zip", &outer(b"new!"));
    assert!(!w.table.refresh(&tab1).await.unwrap());
    let new1 = w.table.mount(f.mount(), "tab").await.unwrap();
    assert!(!w.table.refresh(&tab2).await.unwrap());
    let new2 = w.table.mount(f.mount(), "tab").await.unwrap();
    assert!(Arc::ptr_eq(new1.fs(), new2.fs()), "tab 2 joined tab 1's");
    assert!(w.table.refresh(&new1).await.unwrap());
    assert_eq!(read(new2.fs().as_ref(), &f).await, b"new!");

    // Deleted: an error, not "changed"; and the lease still reads.
    w.remote
        .remove(&vp("sftp://host/o.zip"), RemoveKind::File)
        .await
        .unwrap();
    for r in [
        w.table.refresh(&new1).await,
        w.table.is_current(&new1).await,
    ] {
        assert_eq!(expect_err(r).kind(), ErrorKind::NotFound);
    }
    assert_eq!(read(new1.fs().as_ref(), &f).await, b"new!");
}

#[tokio::test]
async fn a_root_lease_is_always_current() {
    let w = world();
    let root = w.table.mount(&sftp_root(), "tab").await.unwrap();
    assert!(w.table.is_current(&root).await.unwrap());
    assert!(!w.table.retire(&sftp_root()));
    assert!(w.table.try_lease(&sftp_root(), "call").is_some());
}

#[tokio::test]
async fn a_retired_mount_keeps_its_spill_copy_until_its_last_lease_goes() {
    let w = world_with(|_| {}, MemFs::new().with_caps(Caps::empty()));
    let (one, two) = (toy(&[("f", b"old")]), toy(&[("f", b"newer")]));
    w.remote.put("/a.zip", &one);
    let f = vp("zip:sftp://host/a.zip!/f");
    let old = w.table.mount(f.mount(), "tab").await.unwrap();
    w.remote.put("/a.zip", &two);
    w.table.retire(f.mount());
    let new = w.table.mount(f.mount(), "tab").await.unwrap();
    let (one, two) = (one.len() as u64, two.len() as u64);
    assert_eq!(w.table.spill_bytes(), one + two);
    drop(old);
    assert_eq!(w.table.spill_bytes(), two);
    assert_eq!(read(new.fs().as_ref(), &f).await, b"newer");
    drop(new);
}

/// Hands out readers only once told to, so an open can be held in the
/// middle of its parse.
struct Gated {
    inner: Arc<ToyProvider>,
    started: tokio::sync::Semaphore,
    go: tokio::sync::Semaphore,
    /// What the last mount was made from.
    source: std::sync::Mutex<Option<MountSource>>,
}

impl Gated {
    fn new() -> Arc<Gated> {
        Arc::new(Gated {
            inner: ToyProvider::new("zip"),
            started: tokio::sync::Semaphore::new(0),
            go: tokio::sync::Semaphore::new(0),
            source: std::sync::Mutex::new(None),
        })
    }
}

#[async_trait]
impl TypedProvider for Gated {
    type Index = Members;

    fn scheme(&self) -> &'static str {
        "zip"
    }

    async fn open_index(&self, src: &MountSource) -> Result<Arc<Members>> {
        let index = TypedProvider::open_index(self.inner.as_ref(), src).await?;
        self.started.add_permits(1);
        self.go.acquire().await.unwrap().forget();
        Ok(index)
    }

    fn hidden_members(&self, _: &Members) -> u64 {
        0
    }

    fn index_bytes(&self, index: &Members) -> u64 {
        index.values().map(|c| c.len() as u64).sum()
    }

    fn index_confidential(&self, _: &Members) -> bool {
        false
    }

    fn instantiate(&self, src: MountSource, members: Arc<Members>) -> Result<Arc<dyn FileSystem>> {
        assert!(src.options.progress.is_none(), "kept past the open");
        assert!(src.options.busy.is_none(), "kept past the open");
        assert!(!src.options.cancel.is_cancelled());
        *self.source.lock().unwrap() = Some(src.clone());
        TypedProvider::instantiate(self.inner.as_ref(), src, members)
    }
}

/// An open that had already read the old container when it was retired
/// must not become the live mount, nor serve those waiting behind it.
#[tokio::test]
async fn an_open_overtaken_by_retire_is_not_handed_to_anyone_else() {
    let w = world();
    let gated = Gated::new();
    w.table.register_provider(gated.clone()).unwrap();
    w.remote.put("/a.zip", &toy(&[("f", b"old")]));
    let f = vp("zip:sftp://host/a.zip!/f");
    let spawn = |holder: &'static str| {
        let (table, id) = (w.table.clone(), f.mount().clone());
        tokio::spawn(async move {
            let options = MountOptions {
                progress: Some(duet_vfs::mount::OpenProgress::new()),
                ..MountOptions::default()
            };
            table.mount_with(&id, holder, options).await.unwrap()
        })
    };
    let first = spawn("first");
    gated.started.acquire().await.unwrap().forget();
    // On this single-threaded runtime the waiter runs up to the gate here.
    let waiter = spawn("waiter");
    tokio::task::yield_now().await;

    w.remote.put("/a.zip", &toy(&[("f", b"new!")]));
    assert!(!w.table.retire(f.mount()), "not open yet");
    gated.go.add_permits(10);
    let (first, waiter) = (first.await.unwrap(), waiter.await.unwrap());
    let late = w.table.mount(f.mount(), "late").await.unwrap();
    assert_eq!(read(first.fs().as_ref(), &f).await, b"old");
    assert!(!w.table.is_current(&first).await.unwrap());
    assert_eq!(read(waiter.fs().as_ref(), &f).await, b"new!");
    assert!(Arc::ptr_eq(waiter.fs(), late.fs()));
    assert_eq!(gated.inner.parses(), 2);
    drop((first, waiter, late));
    assert!(w.table.live().is_empty());
}

/// A holder of an old lease refreshes while someone else's open is at
/// work on the container: it joins that open if what it read is still
/// there, and not if it changed meanwhile.
#[tokio::test]
async fn a_refresh_during_an_open_lets_nobody_join_a_stale_one() {
    for nested in [false, true] {
        for again in [false, true] {
            let what = format!("nested {nested}, changed again {again}");
            let w = world();
            let gated = Gated::new();
            gated.go.add_permits(1 + usize::from(nested));
            w.table.register_provider(gated.clone()).unwrap();
            let version = |text: &[u8]| {
                let bytes = toy(&[("f", text)]);
                if nested {
                    toy(&[("inner.zip", &bytes)])
                } else {
                    bytes
                }
            };
            let f = vp(if nested {
                "zip:zip:sftp://host/a.zip!/inner.zip!/f"
            } else {
                "zip:sftp://host/a.zip!/f"
            });
            w.remote.put("/a.zip", &version(b"1"));
            let old = w.table.mount(f.mount(), "old").await.unwrap();
            while let Ok(p) = gated.started.try_acquire() {
                p.forget();
            }
            let before = gated.inner.parses();

            w.remote.put("/a.zip", &version(b"2"));
            assert!(!w.table.refresh(&old).await.unwrap());
            let opener = {
                let (table, id) = (w.table.clone(), f.mount().clone());
                tokio::spawn(async move { table.mount(&id, "opener").await.unwrap() })
            };
            if nested {
                // The outer one is open; the inner one is being read.
                gated.started.acquire().await.unwrap().forget();
                gated.go.add_permits(1);
            }
            gated.started.acquire().await.unwrap().forget();
            if again {
                w.remote.put("/a.zip", &version(b"3"));
            }
            assert!(!w.table.refresh(&old).await.unwrap(), "{what}");
            gated.go.add_permits(10);
            let new = w.table.mount(f.mount(), "new").await.unwrap();
            let opener = opener.await.unwrap();
            assert_eq!(read(opener.fs().as_ref(), &f).await, b"2", "{what}");
            let want: &[u8] = if again { b"3" } else { b"2" };
            assert_eq!(read(new.fs().as_ref(), &f).await, want, "{what}");
            assert!(w.table.is_current(&new).await.unwrap(), "{what}");
            assert_eq!(Arc::ptr_eq(new.fs(), opener.fs()), !again, "{what}");
            let opens = (1 + usize::from(nested)) * (1 + usize::from(again));
            assert_eq!(gated.inner.parses() - before, opens, "{what}");
            drop((old, opener, new));
            assert!(w.table.live().is_empty(), "{what}");
        }
    }
}

/// An inner archive is being opened, and the outer one, opened on the way,
/// turns out stale before it is shared: what is opened from it is no more
/// shared than itself.
#[tokio::test]
async fn an_open_inside_one_found_stale_is_not_handed_to_anyone_else() {
    for depth in [1, 2] {
        for spilled in [false, true] {
            let what = format!("{depth} deep, spilled {spilled}");
            let mem = if spilled {
                MemFs::new().with_caps(Caps::empty())
            } else {
                MemFs::new()
            };
            let w = world_with(|_| {}, mem);
            let gated = Gated::new();
            gated.go.add_permits(1);
            w.table.register_provider(gated.clone()).unwrap();
            let version = |text: &[u8]| {
                (0..depth).fold(toy(&[("f", text)]), |b, _| toy(&[("inner.zip", &b)]))
            };
            let f = vp(&format!(
                "{}zip:sftp://host/o.zip!{}/f",
                "zip:".repeat(depth),
                "/inner.zip!".repeat(depth)
            ));
            let outer = vp("zip:sftp://host/o.zip!/f").mount().clone();
            w.remote.put("/o.zip", &version(b"1"));
            let old = w.table.mount(&outer, "old").await.unwrap();
            gated.started.acquire().await.unwrap().forget();

            w.remote.put("/o.zip", &version(b"2"));
            assert!(!w.table.refresh(&old).await.unwrap(), "{what}");
            let opener = {
                let (table, id) = (w.table.clone(), f.mount().clone());
                tokio::spawn(async move { table.mount(&id, "opener").await.unwrap() })
            };
            // The outer one is being read.
            gated.started.acquire().await.unwrap().forget();
            w.remote.put("/o.zip", &version(b"3"));
            assert!(!w.table.refresh(&old).await.unwrap(), "{what}");
            gated.go.add_permits(20);
            let opener = opener.await.unwrap();
            assert_eq!(read(opener.fs().as_ref(), &f).await, b"2", "{what}");

            let next = w.table.mount(f.mount(), "next").await.unwrap();
            assert_eq!(read(next.fs().as_ref(), &f).await, b"3", "{what}");
            assert!(!w.table.refresh(&opener).await.unwrap(), "{what}");
            let new = w.table.mount(f.mount(), "new").await.unwrap();
            assert_eq!(read(new.fs().as_ref(), &f).await, b"3", "{what}");
            assert!(w.table.refresh(&new).await.unwrap(), "{what}");
            drop((old, opener, next, new));
            assert!(w.table.live().is_empty(), "{what}");
        }
    }
}

/// An outer archive that was copied still reads although it changed, so
/// entering an archive inside it neither looks at it nor retires it: the
/// tab that lists it finds in the inner one what it lists.
#[tokio::test]
async fn an_inner_archive_opens_from_the_copy_of_an_outer_one_that_changed() {
    let w = world_with(|_| {}, MemFs::new().with_caps(Caps::empty()));
    let outer = |text: &[u8]| toy(&[("inner.zip", &toy(&[("f", text)]))]);
    w.remote.put("/o.zip", &outer(b"old"));
    let f = vp("zip:zip:sftp://host/o.zip!/inner.zip!/f");
    let outer_id = f.mount().parent().unwrap().mount().clone();
    let tab = w.table.mount(&outer_id, "tab").await.unwrap();
    w.remote.put("/o.zip", &outer(b"new!"));
    assert_eq!(read(&w.vfs, &f).await, b"old");
    assert!(!w.table.live()[0].retired);
    // Until someone asks for the present version.
    assert!(!w.table.refresh(&tab).await.unwrap());
    assert_eq!(read(&w.vfs, &f).await, b"new!");
}

/// The opener's cancel token goes with the open: cancelled later, it does
/// nothing to a mount that others share by then.
#[tokio::test]
async fn a_late_cancel_does_not_reach_the_open_mount() {
    let w = world();
    let gated = Gated::new();
    gated.go.add_permits(1);
    w.table.register_provider(gated.clone()).unwrap();
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    let id = vp("zip:sftp://host/a.zip!/").mount().clone();
    let options = MountOptions::default();
    let token = options.cancel.clone();
    let first = w.table.mount_with(&id, "tab", options).await.unwrap();
    let second = w.table.mount(&id, "tab").await.unwrap();
    token.cancel();
    let src = gated.source.lock().unwrap().take().unwrap();
    assert!(src.options.cancel.check().is_ok(), "the token was kept");
    assert!(Arc::ptr_eq(first.fs(), second.fs()));
}

/// An unmount has to see, and be able to wait for, opens and checks that
/// have no lease yet.
#[tokio::test]
async fn opens_and_checks_in_progress_are_counted_and_can_be_waited_for() {
    let w = world();
    let gated = Gated::new();
    w.table.register_provider(gated.clone()).unwrap();
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    let id = vp("zip:sftp://host/a.zip!/").mount().clone();
    let other = vp("zip:sftp://host/b.zip!/").mount().clone();
    let spawn = || {
        let (table, id) = (w.table.clone(), id.clone());
        tokio::spawn(async move { table.mount(&id, "tab").await })
    };
    assert_eq!(w.table.busy(), []);
    w.table.idle(|_| true).await;

    let (first, second) = (spawn(), spawn());
    gated.started.acquire().await.unwrap().forget();
    tokio::task::yield_now().await;
    let busy = w.table.busy();
    assert_eq!(busy.len(), 1);
    assert_eq!((&busy[0].id, busy[0].opens, busy[0].checks), (&id, 2, 0));
    assert!(w.table.live().is_empty());
    w.table.idle(|m| *m == other).await;
    assert!(w.table.idle(|m| *m == id).now_or_never().is_none());

    // One caller gives up; the other's open goes on.
    let waiting = {
        let (table, id) = (w.table.clone(), id.clone());
        tokio::spawn(async move {
            table.idle(|m| *m == id).await;
            table.live().len()
        })
    };
    second.abort();
    assert!(second.await.unwrap_err().is_cancelled());
    assert_eq!(w.table.busy()[0].opens, 1);
    assert!(!waiting.is_finished());
    gated.go.add_permits(1);
    assert_eq!(waiting.await.unwrap(), 1, "live before it stops being busy");
    let lease = first.await.unwrap().unwrap();
    assert_eq!(w.table.busy(), []);

    // A check, looked at from inside its `stat` of the container.
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (table, log) = (w.table.clone(), seen.clone());
    let fs = MemFs::new().with_ctime(move |_| {
        log.lock().unwrap().push(table.busy());
        duet_types::Timestamp { secs: 1, nanos: 1 }
    });
    fs.put("/h.zip", &toy(&[("f", b"1")]));
    w.table.register_root(sftp_root(), Arc::new(fs));
    gated.go.add_permits(1);
    let id = vp("zip:sftp://host/h.zip!/").mount().clone();
    let slow = w.table.mount(&id, "tab").await.unwrap();
    seen.lock().unwrap().clear();
    assert!(w.table.refresh(&slow).await.unwrap());
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].len(), 1);
    let check = &seen[0][0];
    assert_eq!((&check.id, check.opens, check.checks), (&id, 0, 1));
    assert_eq!(w.table.busy(), []);
    drop((lease, slow));
}

/// Parses on the blocking pool, stopping in the middle until told.
struct Pooled {
    started: std::sync::mpsc::Sender<()>,
    go: Arc<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
}

#[async_trait]
impl TypedProvider for Pooled {
    type Index = Members;

    fn scheme(&self) -> &'static str {
        "zip"
    }

    async fn open_index(&self, src: &MountSource) -> Result<Arc<Members>> {
        let (started, go) = (self.started.clone(), self.go.clone());
        duet_vfs::mount::BlockingSource::run(src, move |_| {
            started.send(()).unwrap();
            go.lock().unwrap().recv().unwrap();
            Ok(Arc::new(Members::new()))
        })
        .await
    }

    fn hidden_members(&self, _: &Members) -> u64 {
        0
    }

    fn index_bytes(&self, _: &Members) -> u64 {
        0
    }

    fn index_confidential(&self, _: &Members) -> bool {
        false
    }

    fn instantiate(&self, _: MountSource, _: Arc<Members>) -> Result<Arc<dyn FileSystem>> {
        Ok(Arc::new(MemFs::new()))
    }
}

/// An open whose caller has gone still has the container open while its
/// parse runs on, and an unmount would fail.
#[tokio::test]
async fn an_abandoned_open_counts_until_its_parse_lets_go_of_the_file() {
    let w = world();
    let (started, has_started) = std::sync::mpsc::channel();
    let (go, gone) = std::sync::mpsc::channel();
    let go_on = Arc::new(std::sync::Mutex::new(gone));
    let pooled = Pooled { started, go: go_on };
    w.table.register_provider(Arc::new(pooled)).unwrap();
    w.remote.put("/a.zip", b"");
    let id = vp("zip:sftp://host/a.zip!/").mount().clone();
    {
        let mut open = std::pin::pin!(w.table.mount(&id, "tab"));
        assert!(open.as_mut().now_or_never().is_none());
        has_started.recv().unwrap();
    }
    assert_eq!(w.table.busy().len(), 1);
    assert_eq!(w.table.busy()[0].opens, 1);
    go.send(()).unwrap();
    w.table.idle(|_| true).await;
    assert_eq!(w.table.busy(), []);
    assert!(w.table.live().is_empty());
}

/// Runs its function when dropped.
struct OnDrop<F: Fn()>(F);

impl<F: Fn()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)()
    }
}

/// Closing a connection can take long, or come back to the table.
#[tokio::test]
async fn a_replaced_root_is_dropped_outside_the_lock() {
    let w = world();
    let (tx, rx) = std::sync::mpsc::channel();
    let table = w.table.clone();
    let id = sftp_root();
    let probe = OnDrop(move || {
        let (table, (done, answer)) = (table.clone(), std::sync::mpsc::channel());
        std::thread::spawn(move || {
            table.live();
            let _ = done.send(());
        });
        let answered = answer.recv_timeout(std::time::Duration::from_secs(5));
        let _ = tx.send(answered.is_ok());
    });
    let fs = MemFs::new().with_ctime(move |_| {
        let _owned = &probe;
        duet_types::Timestamp { secs: 1, nanos: 1 }
    });
    w.table.register_root(id.clone(), Arc::new(fs));
    w.table.register_root(id, Arc::new(MemFs::new()));
    assert!(rx.recv().unwrap(), "the table was locked");
}

/// Gives other tasks a turn in the middle of its parse, twice: after it
/// read the container, so what it returns may be out of date by then.
struct Yielding(Arc<ToyProvider>);

#[async_trait]
impl TypedProvider for Yielding {
    type Index = Members;

    fn scheme(&self) -> &'static str {
        "zip"
    }

    async fn open_index(&self, src: &MountSource) -> Result<Arc<Members>> {
        tokio::task::yield_now().await;
        let index = TypedProvider::open_index(self.0.as_ref(), src).await?;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        Ok(index)
    }

    fn hidden_members(&self, _: &Members) -> u64 {
        0
    }

    fn index_bytes(&self, index: &Members) -> u64 {
        index.values().map(|c| c.len() as u64).sum()
    }

    fn index_confidential(&self, _: &Members) -> bool {
        false
    }

    fn instantiate(&self, src: MountSource, members: Arc<Members>) -> Result<Arc<dyn FileSystem>> {
        TypedProvider::instantiate(self.0.as_ref(), src, members)
    }
}

/// Polls `f` at most `polls` times, then drops it where it stands.
async fn poll_at_most<T>(polls: usize, f: impl Future<Output = T>) -> Option<T> {
    let mut f = std::pin::pin!(f);
    let mut left = polls;
    std::future::poll_fn(|cx| {
        if left == 0 {
            return Poll::Ready(None);
        }
        left -= 1;
        f.as_mut().poll(cx).map(Some)
    })
    .await
}

/// Retires, refreshes, opens and abandoned opens of an archive and of one
/// inside it, all at once, while the container is rewritten. Whatever the
/// interleaving: once a version is stored and the mount retired, no open
/// started afterwards shows an older one; a lease never changes what it
/// shows; and nothing is left when the leases are gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retire_refresh_and_abandoned_opens_race_without_a_stale_or_leaked_mount() {
    const TASKS: u64 = 8;
    const ROUNDS: u64 = 6_000;
    // Spilled, so a leaked mount also shows as spill bytes.
    let w = Arc::new(world_with(|_| {}, MemFs::new().with_caps(Caps::empty())));
    w.table
        .register_provider(Arc::new(Yielding(w.zip.clone())))
        .unwrap();
    let version = |n: u64| {
        // All of one size: a spill copy fails if the file grew meanwhile.
        let n = format!("{n:06}");
        toy(&[
            ("inner.zip", &toy(&[("f", n.as_bytes())])),
            ("f", n.as_bytes()),
        ])
    };
    w.remote.put("/o.zip", &version(0));
    let outer = vp("zip:sftp://host/o.zip!/f");
    let inner = vp("zip:zip:sftp://host/o.zip!/inner.zip!/f");
    // The newest version stored *and* retired, and the lock writers take.
    let settled = Arc::new(AtomicUsize::new(0));
    let writer = Arc::new(tokio::sync::Mutex::new(0u64));
    // How many versions somebody began to store, and how many are stored.
    let puts = Arc::new([const { AtomicUsize::new(0) }; 2]);

    let shown = async |lease: &MountLease, p: &VPath| -> usize {
        let text = read(lease.fs().as_ref(), p).await;
        std::str::from_utf8(&text).unwrap().parse().unwrap()
    };
    let mut tasks = Vec::new();
    for t in 0..TASKS {
        let (w, outer, inner) = (w.clone(), outer.clone(), inner.clone());
        let (settled, writer, puts) = (settled.clone(), writer.clone(), puts.clone());
        tasks.push(tokio::spawn(async move {
            let mut rng = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(t + 1) | 1;
            let mut held: Option<(VPath, MountLease, usize)> = None;
            for _ in 0..ROUNDS {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let p = if rng & 0x100 == 0 { &outer } else { &inner };
                match rng % 8 {
                    0 => {
                        let mut n = writer.lock().await;
                        *n += 1;
                        puts[0].fetch_add(1, Ordering::SeqCst);
                        w.remote.put("/o.zip", &version(*n));
                        puts[1].fetch_add(1, Ordering::SeqCst);
                        w.table.retire(outer.mount());
                        settled.store(*n as usize, Ordering::SeqCst);
                    }
                    1 => {
                        w.table.retire(p.mount());
                    }
                    2 | 3 => {
                        let open = w.table.mount(p.mount(), "abandoned");
                        drop(poll_at_most(1 + (rng >> 16) as usize % 6, open).await);
                    }
                    4 => {
                        if let Some((_, lease, _)) = &held {
                            w.table.refresh(lease).await.unwrap();
                        }
                    }
                    5 => held = None,
                    _ => {
                        let at_least = settled.load(Ordering::SeqCst);
                        // Written while it was copied: once more.
                        let lease = loop {
                            let stored = puts[1].load(Ordering::SeqCst);
                            match w.table.mount(p.mount(), "tab").await {
                                Ok(lease) => break lease,
                                Err(e) => {
                                    assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
                                    let begun = puts[0].load(Ordering::SeqCst);
                                    assert!(begun > stored, "nobody wrote: {e}");
                                }
                            }
                        };
                        let got = shown(&lease, p).await;
                        assert!(got >= at_least, "version {got} after {at_least} settled");
                        held = Some((p.clone(), lease, got));
                    }
                }
                if let Some((p, lease, got)) = &held {
                    assert_eq!(shown(lease, p).await, *got, "a lease changed its view");
                }
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(w.table.live(), [], "every lease is gone");
    let last = *writer.lock().await as usize;
    assert!(last > 100, "the writers ran");
    for p in [&outer, &inner] {
        let lease = w.table.mount(p.mount(), "tab").await.unwrap();
        assert!(w.table.is_current(&lease).await.unwrap());
        assert_eq!(shown(&lease, p).await, last);
    }
    w.table.retire(outer.mount());
    assert_eq!(w.table.live(), []);
    assert_eq!(w.table.cached_indexes(), 0);
    w.table.reap();
    assert_eq!(w.table.spill_bytes(), 0);
}

/// Replaces the container while it is parsed.
struct Overtaken(Arc<ToyProvider>, MemFs);

#[async_trait]
impl TypedProvider for Overtaken {
    type Index = Members;

    fn scheme(&self) -> &'static str {
        "zip"
    }

    async fn open_index(&self, src: &MountSource) -> Result<Arc<Members>> {
        let index = TypedProvider::open_index(self.0.as_ref(), src).await?;
        self.1.put("/a.zip", &toy(&[("f", b"something longer")]));
        Ok(index)
    }

    fn hidden_members(&self, _: &Members) -> u64 {
        0
    }

    fn index_bytes(&self, _: &Members) -> u64 {
        0
    }

    fn index_confidential(&self, _: &Members) -> bool {
        false
    }

    fn instantiate(&self, src: MountSource, members: Arc<Members>) -> Result<Arc<dyn FileSystem>> {
        TypedProvider::instantiate(self.0.as_ref(), src, members)
    }
}

/// An archive that did not hold still while it was opened: a copy of it is
/// not used. One read in place can be looked at (its members fail to open if
/// they changed), but its stamp has no ctime, so that it is never the `Same`
/// later, its index is not kept, and no job reads from it.
#[tokio::test]
async fn a_container_changed_while_it_was_opened_is_vouched_for_by_nobody() {
    use duet_types::{ContainerMatch, Timestamp};
    type Ctime = fn(u64) -> Timestamp;
    // Which looks find another one. The first two are before the copy, three
    // in the open for it, and one after it; without a copy the third is
    // after the parse.
    let still: Ctime = |_| Timestamp::new(5, 0);
    let other_opened: Ctime = |n| Timestamp::new(5, u32::from((2..=4).contains(&n)));
    let while_copied: Ctime = |n| Timestamp::new(5, u32::from(n == 5));
    let while_parsed: Ctime = |n| Timestamp::new(5, u32::from(n == 2));
    let (copied, in_place) = (Caps::empty(), MemFs::DEFAULT_CAPS);
    for (what, caps, ctime, overtaken) in [
        ("at rest", copied, still, false),
        ("at rest, in place", in_place, still, false),
        // The copy stays what it is.
        ("replaced after it was copied", copied, still, true),
        ("replaced while it was parsed", in_place, still, true),
        ("written while it was parsed", in_place, while_parsed, false),
        (
            "written while it was parsed, shown",
            in_place,
            while_parsed,
            false,
        ),
        (
            "parsed, asked for again, shown",
            in_place,
            while_parsed,
            false,
        ),
        ("another file copied", copied, other_opened, false),
        ("written while it was copied", copied, while_copied, false),
    ] {
        let remote = MemFs::new().with_caps(caps).with_ctime(ctime);
        let w = world_with(|_| {}, remote);
        w.remote.put("/a.zip", &toy(&[("f", b"one")]));
        if overtaken {
            let p = Overtaken(w.zip.clone(), w.remote.clone());
            w.table.register_provider(Arc::new(p)).unwrap();
        }
        let id = vp("zip:sftp://host/a.zip!/f");
        let opened = w.table.mount(id.mount(), "job").await;
        if what.contains("copied") && !overtaken {
            let e = opened.map(|_| ()).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Retryable, "{what}");
            assert!(e.message().contains("open it again"), "{what}: {e}");
            assert_eq!(w.table.live(), [], "{what}");
            w.table.mount(id.mount(), "tab").await.unwrap();
            continue;
        }
        let lease = opened.unwrap();
        let stamp = lease.container().unwrap();
        let settled = !what.contains("parsed");
        let (changed, found) = match settled {
            true => (Some(Timestamp::new(5, 0)), ContainerMatch::Same),
            false => (None, ContainerMatch::Perhaps),
        };
        assert_eq!(stamp.changed, changed, "{what}");
        assert_eq!(stamp.compare(&stamp), found, "{what}");
        assert_eq!(read(lease.fs().as_ref(), &id).await, b"one", "{what}");
        let vfs = Vfs::new(w.table.clone());
        let shown = what.ends_with("shown").then(|| lease.clone());
        let pinned = vfs.pinned([lease]).await;
        if settled {
            drop(pinned.unwrap());
        } else {
            let e = pinned.map(|_| ()).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Fatal, "{what}");
            assert!(e.message().contains("kept changing"), "{what}: {e}");
        }
        if let Some(shown) = shown {
            // The file is as it was found, but this mount is not to be had.
            // Only who asks for it has it read again.
            assert!(w.table.is_current(&shown).await.unwrap());
            assert!(w.table.refresh(&shown).await.unwrap());
            if what.contains("asked") {
                assert!(!w.table.refresh_asked(&shown).await.unwrap());
                let anew = w.table.mount(id.mount(), "tab").await.unwrap();
                assert!(w.table.refresh_asked(&anew).await.unwrap());
                vfs.pinned([anew]).await.unwrap();
                // One that shows the retired mount does not disturb it.
                assert!(!w.table.refresh_asked(&shown).await.unwrap());
                continue;
            }
            let options = MountOptions::default();
            let pinned = vfs.pin([id.mount()], "job", options).await.unwrap();
            assert!(pinned.pins()[0].container().unwrap().changed.is_some());
            continue;
        }
        assert_eq!(w.table.cached_indexes(), usize::from(settled), "{what}");
    }
}

// ------------------------------------------------------------ path display

mod display {
    use proptest::prelude::*;

    use super::*;

    fn segment() -> impl Strategy<Value = String> {
        proptest::string::string_regex(r"[^/\x00]{1,8}")
            .unwrap()
            .prop_filter("not '.'", |s| s != ".")
    }

    fn inner() -> impl Strategy<Value = UnixPathBuf> {
        proptest::collection::vec(segment(), 0..3).prop_map(|segs| {
            segs.iter()
                .fold(UnixPathBuf::root(), |acc, s| acc.join(s).unwrap())
        })
    }

    fn root() -> impl Strategy<Value = MountId> {
        prop_oneof![
            Just(MountId::local()),
            Just(sftp_root()),
            Just(MountId::Root {
                scheme: Scheme::new("sftp").unwrap(),
                authority: Some(Authority {
                    user: Some("b@b".into()),
                    host: "h:st".into(),
                    port: Some(2222),
                }),
            }),
        ]
    }

    /// Archive schemes. Not `7z`: a scheme must start with a letter
    /// (RFC 3986), so the 7z provider needs another name (B8).
    fn scheme() -> impl Strategy<Value = Scheme> {
        prop_oneof![Just("zip"), Just("tar"), Just("sevenz"), Just("iso")]
            .prop_map(|s| Scheme::new(s).unwrap())
    }

    /// A chain of nested mounts: `levels` containers, each a file inside
    /// the previous one, on a `file:` or `sftp:` root.
    fn nested() -> impl Strategy<Value = (VPath, usize)> {
        (
            root(),
            proptest::collection::vec((scheme(), inner()), 0..6),
            inner(),
        )
            .prop_map(|(root, levels, last)| {
                let depth = levels.len();
                let mut mount = root;
                for (scheme, container) in levels {
                    let container = if container.is_root() {
                        container.join("c").unwrap()
                    } else {
                        container
                    };
                    mount = MountId::Nested {
                        scheme,
                        parent: Arc::new(VPath::new(mount, container)),
                    };
                }
                (VPath::new(mount, last), depth)
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]

        #[test]
        fn nested_paths_round_trip_and_keep_their_chain((v, depth) in nested()) {
            let shown = v.to_string();
            let parsed = VPath::from_str(&shown).unwrap();
            prop_assert_eq!(&parsed, &v);
            prop_assert_eq!(parsed.mount().depth(), depth);
            prop_assert_eq!(parsed.mount().root(), v.mount().root());
            prop_assert_eq!(parsed.to_string(), shown);
        }

        #[test]
        fn parsing_arbitrary_text_never_panics(s in ".{0,64}") {
            let _ = VPath::from_str(&s);
        }
    }

    #[test]
    fn zip_in_file_in_sftp_looks_as_documented() {
        let v = vp("zip:sftp://host/srv/a.zip!/docs/x.txt");
        assert_eq!(v.mount().depth(), 1);
        let file = vp("file:///home/u/x.zip");
        let in_file = VPath::new(
            MountId::Nested {
                scheme: Scheme::new("zip").unwrap(),
                parent: Arc::new(file),
            },
            UnixPathBuf::new("/a/b").unwrap(),
        );
        assert_eq!(in_file.to_string(), "zip:file:///home/u/x.zip!/a/b");
        let two = vp("tar:zip:sftp://bob@host:22/a.zip!/b.tar!/");
        assert_eq!(two.mount().depth(), 2);
        assert_eq!(two.to_string(), "tar:zip:sftp://bob@host:22/a.zip!/b.tar!/");
    }
}

/// The router's confined view hands each call to the serving backend's own
/// confined view: a folder swapped for a symlink below a root is refused
/// through the router as it is through `LocalFs`, and a backend without
/// one (the MemFs remote) is used as it is.
#[tokio::test]
async fn the_routers_confined_view_refuses_a_swapped_folder_below_a_local_root() {
    let w = world();
    w.table
        .register_root(MountId::local(), Arc::new(duet_vfs::LocalFs));
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("x"), b"keep").unwrap();
    std::fs::create_dir(root.path().join("sub")).unwrap();
    std::fs::write(root.path().join("sub/x"), b"inside").unwrap();
    let local = |p: &std::path::Path| VPath::local(UnixPathBuf::new(p.to_str().unwrap()).unwrap());
    let roots = [local(root.path()).into(), vp("sftp://host/srv").into()];
    let confined = w
        .vfs
        .confined(&roots)
        .expect("the router has a confined view");

    // Swap `sub` for a symlink to the outside folder, after "listing".
    std::fs::rename(root.path().join("sub"), root.path().join("sub.old")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("sub")).unwrap();
    let err = confined
        .remove(&local(&root.path().join("sub/x")), RemoveKind::File)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Fatal, "{err}");
    assert_eq!(std::fs::read(outside.path().join("x")).unwrap(), b"keep");
    // Unconfined, the same call follows the link (what the guard is for).
    w.vfs
        .remove(&local(&root.path().join("sub/x")), RemoveKind::File)
        .await
        .unwrap();
    assert!(!outside.path().join("x").exists());

    // A backend with no confined view still serves the call.
    w.remote.put_dir("/srv");
    w.remote.put_dir("/srv/d");
    confined
        .create_dir(&vp("sftp://host/srv/d/e"), None)
        .await
        .unwrap();
}
