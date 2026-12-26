// SPDX-License-Identifier: MIT
//! Copies out of archives, as `duet_ops` plans them (T-6.1.10): in which order,
//! with whose metadata, without which files and links, and never over the archive
//! itself. (Here and not in `duet-ops`, whose tests know no format.)

mod common;
mod sevenz_support;
mod tar_util;
mod zip_support;

use std::collections::HashSet;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use common::*;
use duet_ops::{
    CancelToken, ConflictPolicy, ExecutionControl, JobId, JobKind, JobReport, Journal, Plan,
    PlanOptions, PlannerError, Step, Target, execute, plan_copy, plan_move,
};
use duet_types::{
    Caps, ErrorKind, MetaPatch, Metadata, MountId, Result, UnixPathBuf, VPath, VfsError,
};
use duet_vfs::mount::{MountLease, MountOptions, PasswordCache, Secret, Vfs};
use duet_vfs::{
    AsyncReadSeek, AsyncWriteCommit, ChangeEvent, CopyOutcome, DirEntry, FileSystem, ListOpts,
    LocalFs, Mode, RemoveKind, RenameFlags, VolumeStats, WriteOpts,
};
use futures_core::stream::BoxStream;
use tar_util::{Comp, TarW, block, compress, seal};
use zip_support::{M, PASSWORD, zip};

fn local(path: &Path) -> VPath {
    VPath::local(UnixPathBuf::new(path.to_str().unwrap()).unwrap())
}

/// A folder on the disk with archives in it, and `out` to copy to.
struct Disk {
    w: World,
    vfs: Vfs,
    dir: PathBuf,
    out: PathBuf,
}

impl Disk {
    fn new() -> Disk {
        let w = World::plain();
        let dir = w.dir.path().canonicalize().unwrap().join("d");
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        Disk {
            vfs: Vfs::new(w.table.clone()),
            w,
            dir,
            out,
        }
    }

    /// The root of the archive `bytes`, written to `name`.
    fn put(&self, name: &str, scheme: &str, bytes: &[u8]) -> VPath {
        let file = self.dir.join(name);
        std::fs::write(&file, bytes).unwrap();
        nested(scheme, local(&file))
    }

    async fn pin(&self, roots: &[&VPath]) -> Vfs {
        let mounts = roots.iter().map(|r| r.mount());
        let options = MountOptions::default();
        self.vfs.pin(mounts, "job", options).await.unwrap()
    }

    /// The plan to copy `names` out of `root` to `dest`.
    async fn plan_to(
        &self,
        root: &VPath,
        names: &[&str],
        dest: &Path,
    ) -> std::result::Result<Plan, PlannerError> {
        let pinned = self.pin(&[root]).await;
        plan(&pinned, &below(root, names), dest).await
    }

    async fn plan(&self, root: &VPath, names: &[&str]) -> Plan {
        self.plan_to(root, names, &self.out).await.unwrap()
    }

    /// Plans and copies.
    async fn copy(&self, root: &VPath, names: &[&str]) -> (Plan, JobReport) {
        self.copy_all(&below(root, names), ConflictPolicy::Overwrite)
            .await
    }

    async fn copy_all(&self, sources: &[VPath], policy: ConflictPolicy) -> (Plan, JobReport) {
        let mounts = sources.iter().map(VPath::mount);
        let options = MountOptions::default();
        let pinned = self.vfs.pin(mounts, "job", options).await.unwrap();
        let plan = plan_by(&pinned, sources, &self.out, policy).await.unwrap();
        let state = tempfile::tempdir().unwrap();
        let (events, _told) = tokio::sync::mpsc::unbounded_channel();
        let report = execute(
            Arc::new(pinned),
            JobId(1),
            JobKind::Copy,
            plan.clone(),
            Journal::create(JobId(1), state.path()).unwrap(),
            2,
            events,
            ExecutionControl::new(),
            None,
        )
        .await;
        (plan, report)
    }
}

async fn plan(
    fs: &dyn FileSystem,
    sources: &[VPath],
    dest: &Path,
) -> std::result::Result<Plan, PlannerError> {
    plan_by(fs, sources, dest, ConflictPolicy::Overwrite).await
}

async fn plan_by(
    fs: &dyn FileSystem,
    sources: &[VPath],
    dest: &Path,
    default_conflict: ConflictPolicy,
) -> std::result::Result<Plan, PlannerError> {
    let options = PlanOptions {
        default_conflict,
        verify: true,
        ..PlanOptions::default()
    };
    plan_copy(fs, sources, &local(dest), options, &CancelToken::new()).await
}

fn below(root: &VPath, names: &[&str]) -> Vec<VPath> {
    let at = |name: &&str| {
        name.split('/')
            .fold(root.clone(), |p, n| p.join(n).unwrap())
    };
    names.iter().map(at).collect()
}

fn name(p: &VPath) -> String {
    p.inner().file_name().unwrap().to_string()
}

/// Names of the files, as they are to be copied.
fn copied(plan: &Plan) -> Vec<String> {
    let file = |s: &Step| match s {
        Step::CopyFile { source, .. } => Some(name(source)),
        _ => None,
    };
    plan.steps.iter().filter_map(file).collect()
}

fn skipped(plan: &Plan) -> Vec<(String, String)> {
    let skip = |s: &Step| match s {
        Step::Skip { path, reason } => Some((name(path), reason.clone())),
        _ => None,
    };
    plan.steps.iter().filter_map(skip).collect()
}

/// Every step that follows another one follows the one that makes its file, and
/// folders are there before what is in them.
fn check_steps(plan: &Plan) {
    let mut made: HashSet<VPath> = HashSet::new();
    for (i, step) in plan.steps.iter().enumerate() {
        if let Some(producer) = step.depends_on() {
            assert!((producer as usize) < i);
            let made = plan.steps[producer as usize].written_path().unwrap();
            match step {
                Step::SetMeta { target, .. } => assert_eq!(target, made),
                Step::Verify { source, dest, .. } => {
                    assert_eq!(dest, made);
                    let Step::CopyFile { source: from, .. } = &plan.steps[producer as usize] else {
                        panic!("{step:?}");
                    };
                    assert_eq!(source, from);
                }
                _ => panic!("{step:?}"),
            }
        }
        if let Some(dest) = step.written_path() {
            let folder = dest.parent().unwrap();
            assert!(made.contains(&folder) || name(&folder) == "out", "{dest}");
            made.insert(dest.clone());
        }
    }
}

// ------------------------------------------------------------- order

/// Solid data is unpacked in one pass if it is read as it lies, whatever the
/// folders and names are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_are_copied_in_the_order_of_their_data() {
    // Sorted by type, as 7-Zip does.
    let names = ["b/z.a", "a/y.a", "top.a", "b/x.b", "a/w.b", "b/c/v.b"];
    let want: Vec<String> = names
        .iter()
        .map(|n| n.rsplit('/').next().unwrap().to_string())
        .collect();
    let seven = names.iter().map(|n| sevenz_support::E::file(n, *n));
    let seven = sevenz_support::sevenz(&[sevenz_support::B::lzma2(seven.collect())]);
    let mut tar = TarW::new();
    names.iter().for_each(|n| {
        tar.file(n, n.as_bytes());
    });
    let tar = tar.finish();
    let zipped: Vec<M> = names.iter().map(|n| M::file(n, n).deflated()).collect();
    let d = Disk::new();
    let around = zip(&[M::file("x/in.tar", &tar)]);
    let around = d.put("around.zip", "zip", &around);
    for root in [
        d.put("t.7z", "sevenz", &seven),
        d.put("t.tgz", "tar", &compress(Comp::Gz, &tar)),
        d.put("t.zip", "zip", &zip(&zipped)),
        nested("tar", below(&around, &["x/in.tar"]).remove(0)),
    ] {
        let (plan, report) = d.copy(&root, &["a", "b", "top.a"]).await;
        assert_eq!(copied(&plan), want, "{root}");
        // And read again in that order.
        let compared = plan.steps.iter().filter_map(|s| match s {
            Step::Verify { source, .. } => Some(name(source)),
            _ => None,
        });
        assert_eq!(compared.collect::<Vec<_>>(), want, "{root}");
        check_steps(&plan);
        assert_eq!(plan.totals.files, 6);
        assert!(report.errors.is_empty(), "{root}: {report:?}");
        for n in names {
            assert_eq!(std::fs::read(d.out.join(n)).unwrap(), n.as_bytes());
        }
    }
}

/// What that is for: 800 files of 20 types, sorted by type in one block, are
/// unpacked once and not 27 times.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_solid_block_sorted_by_type_is_unpacked_once() {
    let names: Vec<String> = (0..800)
        .map(|i| format!("f{:03}.t{:02}", i % 40, i / 40))
        .collect();
    let files = names
        .iter()
        .map(|n| sevenz_support::E::file(n, n.repeat(500)));
    let bytes = sevenz_support::sevenz(&[sevenz_support::B::lzma2(files.collect())]);
    let total: u64 = names.iter().map(|n| n.len() as u64 * 500).sum();
    let d = Disk::new();
    let root = d.put("t.7z", "sevenz", &bytes);
    let mut selected: Vec<&str> = names.iter().map(String::as_str).collect();
    selected.sort_unstable();
    let plan = d.plan(&root, &selected).await;
    // The same archive, where the bytes are counted.
    let raw = sevenz_support::Raw::new(&bytes).await;
    for name in copied(&plan) {
        raw.read(&name).await;
    }
    assert_eq!(raw.state.decoded_bytes(), total);
    assert_eq!(raw.state.decoders_started(), 1);
}

/// Places in two archives do not compare, and local files have none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_archive_is_read_after_the_other() {
    let d = Disk::new();
    let tar = |names: [&str; 2]| {
        let mut t = TarW::new();
        names.iter().for_each(|n| {
            t.file(n, b"x");
        });
        t.finish()
    };
    let one = d.put("1.tar", "tar", &tar(["one-b", "one-a"]));
    let two = d.put("2.tar", "tar", &tar(["two-b", "two-a"]));
    for n in ["local-2", "local-1"] {
        std::fs::write(d.dir.join(n), n).unwrap();
    }
    let pinned = d.pin(&[&one, &two]).await;
    let mut sources = below(&two, &["two-a", "two-b"]);
    sources.extend(["local-2", "local-1"].map(|n| local(&d.dir.join(n))));
    sources.extend(below(&one, &["one-a", "one-b"]));
    let plan = plan(&pinned, &sources, &d.out).await.unwrap();
    let want = ["two-b", "two-a", "local-2", "local-1", "one-b", "one-a"];
    assert_eq!(copied(&plan), want);
    check_steps(&plan);
}

// ---------------------------------------------------------- metadata

fn with_mode(name: &str, kind: u8, mode: &[u8; 7], data: &[u8]) -> Vec<u8> {
    let mut b = block(name.as_bytes(), data.len() as u64, kind, b"");
    b[100..107].copy_from_slice(mode);
    seal(&mut b);
    let mut t = TarW::new();
    t.raw(&b).data(data);
    let mut all = t.finish();
    all.truncate(all.len() - 1024);
    all
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_is_the_user_and_nothing_gets_more_than_the_umask_leaves() {
    let mut tar = [
        with_mode("locked", b'5', b"0000555", b""),
        with_mode("locked/hidden", b'5', b"0000000", b""),
        with_mode("locked/hidden/f", b'0', b"0000400", b"f"),
        with_mode("locked/setuid", b'0', b"0006777", b"s"),
        with_mode("locked/sticky", b'5', b"0001777", b""),
    ]
    .concat();
    tar.extend(TarW::new().finish());
    let d = Disk::new();
    let root = d.put("t.tar", "tar", &tar);
    let (plan, report) = d.copy(&root, &["locked"]).await;
    check_steps(&plan);
    assert!(report.errors.is_empty(), "{report:?}");
    for step in &plan.steps {
        if let Step::SetMeta { patch, .. } = step {
            assert_eq!((patch.uid, patch.gid), (None, None));
        }
    }
    let umask = duet_vfs::local::umask();
    let at = d.out.join("locked");
    let look = |p: &Path| std::fs::metadata(p).unwrap();
    let mode = |p: &Path| look(p).mode() & 0o7777;
    let hidden = at.join("hidden");
    // Nobody could enter it: not even Duet, to see that it is on the drive.
    assert_eq!(mode(&hidden), 0o500);
    assert_eq!(mode(&at), 0o555 & !umask);
    assert_eq!(mode(&hidden.join("f")), 0o400);
    assert_eq!(mode(&at.join("setuid")), 0o777 & !umask);
    assert_eq!(mode(&at.join("sticky")), 0o777 & !umask);
    // As the archive has it (0o14524770000).
    assert_eq!(look(&hidden.join("f")).mtime(), 0o14524770000);
    assert_eq!(look(&at).mtime(), 0o14524770000);
    // (For the temporary folder to go.)
    for p in [&at, &hidden] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

// ------------------------------------------------------------- links

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn links_that_lead_out_of_the_copy_are_reported_instead() {
    let mut t = TarW::new();
    t.file("t/a/b/f", b"f")
        .file("beside", b"x")
        .symlink("t/in", "a/b/f")
        .symlink("t/nowhere", "a/missing")
        .symlink("t/up", "../beside")
        .symlink("t/far", "../../../../../../etc/passwd")
        .symlink("t/abs", "/etc/passwd")
        // Down and up again: harmless only if there is no link on the way.
        .symlink("t/a/b/l1", "../..")
        .symlink("t/l2", "a/b/l1/../../secret");
    let d = Disk::new();
    let root = d.put("t.tar", "tar", &t.finish());
    let (plan, report) = d.copy(&root, &["t"]).await;
    let left: HashSet<String> = skipped(&plan).into_iter().map(|(n, _)| n).collect();
    let made = |name: &str| std::fs::read_link(d.out.join(name)).ok();
    assert!(skipped(&plan)[0].1.contains("leads out of what is copied"));
    for (name, target) in [
        ("t/in", "a/b/f"),
        ("t/nowhere", "a/missing"),
        ("t/a/b/l1", "../.."),
    ] {
        assert_eq!(made(name), Some(target.into()), "{report:?}");
    }
    for name in ["up", "far", "abs", "l2"] {
        assert!(left.contains(name), "{name}: {left:?}");
        assert_eq!(made(&format!("t/{name}")), None);
    }
    assert_eq!(left.len(), 4);
    // With the file it leads to, that one is no way out.
    let plan = d.plan(&root, &["t", "beside"]).await;
    assert!(!skipped(&plan).iter().any(|(n, _)| n == "up"));
    // From a local folder every link is copied as before.
    let from = d.dir.join("from");
    std::fs::create_dir(&from).unwrap();
    symlink("/etc/passwd", from.join("l")).unwrap();
    let plan = self::plan(&d.vfs, &[local(&from)], &d.out).await.unwrap();
    assert!(plan.steps.iter().any(|s| matches!(s, Step::Symlink { .. })));
}

/// Whether `path` leads out of `top`, looked at as the kernel follows it, also
/// if there is nothing at its end. Not from the first link of the user's own on,
/// one of `theirs` (by number): that leads where the user wants.
fn leads_out(top: &Path, path: &Path, theirs: &HashSet<u64>) -> bool {
    let mut at = path.parent().unwrap().to_path_buf();
    let mut todo = vec![path.file_name().unwrap().to_owned()];
    for _ in 0..500 {
        let Some(name) = todo.pop() else {
            break;
        };
        if name == ".." {
            at.pop();
        } else if name != "." {
            let there = at.join(&name);
            let number = std::fs::symlink_metadata(&there).map(|m| m.ino());
            if number.is_ok_and(|n| theirs.contains(&n)) {
                return false;
            }
            match std::fs::read_link(&there) {
                Ok(target) if target.is_absolute() => return true,
                Ok(target) => todo.extend(target.iter().rev().map(ToOwned::to_owned)),
                Err(_) => at = there,
            }
        }
        if !at.starts_with(top) {
            return true;
        }
    }
    false
}

fn links_below(dir: &Path, found: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let kind = e.file_type().unwrap();
        if kind.is_symlink() {
            found.push(e.path());
        } else if kind.is_dir() {
            links_below(&e.path(), found);
        }
    }
}

fn all_stay_inside(what: &str, top: &Path) -> usize {
    all_but_theirs_stay_inside(what, top, &HashSet::new())
}

fn all_but_theirs_stay_inside(what: &str, top: &Path, theirs: &HashSet<u64>) -> usize {
    let mut links = Vec::new();
    links_below(top, &mut links);
    for l in &links {
        let to = std::fs::read_link(l).unwrap();
        assert!(!leads_out(top, l, theirs), "{what}: {l:?} -> {to:?}");
    }
    links.len()
}

const POLICIES: [ConflictPolicy; 5] = [
    ConflictPolicy::Overwrite,
    ConflictPolicy::Skip,
    ConflictPolicy::AutoRename,
    ConflictPolicy::OverwriteIfOlder,
    ConflictPolicy::OverwriteIfDifferentSize,
];

/// What is on the way need not be what the archive has there: another entry has
/// the name in other case, or the destination has a folder of that name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_safety_what_a_link_goes_through_is_not_relied_on() {
    let mut other_case = TarW::new();
    other_case
        .file("t/x/y/z/w/f", b"f")
        .file("t/l/f", b"f")
        .symlink("t/L", "x/y/z/w")
        .symlink("t/m", "l/../../../victim");
    let mut folder_there = TarW::new();
    folder_there
        .file("t/x/y/z/w/f", b"f")
        .symlink("t/l", "x/y/z/w")
        .symlink("t/m", "l/../../../victim");
    // Each link goes on from where the one before leads.
    let mut chain = TarW::new();
    chain
        .symlink("t/a/l1", "..")
        .symlink("t/m", "a/l1/../../victim");
    for (what, tar) in [
        ("a chain", chain.finish()),
        ("other case", other_case.finish()),
        ("a folder is there", folder_there.finish()),
    ] {
        for policy in POLICIES {
            let what = format!("{what}, {policy:?}");
            let d = Disk::new();
            std::fs::write(d.dir.join("victim"), "mine").unwrap();
            std::fs::create_dir_all(d.out.join("t/l")).unwrap();
            let root = d.put("t.tar", "tar", &tar);
            let (plan, _) = d.copy_all(&below(&root, &["t"]), policy).await;
            let left: Vec<String> = skipped(&plan).into_iter().map(|(n, _)| n).collect();
            assert_eq!(left, ["m"], "{what}");
            assert!(d.out.join("t/m").symlink_metadata().is_err(), "{what}");
            all_stay_inside(&what, &d.out);
        }
    }
}

/// A second archive has a folder where the first one's link is, or a link of the
/// user's: nothing goes through either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_safety_a_folder_of_the_archive_does_not_go_through_a_link() {
    for policy in POLICIES {
        for the_users in [false, true] {
            let what = format!("{policy:?}, the user's: {the_users}");
            let d = Disk::new();
            let victim = d.dir.join("victim");
            std::fs::create_dir(&victim).unwrap();
            std::fs::write(victim.join("keys"), "mine").unwrap();
            let link = d.out.join("t/x/L");
            let mut theirs = HashSet::new();
            if the_users {
                std::fs::create_dir_all(d.out.join("t/x")).unwrap();
                symlink(&victim, &link).unwrap();
                theirs.insert(link.symlink_metadata().unwrap().ino());
            } else {
                let mut t = TarW::new();
                t.file("t/keys", b"first").symlink("t/x/L", "..");
                let first = d.put("1.tar", "tar", &t.finish());
                d.copy(&first, &["t"]).await;
                assert!(link.is_symlink());
            }
            let mut t = TarW::new();
            t.file("t/x/L/keys", b"evil")
                .file("t/x/L/new/f", b"evil")
                .symlink("t/x/L/new/m", "../../../../victim");
            let second = d.put("2.tar", "tar", &t.finish());
            let sources = below(&second, &["t"]);
            d.copy_all(&sources, policy).await;
            let there = |p: &Path| std::fs::read_dir(p).unwrap().count();
            assert_eq!(
                std::fs::read(victim.join("keys")).unwrap(),
                b"mine",
                "{what}"
            );
            assert_eq!(there(&victim), 1, "{what}");
            if !the_users {
                assert_eq!(std::fs::read(d.out.join("t/keys")).unwrap(), b"first");
                assert!(!d.out.join("t/new").exists(), "{what}");
            }
            all_but_theirs_stay_inside(&what, &d.out, &theirs);
        }
    }
}

/// Links as they come, out of two archives into one folder, where the user has
/// some too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_safety_no_link_that_is_made_leads_out() {
    let mut made = 0;
    let mut state = 0x9e37_79b9_u64;
    let mut any = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 20) as usize % n
    };
    for round in 0..150 {
        let d = Disk::new();
        let mut sources = Vec::new();
        for archive in ["1.tar", "2.tar"] {
            let mut t = TarW::new();
            let mut tops = HashSet::new();
            for _ in 0..14 {
                let names = ["a", "b", "A", "c"];
                let at: Vec<&str> = (0..1 + any(3)).map(|_| names[any(4)]).collect();
                tops.insert(at[0]);
                let at = at.join("/");
                if any(3) == 0 {
                    t.file(&format!("{at}/f"), b"f");
                    continue;
                }
                let parts = ["a", "b", "A", "c", "..", "..", "..", "."];
                let mut to: Vec<&str> = (0..1 + any(5)).map(|_| parts[any(8)]).collect();
                if any(2) == 0 {
                    // Through one of them, and as far up as that seems to allow.
                    to = vec![names[any(4)]];
                    to.extend(vec![".."; 1 + any(4)]);
                    to.push(names[any(4)]);
                }
                t.symlink(&at, &to.join("/"));
            }
            let root = d.put(archive, "tar", &t.finish());
            let mut tops: Vec<&str> = tops.into_iter().collect();
            tops.sort_unstable();
            // Not all of what they lead to is copied.
            tops.truncate(2 + any(3));
            sources.extend(below(&root, &tops));
        }
        std::fs::create_dir_all(d.out.join("a/b")).unwrap();
        let victim = d.dir.join("victim");
        std::fs::create_dir(&victim).unwrap();
        let mut theirs = HashSet::new();
        for _ in 0..any(4) {
            let at =
                [&d.out, &d.out.join("a"), &d.out.join("a/b")][any(3)].join(["c", "A"][any(2)]);
            let to = [&victim, Path::new(".."), Path::new("../../../victim")][any(3)];
            if symlink(to, &at).is_ok() {
                theirs.insert(at.symlink_metadata().unwrap().ino());
            }
        }
        d.copy_all(&sources, POLICIES[round % 5]).await;
        made += all_but_theirs_stay_inside(&format!("round {round}"), &d.out, &theirs);
        let changed = std::fs::read_dir(&victim).unwrap().count();
        assert_eq!(changed, 0, "round {round}");
    }
    assert!(made > 100, "{made} links were made");
}

/// Cancelled while it looks at the links, which are looked at 64 at a time.
#[tokio::test]
async fn a_plan_of_many_links_can_be_cancelled_halfway() {
    let mut t = TarW::new();
    for i in 0..20_000 {
        t.symlink(&format!("t/{i}"), "../t/x");
    }
    let d = Disk::new();
    let root = d.put("t.tar", "tar", &t.finish());
    let pinned = d.pin(&[&root]).await;
    let (sources, dest) = (below(&root, &["t"]), local(&d.out));
    // Cancels when it is polled for the `at`th time; how often it was.
    let run = async |at: usize| {
        let cancel = CancelToken::new();
        let plan = plan_copy(&pinned, &sources, &dest, PlanOptions::default(), &cancel);
        let mut plan = std::pin::pin!(plan);
        let mut polls = 0;
        let plan = std::future::poll_fn(|cx| {
            polls += 1;
            if polls == at {
                cancel.cancel();
            }
            plan.as_mut().poll(cx)
        });
        (plan.await, polls)
    };
    let (whole, polls) = run(usize::MAX).await;
    assert_eq!(whole.unwrap().steps.len(), 20_002);
    assert!(polls > 300, "{polls}");
    let (cancelled, ended) = run(polls - 150).await;
    assert!(matches!(cancelled, Err(PlannerError::Cancelled)));
    assert!(ended <= polls - 149, "{ended} of {polls}");
}

// --------------------------------------------------------- passwords

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_files_are_left_out_and_counted_unless_the_password_is_known() {
    let zipped = zip(&[
        M::file("t/open", "open"),
        M::file("t/aes", "aes").aes(2),
        M::file("t/old", "old").zipcrypto(),
    ]);
    let names = ["t/one", "t/two"].map(|n| (n.to_string(), n.as_bytes().to_vec()));
    let open = vec![("t/open".to_string(), b"open".to_vec())];
    let seven = sevenz_support::encrypted(&[("", open), (PASSWORD, names.to_vec())], false);
    let d = Disk::new();
    let cache = PasswordCache::new();
    d.w.table.set_secret_source(Some(Arc::new(cache.clone())));
    for root in [
        d.put("t.zip", "zip", &zipped),
        d.put("t.7z", "sevenz", &seven),
    ] {
        let plan = d.plan(&root, &["t"]).await;
        assert_eq!(copied(&plan), ["open"], "{root}");
        assert_eq!(plan.password_protected(), 2);
        let without: Vec<&VPath> = plan.password_protected_files().collect();
        assert_eq!(without.len(), 2);
        for path in without {
            // The file in the archive, for the password to be tried on.
            assert_eq!(path.mount(), root.mount(), "{path}");
            assert!(
                d.w.vfs.stat(path, false).await.unwrap().kind.is_file(),
                "{path}"
            );
        }
        assert!(skipped(&plan)[0].1.contains("password is not known"));
        check_steps(&plan);
        // Read back from a journal, it says so too.
        let text = serde_json::to_string(&plan).unwrap();
        let back: Plan = serde_json::from_str(&text).unwrap();
        assert_eq!(back.password_protected(), 2);

        let give = |p: &str| {
            cache
                .set(root.mount(), Secret::from_slice(p.as_bytes()))
                .unwrap();
        };
        give("another one");
        let plan = d.plan(&root, &["t"]).await;
        assert_eq!(plan.password_protected(), 2);
        assert!(skipped(&plan)[0].1.contains("does not open it"), "{plan:?}");

        give(PASSWORD);
        let (plan, report) = d.copy(&root, &["t"]).await;
        assert_eq!((copied(&plan).len(), plan.password_protected()), (3, 0));
        assert!(report.errors.is_empty(), "{report:?}");
    }
    assert_eq!(std::fs::read(d.out.join("t/aes")).unwrap(), b"aes");
    assert_eq!(std::fs::read(d.out.join("t/two")).unwrap(), b"t/two");
}

/// Each try can take a while: after 16 the rest counts as the same. What cannot
/// be opened for another reason stays in the plan, for the job to say why, and
/// is not tried for ever either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_password_that_opens_nothing_is_not_tried_on_every_file() {
    for (odd, locked, tries, left_out) in [(1, 20, 17, 20), (20, 20, 16, 0)] {
        let odd: Vec<String> = (0..odd).map(|i| format!("odd{i:02}")).collect();
        let files = odd.iter().cloned();
        let files = files.chain((0..locked).map(|i| format!("z{i:02}")));
        let files: Vec<M> = files
            .map(|n| M::file(format!("t/{n}"), "secret").aes(2))
            .collect();
        let d = Disk::new();
        let root = d.put("t.zip", "zip", &zip(&files));
        let cache = PasswordCache::new();
        d.w.table.set_secret_source(Some(Arc::new(cache.clone())));
        let wrong = Secret::from_slice(b"another one");
        cache.set(root.mount(), wrong).unwrap();
        let fs = Split::new(d.pin(&[&root]).await, None);
        let plan = plan(&fs, &below(&root, &["t"]), &d.out).await;
        let plan = plan.unwrap();
        assert_eq!(fs.opened.load(Ordering::SeqCst), tries);
        assert_eq!(plan.password_protected(), left_out);
        assert_eq!(copied(&plan)[..odd.len()], odd);
        assert_eq!(copied(&plan).len() + left_out, files.len());
    }
}

// ------------------------------------------- never over the archive

/// An archive with a member of its own name in it, once as a file and once as a
/// folder, and further down.
fn with_itself() -> Vec<u8> {
    zip(&[
        M::file("t.zip", "member"),
        M::file("f/t.zip/x", "x"),
        M::file("d/t.zip", "member"),
        M::file("Other", "member"),
        M::symlink("l/t.zip", "x"),
        M::file("l/x", "x"),
    ])
}

fn is_refused(what: &str, archive: &Path, plan: std::result::Result<Plan, PlannerError>) {
    match plan {
        Err(PlannerError::OverItsArchive { archive: a, .. }) => {
            assert_eq!(*a, local(archive), "{what}")
        }
        other => panic!("{what}: {other:?}"),
    }
}

/// Replaced by its own member, the archive would be lost with all that was not
/// copied yet. "Overwrite all" is the answer given here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_safety_an_archive_is_never_replaced_by_its_own_member() {
    let d = Disk::new();
    let bytes = with_itself();
    let root = d.put("t.zip", "zip", &bytes);
    let file = d.dir.join("t.zip");
    let refused = async |what: &str, names: &[&str], dest: &Path| {
        is_refused(what, &file, d.plan_to(&root, names, dest).await);
        assert_eq!(std::fs::read(&file).unwrap(), bytes, "{what}");
    };
    refused("a file", &["t.zip"], &d.dir).await;
    refused("a folder", &["f/t.zip"], &d.dir).await;
    refused("a link", &["l/t.zip", "l/x"], &d.dir).await;
    refused("one of many", &["Other", "f", "t.zip"], &d.dir).await;
    // Below the top: `d` is the name of its folder.
    refused("deeper", &["d"], d.dir.parent().unwrap()).await;
    // A folder reached by another path.
    let alias = d.w.dir.path().join("alias");
    symlink(&d.dir, &alias).unwrap();
    refused("through a link", &["t.zip"], &alias).await;
    // Another name of the same file.
    let hard = d.out.join("Other");
    std::fs::hard_link(&file, &hard).unwrap();
    refused("a hard link", &["Other"], &d.out).await;
    std::fs::remove_file(&hard).unwrap();

    // Opened by a link: neither that nor the file.
    let link = d.out.join("Other");
    symlink(&file, &link).unwrap();
    let by_link = nested("zip", local(&link));
    is_refused(
        "a link",
        &link,
        d.plan_to(&by_link, &["Other"], &d.out).await,
    );
    is_refused(
        "what it leads to",
        &link,
        d.plan_to(&by_link, &["t.zip"], &d.dir).await,
    );
    // Another link to it is only a link.
    symlink(&file, d.out.join("t.zip")).unwrap();
    d.plan_to(&by_link, &["t.zip"], &d.out).await.unwrap();
    std::fs::remove_file(d.out.join("t.zip")).unwrap();
    d.plan_to(&root, &["Other"], &d.out).await.unwrap();

    // Next to it, and into a folder that is not there yet.
    d.plan_to(&root, &["Other", "f", "d"], &d.dir)
        .await
        .unwrap();
    let new = local(&d.dir.join("new"));
    let new = Target::typed(&new, "new/");
    let pinned = d.pin(&[&root]).await;
    let (sources, options) = (below(&root, &["t.zip"]), PlanOptions::default());
    plan_copy(&pinned, &sources, new, options, &CancelToken::new())
        .await
        .unwrap();
    // Under the only name that is typed.
    let typed = local(&file);
    let typed = Target::typed(&typed, "t.zip");
    let sources = below(&root, &["Other"]);
    let plan = plan_copy(&pinned, &sources, typed, options, &CancelToken::new()).await;
    is_refused("a new name", &file, plan);
    d.plan_to(&root, &["t.zip"], &d.out).await.unwrap();
}

/// What is in the way of one item does not keep the others from being copied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_item_that_cannot_be_made_is_no_reason_to_refuse_the_rest() {
    let d = Disk::new();
    let folders =
        ["file", "file/deep", "round", "locked"].map(|f| M::file(format!("t/{f}/x"), "x"));
    let root = d.put("t.zip", "zip", &zip(&folders));
    let t = d.out.join("t");
    std::fs::create_dir_all(t.join("locked")).unwrap();
    std::fs::write(t.join("file"), "a file").unwrap();
    symlink("round", t.join("round")).unwrap();
    let mode = |m| std::fs::Permissions::from_mode(m);
    std::fs::set_permissions(t.join("locked"), mode(0)).unwrap();
    let plan = d.plan(&root, &["t"]).await;
    std::fs::set_permissions(t.join("locked"), mode(0o700)).unwrap();
    assert_eq!(copied(&plan).len(), 4);
}

/// Nor is one around it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_safety_an_archive_around_it_is_not_replaced_either() {
    let d = Disk::new();
    let mut inner = TarW::new();
    inner.file("t.zip", b"member").file("inner.tar", b"member");
    let middle = zip(&[M::file("inner.tar", inner.finish())]);
    let root = d.put("t.zip", "zip", &zip(&[M::file("middle.zip", middle)]));
    let middle = nested("zip", below(&root, &["middle.zip"]).remove(0));
    let inner = nested("tar", below(&middle, &["inner.tar"]).remove(0));
    let file = d.dir.join("t.zip");
    is_refused("two up", &file, d.plan_to(&inner, &["t.zip"], &d.dir).await);
    // That name is the inner archive's, which is no file here.
    d.plan_to(&inner, &["inner.tar"], &d.dir).await.unwrap();
}

/// An archive on a FAT drive, and the other name it has there.
const LONG: &str = "a long name.zip";
const SHORT: &str = "ALONGN~1.ZIP";

/// `LocalFs` as on a FAT drive: names are found in any case, and with dots after
/// them, and one by its short name.
struct Fat {
    /// Files get another number after so many looks; `None`: they have none.
    renumbered_at: Option<u64>,
    looks: AtomicU64,
    /// Its folders cannot be listed.
    unlisted: bool,
}

impl Fat {
    fn find(p: &VPath) -> VPath {
        let as_fat = |n: &str| match n {
            SHORT => LONG.to_string(),
            n => n.trim_end_matches('.').to_lowercase(),
        };
        let Some(dir) = p.parent() else {
            return p.clone();
        };
        let wanted = as_fat(p.inner().file_name().unwrap());
        let listed = std::fs::read_dir(duet_vfs::local::local_path(&dir).unwrap());
        let mut names = listed
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().file_name().into_string().unwrap());
        match names.find(|n| as_fat(n) == wanted) {
            Some(name) => dir.join(&name).unwrap(),
            None => p.clone(),
        }
    }
}

#[async_trait]
impl FileSystem for Fat {
    fn scheme(&self) -> &'static str {
        "file"
    }
    fn caps(&self) -> Caps {
        LocalFs.caps()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        LocalFs.caps_for(p)
    }
    fn read_dir(&self, p: &VPath, o: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        if self.unlisted {
            let e = VfsError::new(ErrorKind::Permission, "not listed");
            return Box::pin(futures_util::stream::iter([Err(Box::new(e))]));
        }
        LocalFs.read_dir(p, o)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        let mut m = LocalFs.stat(&Self::find(p), follow).await?;
        let looks = self.looks.fetch_add(1, Ordering::SeqCst);
        m.ino = match self.renumbered_at {
            Some(at) => m.ino.map(|i| i + u64::from(looks >= at)),
            None => None,
        };
        Ok(m)
    }
    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        LocalFs.volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        LocalFs.open_read(p).await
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_safety_on_a_drive_that_ignores_case_the_archive_is_known_all_the_same() {
    let names = ["T.ZIP", "t.zip.", "other"];
    let zipped = zip(&names.map(|n| M::file(n, "member")));
    // The number changes at any of the looks, or there is none.
    for renumbered_at in (0..40).map(Some).chain([None]) {
        let d = Disk::new();
        let root = d.put("t.zip", "zip", &zipped);
        let file = d.dir.join("t.zip");
        std::fs::write(d.dir.join("OTHER"), "another file").unwrap();
        // From the first look of the plan.
        let fs = Split::new(d.pin(&[&root]).await, renumbered_at);
        for name in ["T.ZIP", "t.zip."] {
            fs.disk.looks.store(0, Ordering::SeqCst);
            let plan = plan(&fs, &below(&root, &[name]), &d.dir).await;
            is_refused(&format!("{name}, {renumbered_at:?}"), &file, plan);
        }
        fs.disk.looks.store(0, Ordering::SeqCst);
        let other = plan(&fs, &below(&root, &["other"]), &d.dir).await;
        other.unwrap_or_else(|e| panic!("{renumbered_at:?}: {e:?}"));

        // By its short name, which is in no listing.
        let root = d.put(LONG, "zip", &zip(&[M::file(SHORT, "member")]));
        let fs = Split::new(d.pin(&[&root]).await, renumbered_at);
        let short = plan(&fs, &below(&root, &[SHORT]), &d.dir).await;
        is_refused(&format!("{renumbered_at:?}"), &d.dir.join(LONG), short);
        // Where that cannot be looked up, it is not taken for another file.
        let mut fs = Split::new(d.pin(&[&root]).await, renumbered_at);
        fs.disk.unlisted = true;
        let short = plan(&fs, &below(&root, &[SHORT]), &d.dir).await;
        is_refused("not listed", &d.dir.join(LONG), short);
    }
}

/// The disk as `Fat` shows it, and the archives as they are.
struct Split {
    archives: Vfs,
    disk: Fat,
    /// Members opened, of which those called `odd...` cannot be.
    opened: AtomicU64,
}

impl Split {
    fn new(archives: Vfs, renumbered_at: Option<u64>) -> Split {
        Split {
            archives,
            disk: Fat {
                renumbered_at,
                looks: AtomicU64::new(0),
                unlisted: false,
            },
            opened: AtomicU64::new(0),
        }
    }

    fn at(&self, p: &VPath) -> &dyn FileSystem {
        match p.is_nested() {
            true => &self.archives,
            false => &self.disk,
        }
    }
}

#[async_trait]
impl FileSystem for Split {
    fn scheme(&self) -> &'static str {
        "vfs"
    }
    fn caps(&self) -> Caps {
        Caps::empty()
    }
    fn caps_for(&self, p: &VPath) -> Caps {
        self.at(p).caps_for(p)
    }
    fn content_traits(&self, p: &VPath) -> duet_vfs::ContentTraits {
        self.at(p).content_traits(p)
    }
    fn read_locality(&self, p: &VPath) -> Option<u64> {
        self.at(p).read_locality(p)
    }
    fn read_dir(&self, p: &VPath, o: ListOpts) -> BoxStream<'_, Result<Vec<DirEntry>>> {
        self.at(p).read_dir(p, o)
    }
    async fn stat(&self, p: &VPath, follow: bool) -> Result<Metadata> {
        self.at(p).stat(p, follow).await
    }
    async fn volume_stats(&self, p: &VPath) -> Result<VolumeStats> {
        self.at(p).volume_stats(p).await
    }
    async fn open_read(&self, p: &VPath) -> Result<Box<dyn AsyncReadSeek>> {
        if p.is_nested() {
            self.opened.fetch_add(1, Ordering::SeqCst);
            if name(p).starts_with("odd") {
                let e = VfsError::new(ErrorKind::Fatal, "damaged");
                return Err(Box::new(e));
            }
        }
        self.at(p).open_read(p).await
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

// ------------------------------------------------------------- rest

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_moved_out_of_an_archive() {
    let d = Disk::new();
    let root = d.put("t.zip", "zip", &zip(&[M::file("a", "a")]));
    let pinned = d.pin(&[&root]).await;
    let (sources, dest) = (below(&root, &["a"]), local(&d.out));
    let options = PlanOptions::default();
    let e = plan_move(&pinned, &sources, &dest, options, &CancelToken::new())
        .await
        .unwrap_err();
    let PlannerError::Vfs(e) = e else {
        panic!("{e:?}")
    };
    assert!(e.message().contains("copy them instead"), "{e}");
}

/// What the archive was goes into the journal with the plan, and on to a re-run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_plan_knows_the_archives_it_was_made_from() {
    let d = Disk::new();
    let names = ["a.tar", "b.tar"];
    let inner = names.map(|n| M::file(n, TarW::new().file(n, b"x").finish()));
    let root = d.put("t.zip", "zip", &zip(&inner));
    let inner = names.map(|n| nested("tar", root.join(n).unwrap()));
    let pinned = d.pin(&[&inner[0], &inner[1]]).await;
    let sources = [0, 1].map(|i| inner[i].join(names[i]).unwrap());
    let plan = plan(&pinned, &sources, &d.out).await.unwrap();
    let bare = serde_json::to_string(&plan).unwrap();
    assert!(!bare.contains("\"containers\""));

    let stamps = || pinned.pins().iter().filter_map(MountLease::container);
    assert!(stamps().count() > 1);
    let plan = plan.with_containers(stamps());
    assert_eq!(plan.containers.len(), 1);
    assert_eq!(plan.containers[0].path, local(&d.dir.join("t.zip")));
    assert!(plan.containers[0].path.mount() == &MountId::local());
    let text = serde_json::to_string(&plan).unwrap();
    assert_eq!(serde_json::from_str::<Plan>(&text).unwrap(), plan);
    // A journal from before there was the field.
    let old: Plan = serde_json::from_str(&bare).unwrap();
    assert_eq!(old.containers, []);
}
