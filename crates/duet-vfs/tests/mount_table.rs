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
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use duet_types::{
    Authority, Caps, ErrorKind, MountId, Result, Scheme, UnixPathBuf, VPath, VfsError,
};
use duet_vfs::memfs::MemFs;
use duet_vfs::mount::{MountSource, ParsedIndex};
use duet_vfs::{
    CopyOutcome, FileSystem, ListOpts, MountProvider, MountTable, MountTableConfig, RenameFlags,
    Vfs,
};
use futures_util::StreamExt;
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
}

impl ToyProvider {
    fn new(scheme: &'static str) -> Arc<Self> {
        Arc::new(ToyProvider {
            scheme,
            needs: Caps::RANDOM_READ,
            parses: AtomicUsize::new(0),
        })
    }

    fn streaming(scheme: &'static str) -> Arc<Self> {
        Arc::new(ToyProvider {
            scheme,
            needs: Caps::empty(),
            parses: AtomicUsize::new(0),
        })
    }

    fn parses(&self) -> usize {
        self.parses.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl MountProvider for ToyProvider {
    fn scheme(&self) -> &'static str {
        self.scheme
    }

    fn required_parent_caps(&self) -> Caps {
        self.needs
    }

    async fn open_index(&self, src: &MountSource) -> Result<ParsedIndex> {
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
        Ok(Arc::new(members))
    }

    fn instantiate(&self, _src: MountSource, index: ParsedIndex) -> Result<Arc<dyn FileSystem>> {
        let members = index
            .downcast::<BTreeMap<String, Vec<u8>>>()
            .map_err(|_| VfsError::new(ErrorKind::Fatal, "toyzip: foreign index"))?;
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
    table.register_provider(zip.clone());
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

#[test]
fn a_lease_dropped_on_the_ui_thread_defers_its_io_to_the_next_reap() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let w = world_with(|c| c.index_cache = 0, MemFs::new().with_caps(Caps::empty()));
    w.remote.put("/a.zip", &toy(&[("f", b"1")]));
    let lease = rt
        .block_on(w.table.mount(vp("zip:sftp://host/a.zip!/").mount(), "tab"))
        .unwrap();
    assert!(w.table.live()[0].spilled);
    let spill_root = w.table.spill_root().unwrap().to_path_buf();
    let spill_files = || {
        walk(&spill_root)
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "bin"))
            .count()
    };
    assert_eq!(spill_files(), 1);

    std::thread::scope(|s| {
        s.spawn(move || {
            duet_vfs::local::mark_ui_thread();
            drop(lease);
        });
    });
    assert!(w.table.live().is_empty(), "torn down at once");
    assert_eq!(spill_files(), 1, "file removal waits for a non-UI thread");
    w.table.reap();
    assert_eq!(spill_files(), 0);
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
    let files = walk(&root);
    let spill: Vec<_> = files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "bin"))
        .collect();
    assert_eq!(spill.len(), 1);
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(spill[0]).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "spill files are private");

    drop(lease);
    assert_eq!(
        walk(&root)
            .iter()
            .filter(|p| p.extension().is_some_and(|e| e == "bin"))
            .count(),
        1,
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
    w.table.register_provider(tar.clone());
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
    std::fs::create_dir_all(root.join("4242-0")).unwrap();
    std::fs::write(root.join("4242-0").join("spill-0.bin"), b"old").unwrap();
    assert_eq!(w.table.sweep_stale_spills().unwrap(), 1);
    assert!(!root.join("4242-0").exists());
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
    assert_eq!(err.kind(), ErrorKind::Fatal);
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
