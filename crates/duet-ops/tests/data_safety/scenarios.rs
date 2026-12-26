// SPDX-License-Identifier: MIT
//! Fixtures: a tree on disk plus the `Plan` to run against it.
//!
//! Single-step scenarios (one per `Step` kind) back the row-by-row matrix;
//! the tree scenarios go through the real planners, so the sweeps exercise
//! the plans the product actually produces.

use std::path::{Path, PathBuf};

use duet_ops::{
    CancelToken, ConflictPolicy, DeleteMode, JobKind, Plan, PlanOptions, RemoveMode, Step,
    VerifyAlgorithm, plan_copy, plan_delete, plan_move,
};
use duet_types::{MetaPatch, Timestamp};
use duet_vfs::LocalFs;

use crate::harness::{
    Backend, ChildSpec, JOB, World, block_on, pattern, set_mtime, vp, write_file,
};

/// A fixture ready to run.
pub struct Scenario {
    pub plan: Plan,
    pub kind: JobKind,
    /// Subtrees the job is *asked* to destroy: content under them is not
    /// "lost" when it goes away.
    pub deletable: Vec<PathBuf>,
    /// What the *operation* -- not the plan -- is supposed to carry
    /// across: checked against the source tree itself once the job is
    /// finished (`model::check_carried_over`), so an entry the planner
    /// never planned is a failure and not a blind spot.
    pub carried: Vec<Carried>,
    /// The entries a complete, fault-free run reports as skipped. Empty
    /// for almost every fixture; the special-file ones list what cannot
    /// be carried over and must be reported instead.
    pub expected_skips: Vec<PathBuf>,
}

/// One source of a copy or move, and where it is supposed to end up.
#[derive(Debug, Clone)]
pub struct Carried {
    pub source: PathBuf,
    pub dest: PathBuf,
    /// A move: the source must be gone afterwards (apart from
    /// `left_behind` and the directories above those entries).
    pub moved: bool,
    /// Entries the operation cannot carry (fifos, sockets), relative to
    /// `source`: each must still be at the source, untouched, and must
    /// not have been approximated at the destination.
    pub left_behind: Vec<PathBuf>,
    /// Files, relative to `source`, the fixture made sparse on purpose:
    /// each must arrive with no more blocks allocated than the source
    /// (FR-OPS-05). Only declared files are compared, so a filesystem's
    /// own allocation choices for ordinary files cannot fail a fixture.
    pub sparse: Vec<PathBuf>,
}

impl Carried {
    fn copied(source: &Path, dest: &Path) -> Carried {
        Carried {
            source: source.to_path_buf(),
            dest: dest.to_path_buf(),
            moved: false,
            left_behind: Vec::new(),
            sparse: Vec::new(),
        }
    }

    fn moved(source: &Path, dest: &Path) -> Carried {
        Carried {
            moved: true,
            ..Carried::copied(source, dest)
        }
    }
}

impl Scenario {
    fn new(kind: JobKind, steps: Vec<Step>) -> Scenario {
        let mut roots: Vec<duet_ops::JobRoot> = Vec::new();
        for step in &steps {
            // As `plan_delete` has them: without, nothing that is gone counts as deleted.
            if let Step::Remove { target, .. } = step
                && kind == (JobKind::Delete { permanent: true })
                && let Some(path) = target.parent()
                && !roots.iter().any(|root| root.path == path)
            {
                roots.push(duet_ops::JobRoot {
                    path,
                    role: duet_ops::AnchorRole::Source,
                    identity: None,
                    born: None,
                    mount: None,
                });
            }
        }
        let mut plan = Plan::new(steps, PlanOptions::default()).with_roots(roots);
        crate::harness::block_on(plan.record_root_identities(&duet_vfs::LocalFs));
        Scenario::planned(kind, plan)
    }

    pub fn planned(kind: JobKind, plan: Plan) -> Scenario {
        Scenario {
            plan,
            kind,
            deletable: Vec::new(),
            carried: Vec::new(),
            expected_skips: Vec::new(),
        }
    }

    /// The same fixture with a different plan to run against it -- the
    /// remainder a resume or a "re-run failed" built from this one's.
    pub fn with_plan(&self, plan: Plan) -> Scenario {
        Scenario {
            plan,
            kind: self.kind,
            deletable: self.deletable.clone(),
            carried: self.carried.clone(),
            expected_skips: self.expected_skips.clone(),
        }
    }

    pub fn spec(&self, world: &World, backend: Backend) -> ChildSpec {
        ChildSpec {
            plan: self.plan.clone(),
            kind: self.kind,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: 4,
            backend,
            linger: false,
        }
    }
}

const T0: u64 = 1_600_000_000;

/// `src/a.bin` -> `dst/a.bin`.
pub struct CopyOpts {
    pub size: usize,
    /// `Step::Reflink` instead of `Step::CopyFile`.
    pub reflink: bool,
    /// Put a different file at the destination first and plan an overwrite.
    pub replace_existing: bool,
}

impl CopyOpts {
    pub fn small() -> CopyOpts {
        CopyOpts {
            size: 4096,
            reflink: false,
            replace_existing: false,
        }
    }
    /// Three buffers' worth: the buffered fallback has a real mid-write.
    pub fn multi_chunk() -> CopyOpts {
        CopyOpts {
            size: 3 * 1024 * 1024 + 17,
            ..CopyOpts::small()
        }
    }
    pub fn reflink(mut self) -> CopyOpts {
        self.reflink = true;
        self
    }
    pub fn replacing(mut self) -> CopyOpts {
        self.replace_existing = true;
        self
    }
}

pub fn copy_file(world: &World, opts: CopyOpts) -> Scenario {
    let source = world.root.join("src/a.bin");
    let dest = world.root.join("dst/a.bin");
    write_file(&source, &pattern(1, opts.size));
    set_mtime(&source, T0);
    std::fs::create_dir_all(world.root.join("dst")).unwrap();
    let conflict = if opts.replace_existing {
        write_file(&dest, &pattern(2, 1500));
        set_mtime(&dest, T0 - 1000);
        Some(ConflictPolicy::Overwrite)
    } else {
        None
    };
    let step = if opts.reflink {
        Step::Reflink {
            source: vp(&source),
            dest: vp(&dest),
            size: opts.size as u64,
            conflict,
        }
    } else {
        Step::CopyFile {
            source: vp(&source),
            dest: vp(&dest),
            size: opts.size as u64,
            conflict,
        }
    };
    let mut scenario = Scenario::new(JobKind::Copy, vec![step]);
    if opts.replace_existing {
        // The job is asked to replace this file; its old bytes going away
        // is the operation, not a loss.
        scenario.deletable.push(dest);
    }
    scenario
}

/// `mkdir dst/new`.
pub fn create_dir(world: &World) -> Scenario {
    std::fs::create_dir_all(world.root.join("dst")).unwrap();
    Scenario::new(
        JobKind::CreateDir,
        vec![Step::CreateDir {
            dest: vp(&world.root.join("dst/new")),
            mode: Some(0o750),
        }],
    )
}

/// `src/a.bin` renamed to `dst/a.bin`, same filesystem.
pub fn rename(world: &World) -> Scenario {
    let source = world.root.join("src/a.bin");
    write_file(&source, &pattern(3, 9000));
    set_mtime(&source, T0);
    std::fs::create_dir_all(world.root.join("dst")).unwrap();
    Scenario::new(
        JobKind::Move,
        vec![Step::Rename {
            source: vp(&source),
            dest: vp(&world.root.join("dst/a.bin")),
            conflict: None,
            depends_on: None,
        }],
    )
}

/// `dst/a.link` hardlinked to `src/a.bin`.
pub fn link(world: &World) -> Scenario {
    let source = world.root.join("src/a.bin");
    write_file(&source, &pattern(4, 9000));
    set_mtime(&source, T0);
    std::fs::create_dir_all(world.root.join("dst")).unwrap();
    Scenario::new(
        JobKind::CreateHardlink,
        vec![Step::Link {
            source: vp(&source),
            dest: vp(&world.root.join("dst/a.link")),
            original: None,
            depends_on: None,
        }],
    )
}

/// `dst/a.sym` -> an absolute target.
pub fn symlink(world: &World) -> Scenario {
    let target = world.root.join("src/a.bin");
    write_file(&target, &pattern(5, 100));
    set_mtime(&target, T0);
    std::fs::create_dir_all(world.root.join("dst")).unwrap();
    Scenario::new(
        JobKind::CreateSymlink,
        vec![Step::Symlink {
            target: target.to_str().unwrap().to_string(),
            link_path: vp(&world.root.join("dst/a.sym")),
            depends_on: None,
        }],
    )
}

/// What a link is to replace ([`replacing`]).
pub fn replaced() -> Vec<u8> {
    pattern(77, 1234)
}

/// The same where that is a symlink: what it leads to.
pub const REPLACED_TARGET: &str = "somewhere else";

/// `link` or `symlink` with "overwrite", where a file, or a symlink
/// (`over_symlink`), is in its place, below
/// `into` (a folder of `dst`). Hard links are to a file in the same folder: it
/// may be a drive of its own.
pub fn replacing(world: &World, symbolic: bool, over_symlink: bool, into: &str) -> Scenario {
    let mut scenario = match symbolic {
        true => symlink(world),
        false => link(world),
    };
    let dest = world.root.join("dst").join(into).join("a.link");
    write_file(&dest, &replaced());
    set_mtime(&dest, T0 - 1000);
    if over_symlink {
        std::fs::remove_file(&dest).unwrap();
        std::os::unix::fs::symlink(REPLACED_TARGET, &dest).unwrap();
    }
    let linked = dest.with_file_name("a.bin");
    write_file(&linked, &pattern(4, 9000));
    let step = &mut scenario.plan.steps[0];
    if let Step::Link { source, .. } = step {
        *source = vp(&linked);
    }
    let (Step::Link { dest: at, .. } | Step::Symlink { link_path: at, .. }) = step else {
        unreachable!()
    };
    *at = vp(&dest);
    scenario.deletable.push(dest);
    scenario.plan.options.default_conflict = ConflictPolicy::Overwrite;
    scenario
}

pub const SET_META_OLD_MODE: u32 = 0o644;
pub const SET_META_NEW_MODE: u32 = 0o600;
pub const SET_META_NEW_MTIME: i64 = 1_500_000_000;

/// chmod + set mtime on an existing file.
pub fn set_meta(world: &World) -> Scenario {
    use std::os::unix::fs::PermissionsExt;
    let target = world.root.join("dst/a.bin");
    write_file(&target, &pattern(6, 5000));
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(SET_META_OLD_MODE)).unwrap();
    set_mtime(&target, T0);
    Scenario::new(
        JobKind::ChangeAttributes,
        vec![Step::SetMeta {
            target: vp(&target),
            patch: MetaPatch {
                mode: Some(SET_META_NEW_MODE),
                modified: Some(Timestamp::new(SET_META_NEW_MTIME, 0)),
                ..MetaPatch::default()
            },
            depends_on: None,
        }],
    )
}

pub const SET_META_RO_OLD_MODE: u32 = 0o600;
pub const SET_META_RO_NEW_MODE: u32 = 0o444;
/// What a read-only mode is applied as while the xattrs go on.
pub const SET_META_RO_TRANSIENT_MODE: u32 = 0o644;
pub const SET_META_RO_XATTR: &str = "user.duet.kept";

/// `SetMeta` making a file read-only and giving it a `user.` xattr: the
/// mode goes on with owner-write first (the kernel refuses a `user.` xattr
/// on a file its owner cannot write), then exactly after the xattr.
pub fn set_meta_read_only_with_xattr(world: &World) -> Scenario {
    use std::os::unix::fs::PermissionsExt;
    let target = world.root.join("dst/a.bin");
    write_file(&target, &pattern(7, 5000));
    std::fs::set_permissions(
        &target,
        std::fs::Permissions::from_mode(SET_META_RO_OLD_MODE),
    )
    .unwrap();
    set_mtime(&target, T0);
    Scenario::new(
        JobKind::ChangeAttributes,
        vec![Step::SetMeta {
            target: vp(&target),
            patch: MetaPatch {
                mode: Some(SET_META_RO_NEW_MODE),
                set_xattrs: std::collections::BTreeMap::from([(
                    SET_META_RO_XATTR.to_string(),
                    b"kept".to_vec(),
                )]),
                ..MetaPatch::default()
            },
            depends_on: None,
        }],
    )
}

/// Removes one file.
pub fn remove_file(world: &World) -> Scenario {
    let target = world.root.join("src/a.bin");
    write_file(&target, &pattern(7, 5000));
    set_mtime(&target, T0);
    write_file(&world.root.join("src/keep.bin"), &pattern(8, 700));
    let mut scenario = Scenario::new(
        JobKind::Delete { permanent: true },
        vec![Step::Remove {
            target: vp(&target),
            mode: RemoveMode::File,
            depends_on: None,
        }],
    );
    scenario.deletable.push(target);
    scenario
}

/// Removes one empty directory.
pub fn remove_empty_dir(world: &World) -> Scenario {
    let target = world.root.join("src/empty");
    std::fs::create_dir_all(&target).unwrap();
    write_file(&world.root.join("src/keep.bin"), &pattern(9, 700));
    let mut scenario = Scenario::new(
        JobKind::Delete { permanent: true },
        vec![Step::Remove {
            target: vp(&target),
            mode: RemoveMode::EmptyDir,
            depends_on: None,
        }],
    );
    scenario.deletable.push(target);
    scenario
}

/// Recursively removes `src/tree` -- nine files in nested directories,
/// plus a symlink pointing *out* of the tree at `outside/precious.bin`,
/// which must survive whatever happens.
pub fn remove_tree(world: &World) -> Scenario {
    let target = world.root.join("src/tree");
    for i in 0..3u64 {
        for j in 0..3u64 {
            write_file(
                &target.join(format!("d{i}/f{j}.bin")),
                &pattern(100 + i * 10 + j, 300),
            );
        }
    }
    let outside = world.root.join("outside");
    write_file(&outside.join("precious.bin"), &pattern(200, 4000));
    std::os::unix::fs::symlink(&outside, target.join("d1/escape")).unwrap();
    write_file(&world.root.join("src/sibling.bin"), &pattern(201, 800));
    let mut scenario = Scenario::new(
        JobKind::Delete { permanent: true },
        vec![Step::Remove {
            target: vp(&target),
            mode: RemoveMode::Recursive,
            depends_on: None,
        }],
    );
    scenario.deletable.push(target);
    scenario
}

/// Verifies `dst/a.bin` against `src/a.bin`. With `matching == false` the
/// destination differs, and a `Remove` of the source gated on the verify
/// follows -- the cross-device move's "never unlink a source whose copy
/// did not verify".
pub fn verify(world: &World, matching: bool) -> Scenario {
    let source = world.root.join("src/a.bin");
    let dest = world.root.join("dst/a.bin");
    let size = 3 * 1024 * 1024 + 5;
    write_file(&source, &pattern(10, size));
    set_mtime(&source, T0);
    write_file(&dest, &pattern(if matching { 10 } else { 11 }, size));
    set_mtime(&dest, T0);
    let mut steps = vec![Step::Verify {
        source: vp(&source),
        dest: vp(&dest),
        algorithm: VerifyAlgorithm::Blake3,
        depends_on: None,
    }];
    if !matching {
        steps.push(Step::Remove {
            target: vp(&source),
            mode: RemoveMode::File,
            depends_on: Some(0),
        });
    }
    Scenario::new(JobKind::Move, steps)
}

/// The trash pair: write `Trash/info/a.bin.trashinfo`, then -- gated on it
/// -- move `src/a.bin` to `Trash/files/a.bin`.
pub fn trash_one(world: &World) -> Scenario {
    let source = world.root.join("src/a.bin");
    write_file(&source, &pattern(12, 6000));
    set_mtime(&source, T0);
    let trash = world.root.join("data/Trash");
    std::fs::create_dir_all(trash.join("info")).unwrap();
    std::fs::create_dir_all(trash.join("files")).unwrap();
    let content = format!(
        "[Trash Info]\nPath={}\nDeletionDate=2026-11-22T12:00:00\n",
        source.display()
    );
    let mut scenario = Scenario::new(
        JobKind::Delete { permanent: false },
        vec![
            Step::WriteTrashInfo {
                info_path: vp(&trash.join("info/a.bin.trashinfo")),
                content,
            },
            Step::Rename {
                source: vp(&source),
                dest: vp(&trash.join("files/a.bin")),
                conflict: None,
                depends_on: Some(0),
            },
        ],
    );
    scenario.deletable.clear();
    scenario
}

/// The symlinks in the source tree, `(path relative to the tree, stored
/// text)`: every shape a copy has to carry as a link and never follow --
/// a relative link to a file, one that climbs out of its directory to a
/// *directory* (which must not be descended into), one that leads
/// nowhere, and an absolute one.
pub fn source_tree_links(src: &Path) -> Vec<(&'static str, String)> {
    vec![
        ("docs/latest", "readme.md".to_string()),
        ("media/all-docs", "../docs".to_string()),
        ("docs/deep/dangling", "../../no/such/file".to_string()),
        (
            "top-link",
            src.join("top.txt").to_str().unwrap().to_string(),
        ),
    ]
}

/// A source tree with everything a copy has to get right: nested
/// directories, an empty directory, files from empty to a few hundred KiB,
/// a hardlinked pair, symlinks ([`source_tree_links`]), distinct modes and
/// pinned mtimes.
pub fn build_source_tree(src: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let files: [(&str, u64, usize, u32); 7] = [
        ("top.txt", 20, 1200, 0o644),
        ("empty.dat", 21, 0, 0o600),
        ("docs/readme.md", 22, 5000, 0o640),
        ("docs/big.bin", 23, 300_000, 0o644),
        ("docs/deep/a.bin", 24, 70_000, 0o755),
        ("docs/deep/b.bin", 25, 9, 0o444),
        ("media/clip.raw", 26, 150_000, 0o644),
    ];
    for (i, (name, seed, len, mode)) in files.iter().enumerate() {
        let path = src.join(name);
        write_file(&path, &pattern(*seed, *len));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(*mode)).unwrap();
        set_mtime(&path, T0 + i as u64 * 60);
    }
    std::fs::hard_link(src.join("docs/readme.md"), src.join("media/readme-link.md")).unwrap();
    std::fs::create_dir_all(src.join("hollow")).unwrap();
    for (name, target) in source_tree_links(src) {
        std::os::unix::fs::symlink(target, src.join(name)).unwrap();
    }
    // Directory mtimes last, deepest first, so pinning one does not
    // disturb another.
    for (i, dir) in ["docs/deep", "docs", "media", "hollow", ""]
        .iter()
        .enumerate()
    {
        set_mtime(&src.join(dir), T0 - 5000 + i as u64 * 60);
    }
}

fn options(verify: bool) -> PlanOptions {
    PlanOptions {
        verify,
        ..PlanOptions::default()
    }
}

/// F5 on a directory: `plan_copy` of the source tree into `dst/`.
pub fn copy_tree(world: &World, verify: bool) -> Scenario {
    let src = world.root.join("src");
    build_source_tree(&src);
    let dst = world.root.join("dst");
    std::fs::create_dir_all(&dst).unwrap();
    let plan = block_on(plan_copy(
        &LocalFs,
        &[vp(&src)],
        &vp(&dst),
        options(verify),
        &CancelToken::new(),
    ))
    .expect("plan_copy");
    assert_links_are_planned(&plan, &src);
    let mut scenario = Scenario::planned(JobKind::Copy, plan);
    scenario
        .carried
        .push(Carried::copied(&src, &dst.join("src")));
    scenario
}

/// F6 of the source tree onto a drive (`unmount::DeviceFs`, mounted at
/// `<far>/duet-mnt`), planned through the drive so its folder is anchored
/// as a mount root.
pub fn move_tree_onto_a_drive(world: &World) -> Scenario {
    let src = world.root.join("src");
    build_source_tree(&src);
    let dst = world.far().join(crate::unmount::MOUNT_MARKER);
    std::fs::create_dir_all(&dst).unwrap();
    let fs = crate::unmount::DeviceFs::new(crate::unmount::Device::Mounted);
    let plan = block_on(plan_move(
        &fs,
        &[vp(&src)],
        &vp(&dst),
        options(false),
        &CancelToken::new(),
    ))
    .expect("plan_move");
    assert!(
        plan.anchors
            .iter()
            .any(|anchor| anchor.path == vp(&dst) && anchor.mount_root),
        "the drive's folder must be anchored as a mount root: {:?}",
        plan.anchors
    );
    let mut scenario = Scenario::planned(JobKind::Move, plan);
    scenario
        .carried
        .push(Carried::moved(&src, &dst.join("src")));
    scenario
}

/// F5 on a directory holding a sparse file (FR-OPS-05): `sparse.img` is
/// 16 MiB long with 8 KiB of data -- a leading 4 KiB run, one at 8 MiB,
/// and a trailing hole -- beside an ordinary dense file. The copy must keep
/// the holes; `model::check_carried_over` compares allocated blocks for
/// the file the fixture declares sparse.
pub fn sparse_copy(world: &World) -> Scenario {
    use std::os::unix::fs::{FileExt, MetadataExt};
    let src = world.root.join("src");
    write_file(&src.join("dense.bin"), &pattern(50, 40_000));
    let image = src.join("sparse.img");
    let len: u64 = 16 * 1024 * 1024;
    {
        let file = std::fs::File::create(&image).unwrap();
        file.set_len(len).unwrap();
        file.write_all_at(&pattern(51, 4096), 0).unwrap();
        file.write_all_at(&pattern(52, 4096), 8 * 1024 * 1024)
            .unwrap();
    }
    // A filesystem that cannot hold a hole would make this fixture test
    // nothing; the suite fails rather than skips.
    let allocated = std::fs::metadata(&image).unwrap().blocks() * 512;
    assert!(
        allocated < len / 2,
        "the world's filesystem allocated {allocated} bytes for a {len}-byte file with 8 KiB \
         of data: it cannot hold the sparse fixture"
    );
    set_mtime(&image, T0);
    set_mtime(&src.join("dense.bin"), T0 + 60);
    let dst = world.root.join("dst");
    std::fs::create_dir_all(&dst).unwrap();
    let plan = block_on(plan_copy(
        &LocalFs,
        &[vp(&src)],
        &vp(&dst),
        options(false),
        &CancelToken::new(),
    ))
    .expect("plan_copy");
    let mut scenario = Scenario::planned(JobKind::Copy, plan);
    scenario.carried.push(Carried {
        sparse: vec![PathBuf::from("sparse.img")],
        ..Carried::copied(&src, &dst.join("src"))
    });
    scenario
}

/// The tree fixtures exist so the sweeps reach the steps a real plan is
/// made of. If the planner stopped planning the links, the sweeps would
/// go on passing over a smaller plan -- so say so here instead.
fn assert_links_are_planned(plan: &Plan, src: &Path) {
    let planned = plan
        .steps
        .iter()
        .filter(|step| matches!(step, Step::Symlink { .. }))
        .count();
    assert_eq!(
        planned,
        source_tree_links(src).len(),
        "every symlink of the source tree must be a Symlink step: {:?}",
        plan.steps
    );
}

/// F6 across filesystems: `plan_move` of the source tree onto the world's
/// second device -- copy, (verify,) then remove each source.
pub fn move_tree_across_devices(world: &World, verify: bool) -> Scenario {
    let src = world.root.join("src");
    build_source_tree(&src);
    let dst = world.far().join("dst");
    std::fs::create_dir_all(&dst).unwrap();
    let plan = block_on(plan_move(
        &LocalFs,
        &[vp(&src)],
        &vp(&dst),
        options(verify),
        &CancelToken::new(),
    ))
    .expect("plan_move");
    assert!(
        plan.steps
            .iter()
            .any(|step| matches!(step, Step::CopyFile { .. } | Step::Reflink { .. })),
        "a cross-device move must plan copies, not renames: {:?}",
        plan.steps
    );
    assert_links_are_planned(&plan, &src);
    let mut scenario = Scenario::planned(JobKind::Move, plan);
    scenario
        .carried
        .push(Carried::moved(&src, &dst.join("src")));
    scenario
}

/// F6 across filesystems on a tree that holds what cannot be moved there:
/// a fifo two levels down and a socket at the top, among ordinary files
/// and a link. Everything else goes; those two stay exactly where they
/// are, with the directories above them, and the job reports all four.
pub fn move_special_tree_across_devices(world: &World) -> Scenario {
    let src = world.root.join("src");
    write_file(&src.join("keep.txt"), &pattern(40, 900));
    write_file(&src.join("sub/b.bin"), &pattern(41, 40_000));
    write_file(&src.join("clean/c.bin"), &pattern(42, 7));
    make_fifo(&src.join("sub/pipe"));
    make_socket(&src.join("sock"));
    std::os::unix::fs::symlink("sub/b.bin", src.join("link")).unwrap();
    for (i, dir) in ["sub", "clean", ""].iter().enumerate() {
        set_mtime(&src.join(dir), T0 - 9000 + i as u64 * 60);
    }
    let dst = world.far().join("dst");
    std::fs::create_dir_all(&dst).unwrap();
    let plan = block_on(plan_move(
        &LocalFs,
        &[vp(&src)],
        &vp(&dst),
        options(false),
        &CancelToken::new(),
    ))
    .expect("plan_move");
    let mut scenario = Scenario::planned(JobKind::Move, plan);
    scenario.carried.push(Carried {
        left_behind: vec![PathBuf::from("sub/pipe"), PathBuf::from("sock")],
        ..Carried::moved(&src, &dst.join("src"))
    });
    scenario.expected_skips = vec![
        src.join("sub/pipe"),
        src.join("sock"),
        // The directories still holding them cannot be removed, and the
        // report says that too.
        src.join("sub"),
        src.clone(),
    ];
    scenario
}

/// A named pipe. `mkfifo(1)`: the suite has no other use for a syscall
/// crate, and coreutils is wherever these tests run.
pub fn make_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo must be runnable");
    assert!(status.success(), "mkfifo {} failed", path.display());
}

/// A socket file: binding creates it, and it outlives the listener.
pub fn make_socket(path: &Path) {
    drop(std::os::unix::net::UnixListener::bind(path).expect("bind a unix socket"));
}

pub const SKIP_REASON: &str =
    "named pipe (fifo): special files are not copied; left out of the copy";

/// One `Step::Skip`: the fifo `src/pipe` is not copied, and the job says
/// so.
pub fn skip_special(world: &World) -> Scenario {
    let pipe = world.root.join("src/pipe");
    std::fs::create_dir_all(world.root.join("src")).unwrap();
    std::fs::create_dir_all(world.root.join("dst")).unwrap();
    make_fifo(&pipe);
    let mut scenario = Scenario::new(
        JobKind::Copy,
        vec![Step::Skip {
            path: vp(&pipe),
            reason: SKIP_REASON.to_string(),
        }],
    );
    scenario.expected_skips = vec![pipe];
    scenario
}

/// [`skip_special`] followed by a `Symlink` -- a job that is *not* over
/// once its `Skip` is journaled.
///
/// With the `Skip` alone the job's last two records are the `Skip`'s
/// `Completion`, which is not awaited (`redo_safe`), and `JobFinished`. The
/// journal writer commits whatever is queued when it wakes, so whether
/// those two share one `write`+`fsync` is a race: a crash point "after the
/// `Completion` is durable" then lands sometimes on an interrupted job and
/// sometimes on a finished one. A step after the `Skip` whose `Intent` *is*
/// awaited removes the race: `JobFinished` cannot be queued until that
/// intent's batch is acknowledged, and the crash point fires before that
/// batch or any later one is acknowledged.
pub fn skip_special_then_symlink(world: &World) -> Scenario {
    let mut scenario = skip_special(world);
    let target = world.root.join("src/a.bin");
    write_file(&target, &pattern(5, 100));
    set_mtime(&target, T0);
    let mut steps = scenario.plan.steps.clone();
    steps.push(Step::Symlink {
        target: target.to_str().unwrap().to_string(),
        link_path: vp(&world.root.join("dst/a.sym")),
        depends_on: None,
    });
    scenario.plan = Plan::new(steps, PlanOptions::default());
    scenario
}

/// F6 within one filesystem: a single rename per source.
pub fn move_tree_same_device(world: &World) -> Scenario {
    let src = world.root.join("src");
    build_source_tree(&src);
    write_file(&world.root.join("loose.bin"), &pattern(30, 2222));
    let dst = world.root.join("dst");
    std::fs::create_dir_all(&dst).unwrap();
    let plan = block_on(plan_move(
        &LocalFs,
        &[vp(&src), vp(&world.root.join("loose.bin"))],
        &vp(&dst),
        options(false),
        &CancelToken::new(),
    ))
    .expect("plan_move");
    let mut scenario = Scenario::planned(JobKind::Move, plan);
    scenario.carried = vec![
        Carried::moved(&src, &dst.join("src")),
        Carried::moved(&world.root.join("loose.bin"), &dst.join("loose.bin")),
    ];
    scenario
}

/// Shift+Del: permanent delete of the source tree and one loose file.
pub fn delete_tree(world: &World) -> Scenario {
    let src = world.root.join("src");
    build_source_tree(&src);
    let loose = world.root.join("loose.bin");
    write_file(&loose, &pattern(31, 2222));
    write_file(&world.root.join("bystander.bin"), &pattern(32, 3333));
    let plan = block_on(plan_delete(
        &LocalFs,
        &[vp(&src), vp(&loose)],
        DeleteMode::Permanent,
        options(false),
        &CancelToken::new(),
    ))
    .expect("plan_delete");
    let mut scenario = Scenario::planned(JobKind::Delete { permanent: true }, plan);
    scenario.deletable = vec![src, loose];
    scenario
}

/// F8: the source tree and one loose file moved to the trash.
pub fn trash_tree(world: &World) -> Scenario {
    let src = world.root.join("src");
    build_source_tree(&src);
    let loose = world.root.join("loose.bin");
    write_file(&loose, &pattern(33, 2222));
    write_file(&world.root.join("bystander.bin"), &pattern(34, 3333));
    let data_home = world.root.join("data");
    std::fs::create_dir_all(&data_home).unwrap();
    let plan = block_on(plan_delete(
        &LocalFs,
        &[vp(&src), vp(&loose)],
        DeleteMode::Trash {
            data_home: vp(&data_home),
        },
        options(false),
        &CancelToken::new(),
    ))
    .expect("plan_delete (trash)");
    Scenario::planned(JobKind::Delete { permanent: false }, plan)
}

/// `count` steps of one atomic kind, for kills at arbitrary instants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StormKind {
    Copy { reflink: bool },
    CreateDir,
    Rename,
    Link,
    RemoveFile,
    RemoveEmptyDir,
}

pub fn storm(world: &World, kind: StormKind, count: usize) -> Scenario {
    let src = world.root.join("src");
    let dst = world.root.join("dst");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    let mut steps = Vec::with_capacity(count);
    let mut deletable = Vec::new();
    for i in 0..count {
        let name = format!("f{i:05}");
        let source = src.join(&name);
        match kind {
            StormKind::Copy { .. }
            | StormKind::Rename
            | StormKind::Link
            | StormKind::RemoveFile => {
                std::fs::write(&source, pattern(1000 + i as u64, 64 + i % 200)).unwrap();
            }
            StormKind::RemoveEmptyDir => std::fs::create_dir(&source).unwrap(),
            StormKind::CreateDir => {}
        }
        steps.push(match kind {
            StormKind::Copy { reflink: false } => Step::CopyFile {
                source: vp(&source),
                dest: vp(&dst.join(&name)),
                size: (64 + i % 200) as u64,
                conflict: None,
            },
            StormKind::Copy { reflink: true } => Step::Reflink {
                source: vp(&source),
                dest: vp(&dst.join(&name)),
                size: (64 + i % 200) as u64,
                conflict: None,
            },
            StormKind::CreateDir => Step::CreateDir {
                dest: vp(&dst.join(&name)),
                mode: None,
            },
            StormKind::Rename => Step::Rename {
                source: vp(&source),
                dest: vp(&dst.join(&name)),
                conflict: None,
                depends_on: None,
            },
            StormKind::Link => Step::Link {
                source: vp(&source),
                dest: vp(&dst.join(&name)),
                original: None,
                depends_on: None,
            },
            StormKind::RemoveFile => Step::Remove {
                target: vp(&source),
                mode: RemoveMode::File,
                depends_on: None,
            },
            StormKind::RemoveEmptyDir => Step::Remove {
                target: vp(&source),
                mode: RemoveMode::EmptyDir,
                depends_on: None,
            },
        });
    }
    let job_kind = match kind {
        StormKind::Copy { .. } => JobKind::Copy,
        StormKind::CreateDir => JobKind::CreateDir,
        StormKind::Rename => JobKind::Move,
        StormKind::Link => JobKind::CreateHardlink,
        StormKind::RemoveFile | StormKind::RemoveEmptyDir => {
            deletable.push(src.clone());
            JobKind::Delete { permanent: true }
        }
    };
    let mut scenario = Scenario::new(job_kind, steps);
    scenario.deletable = deletable;
    scenario
}

/// Where a same-name fixture's items come from and go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameName {
    /// `a/mod.rs`, `b/mod.rs`, `c/mod.rs`: what a Find Files result list
    /// fed to a panel, or the branch view, hands F5/F6.
    Files,
    /// `a/src/`, `b/src/` (with a symlink inside) and a plain file `c/src`.
    Folders,
}

/// F5/F6 of items with the same name from different folders into one,
/// with "overwrite all" as the job's policy -- the case that used to keep
/// one file out of three. `across_devices`: the destination is on the
/// world's second device (a move then copies and removes). Every item must
/// arrive, under its own name for the first and a numbered one for the
/// rest, and nothing may be lost on the way.
pub fn same_name(world: &World, shape: SameName, kind: JobKind, across_devices: bool) -> Scenario {
    let root = &world.root;
    let sources: Vec<PathBuf> = match shape {
        SameName::Files => {
            for (i, dir) in ["a", "b", "c"].iter().enumerate() {
                write_file(
                    &root.join(dir).join("mod.rs"),
                    &pattern(50 + i as u64, 3000 + i * 4000),
                );
                set_mtime(&root.join(dir).join("mod.rs"), T0 + i as u64 * 60);
            }
            ["a", "b", "c"]
                .iter()
                .map(|dir| root.join(dir).join("mod.rs"))
                .collect()
        }
        SameName::Folders => {
            write_file(&root.join("a/src/x.rs"), &pattern(55, 900));
            write_file(&root.join("a/src/y.rs"), &pattern(56, 1900));
            write_file(&root.join("b/src/x.rs"), &pattern(57, 2900));
            write_file(&root.join("b/src/sub/z.rs"), &pattern(58, 3900));
            std::os::unix::fs::symlink("x.rs", root.join("b/src/link")).unwrap();
            write_file(&root.join("c/src"), &pattern(59, 4900));
            for dir in ["a/src", "b/src/sub", "b/src"] {
                set_mtime(&root.join(dir), T0 - 3600);
            }
            ["a/src", "b/src", "c/src"]
                .iter()
                .map(|path| root.join(path))
                .collect()
        }
    };
    let dst = if across_devices {
        world.far().join("dst")
    } else {
        root.join("dst")
    };
    std::fs::create_dir_all(&dst).unwrap();
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let vsources: Vec<_> = sources.iter().map(|source| vp(source)).collect();
    let plan = match kind {
        JobKind::Copy => block_on(plan_copy(
            &LocalFs,
            &vsources,
            &vp(&dst),
            options,
            &CancelToken::new(),
        )),
        JobKind::Move => block_on(plan_move(
            &LocalFs,
            &vsources,
            &vp(&dst),
            options,
            &CancelToken::new(),
        )),
        other => panic!("a same-name fixture is a copy or a move, not {other:?}"),
    }
    .expect("plan the same-name fixture");
    assert_eq!(
        plan.renamed.len(),
        2,
        "two of three items renamed: {plan:?}"
    );
    let names: &[&str] = match shape {
        SameName::Files => &["mod.rs", "mod (2).rs", "mod (3).rs"],
        SameName::Folders => &["src", "src (2)", "src (3)"],
    };
    let mut scenario = Scenario::planned(kind, plan);
    scenario.carried = sources
        .iter()
        .zip(names)
        .map(|(source, name)| {
            if kind == JobKind::Move {
                Carried::moved(source, &dst.join(name))
            } else {
                Carried::copied(source, &dst.join(name))
            }
        })
        .collect();
    scenario
}
