// SPDX-License-Identifier: MIT
//! What is different about a copy out of an archive.
//!
//! - **Order.** Files are read in the order their data lies in
//!   ([`FileSystem::read_locality`]), so that a solid block is unpacked once
//!   ([`arrange`]).
//! - **Passwords.** Files protected by one that is not known are left out and
//!   counted ([`crate::Plan::password_protected`]), rather than fail one by one
//!   when the job runs.
//! - **Owner and mode** are somebody else's ([`patch`], [`folder_mode`]).
//! - **Symlinks** may lead anywhere: only those that cannot lead out of what is
//!   copied are made ([`Links`]).
//! - **The archive itself** may be where one of its members is to go
//!   ([`refuse_over_containers`]).

use std::collections::{HashMap, HashSet};

use duet_types::{EntryKind, ErrorKind, MetaPatch, Metadata, MountId, VPath, VfsError};
use duet_vfs::FileSystem;

use super::{CancelToken, PlannerError, is_another, is_listed, numbers, same_inode};
use crate::step::Step;

/// How the reason of a [`Step::Skip`] for a file whose password is not known
/// begins: [`crate::Plan::password_protected`] counts by it, also in a plan read
/// back from a journal.
pub(crate) const PASSWORD_PROTECTED: &str = "password-protected";

/// So many files, before any that it opens, that the known password does not open,
/// and it is taken for the wrong one for the rest too. After as many that fail in another way
/// the rest is left to the job. (Each try can cost a key derivation.)
const TRIES: u32 = 16;

/// The mode a new file or folder gets from an archive: what is recorded there,
/// as far as the umask lets a new entry have it, and never setuid, setgid or
/// sticky. The user can always enter and list a folder: else what is in it could
/// not be set right, flushed or found again.
fn mode_under(umask: u32, meta: &Metadata) -> u32 {
    let (plain, least) = if meta.is_dir() {
        (0o777, 0o500)
    } else {
        (0o666, 0)
    };
    meta.mode.unwrap_or(plain) & 0o777 & !umask | least
}

/// The mode a folder is made with: its own, but such that it can be filled. A
/// read-only one is made so by the `SetMeta` after its last file.
pub(super) fn folder_mode(umask: u32, meta: &Metadata) -> u32 {
    mode_under(umask, meta) | 0o700
}

/// In place of [`super::metadata_to_patch`]: no owner, attributes or label.
pub(super) fn patch(umask: u32, meta: &Metadata) -> MetaPatch {
    MetaPatch {
        mode: Some(mode_under(umask, meta)),
        modified: meta.modified,
        ..MetaPatch::default()
    }
}

/// `steps` in the order they are to run in, and where each one is there.
pub(super) struct Arranged {
    pub(super) steps: Vec<Step>,
    /// By the old index; `None`: nothing moved.
    now_at: Option<Vec<Option<u32>>>,
    pub(super) skipped: Vec<Step>,
}

impl Arranged {
    /// Where the step is that was number `step`. `None`: left out, see
    /// `skipped`.
    pub(super) fn now_at(&self, step: u32) -> Option<u32> {
        match &self.now_at {
            Some(now_at) => now_at[step as usize],
            None => Some(step),
        }
    }

    pub(super) fn is_as_it_was(&self) -> bool {
        self.now_at.is_none()
    }
}

/// Puts the files of `steps` (folders and files only) in the order of their
/// data, behind all folders, and leaves out those whose password is not known.
/// Where neither matters, as for local files (and there can be millions), this
/// takes no memory and nothing moves.
pub(super) async fn arrange(
    fs: &dyn FileSystem,
    steps: Vec<Step>,
    cancel: &CancelToken,
) -> Result<Arranged, PlannerError> {
    let mut protected = false;
    let mut ordered = false;
    for (i, step) in steps.iter().enumerate() {
        if i % 1024 == 0 && cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
        if let Step::CopyFile { source, .. } = step {
            ordered |= fs.read_locality(source).is_some();
            protected |= fs.content_traits(source).encrypted;
        }
    }
    if !ordered && !protected {
        return Ok(Arranged {
            steps,
            now_at: None,
            skipped: Vec::new(),
        });
    }
    let mut mounts: HashMap<MountId, usize> = HashMap::new();
    let mut files: Vec<(usize, u64, usize)> = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        if i % 1024 == 0 && cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
        let Step::CopyFile { source, .. } = step else {
            continue;
        };
        // Two mounts' places do not compare: one after the other.
        let mount = match mounts.get(source.mount()) {
            Some(mount) => *mount,
            None => {
                let next = mounts.len();
                mounts.insert(source.mount().clone(), next);
                next
            }
        };
        let place = fs.read_locality(source);
        files.push((mount, place.unwrap_or(u64::MAX), i));
    }
    let mut order: Vec<usize> = (0..steps.len()).collect();
    if ordered {
        files.sort_unstable();
        order.retain(|&i| !matches!(steps[i], Step::CopyFile { .. }));
        order.extend(files.iter().map(|&(_, _, i)| i));
    }
    let mut skipped = Vec::new();
    let mut now_at = vec![None; steps.len()];
    let mut steps: Vec<Option<Step>> = steps.into_iter().map(Some).collect();
    let mut arranged = Vec::with_capacity(steps.len());
    let mut passwords = Passwords::default();
    for i in order {
        let Some(step) = steps[i].take() else {
            continue;
        };
        if protected
            && let Step::CopyFile { source, .. } = &step
            && fs.content_traits(source).encrypted
        {
            if cancel.is_cancelled() {
                return Err(PlannerError::Cancelled);
            }
            if let Some(why) = passwords.missing(fs, source).await {
                skipped.push(left_out(source, why));
                continue;
            }
        }
        now_at[i] = Some(arranged.len() as u32);
        arranged.push(step);
    }
    Ok(Arranged {
        steps: arranged,
        now_at: Some(now_at),
        skipped,
    })
}

/// Instead of the copy of `source`, which cannot be read ([`Passwords::missing`]).
pub(crate) fn left_out(source: &VPath, why: &str) -> Step {
    Step::Skip {
        path: source.clone(),
        reason: format!("{PASSWORD_PROTECTED}: {why}; left out of the copy"),
    }
}

/// The same of one whose copy an interrupted job seems to have made.
pub(crate) fn unchecked(source: &VPath, why: &str) -> Step {
    Step::Skip {
        path: source.clone(),
        reason: format!(
            "{PASSWORD_PROTECTED}: {why}; the copy is there, but it could not be checked"
        ),
    }
}

/// What is known of the passwords of the archives.
#[derive(Default)]
pub(crate) struct Passwords(HashMap<MountId, Password>);

#[derive(Clone, Copy)]
enum Password {
    /// It opened a file: the rest is copied, or fails by itself.
    Known,
    Missing,
    /// It did not open so many files, and so many more could not be opened for
    /// another reason.
    Tried {
        wrong: u32,
        other: u32,
    },
}

impl Passwords {
    /// Why the protected file `source` cannot be read, if so. Opens it unless
    /// the answer is known: that asks nobody, and unpacks no more than a format
    /// needs to tell a wrong password (7z: the beginning of a block).
    pub(crate) async fn missing(
        &mut self,
        fs: &dyn FileSystem,
        source: &VPath,
    ) -> Option<&'static str> {
        const MISSING: &str = "its password is not known";
        const WRONG: &str = "the password that was given does not open it";
        let (wrong, other) = match self.0.get(source.mount()) {
            Some(Password::Known) => return None,
            Some(Password::Missing) => return Some(MISSING),
            Some(Password::Tried { wrong: TRIES.., .. }) => return Some(WRONG),
            Some(Password::Tried { other: TRIES.., .. }) => return None,
            Some(Password::Tried { wrong, other }) => (*wrong, *other),
            None => (0, 0),
        };
        let (now, why) = match fs.open_read(source).await {
            Ok(_) => (Password::Known, None),
            Err(e) => match e.kind() {
                ErrorKind::NeedsPassword => (Password::Missing, Some(MISSING)),
                ErrorKind::BadPassword => {
                    let wrong = wrong + 1;
                    (Password::Tried { wrong, other }, Some(WRONG))
                }
                // No matter of passwords: the job reports it.
                _ => {
                    let other = other + 1;
                    (Password::Tried { wrong, other }, None)
                }
            },
        };
        self.0.insert(source.mount().clone(), now);
        why
    }
}

/// Which symlinks a job may make: those that cannot lead out of what it copies.
///
/// None is followed to find out. What is on the way there when the link is used
/// may not be what the archive has: a name in other case, a folder that was at
/// the destination before, or a second archive's file in its place. So a target
/// is taken by its text, and only if the text decides: it goes up first, then
/// only down. (`a/../b` is `b` only as long as `a` is no link.) Each link that
/// is made leads down from a folder above itself, and so then do several in a
/// row.
///
/// A link the user already has at the destination is another matter: one of the
/// archive's that leads to its name leads on through it, wherever the user had it
/// lead. Nothing is written there.
pub(super) struct Links<'a> {
    dest_dir: &'a VPath,
    /// The names the job puts into the destination folder.
    top_level: HashSet<&'a str>,
}

impl<'a> Links<'a> {
    pub(super) fn new(dest_dir: &'a VPath, top_level: impl Iterator<Item = &'a VPath>) -> Self {
        Links {
            dest_dir,
            top_level: top_level.filter_map(|p| p.inner().file_name()).collect(),
        }
    }

    /// How many folders of the copy `link_path` is in; `None` if it is not
    /// below the destination.
    fn folders_above(&self, link_path: &VPath) -> Option<usize> {
        if link_path.mount() != self.dest_dir.mount() {
            return None;
        }
        let top = self.dest_dir.inner().as_str().trim_end_matches('/');
        let below = link_path.inner().as_str().strip_prefix(top)?;
        Some(below.strip_prefix('/')?.matches('/').count())
    }

    /// Whether the link `link_path` can only lead to something the job makes,
    /// or at least to a place within it.
    pub(super) fn stays_inside(&self, link_path: &VPath, target: &str) -> bool {
        let Some(mut above) = self.folders_above(link_path) else {
            return false;
        };
        if target.starts_with('/') {
            return false;
        }
        let mut down = false;
        for name in target.split('/').filter(|n| !matches!(*n, "" | ".")) {
            if name == ".." {
                if down || above == 0 {
                    return false;
                }
                above -= 1;
            } else {
                // From the destination folder: to what is the job's own.
                if !down && above == 0 && !self.top_level.contains(name) {
                    return false;
                }
                down = true;
            }
        }
        down || above > 0
    }
}

/// The files the archives of `sources` are, and those around them, innermost
/// first.
pub(crate) fn containers(sources: &[VPath]) -> Vec<&VPath> {
    let mounts: HashSet<&MountId> = sources.iter().map(VPath::mount).collect();
    let mut found = Vec::new();
    for mut mount in mounts {
        while let Some(container) = mount.parent() {
            if !found.contains(&container) {
                found.push(container);
            }
            mount = container.mount();
        }
    }
    found
}

/// Refuses a job that would put one of its `steps`' entries in the place of an
/// archive it reads from ([`containers`]): once it is replaced, the rest is lost.
/// The name decides nothing: it can be written in other case, below a link or a
/// bind mount, or be another hard link.
pub(super) async fn refuse_over_containers(
    fs: &dyn FileSystem,
    sources: &[VPath],
    dest_dir: &VPath,
    steps: &[Step],
    cancel: &CancelToken,
) -> Result<(), PlannerError> {
    // Each as itself and, if that is a symlink, as the file it leads to. (One
    // within another archive is no destination, and one that is gone cannot be
    // replaced.)
    let mut files: Vec<(&VPath, bool, Metadata)> = Vec::new();
    for container in containers(sources) {
        if container.mount() != dest_dir.mount() {
            continue;
        }
        for follow in [false, true] {
            match fs.stat(container, follow).await {
                Ok(meta) => {
                    let is_link = meta.kind == EntryKind::Symlink;
                    files.push((container, follow, meta));
                    if !is_link {
                        break;
                    }
                }
                Err(e) if nothing_there(&e) => break,
                Err(e) => return Err(PlannerError::Vfs(e)),
            }
        }
    }
    if files.is_empty() {
        return Ok(());
    }
    // Folders that are not there yet: nor is anything in them.
    let mut missing: HashSet<VPath> = HashSet::new();
    for step in steps {
        let Some(dest) = step.written_path() else {
            continue;
        };
        if cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
        let is_folder = matches!(step, Step::CreateDir { .. });
        if dest.parent().is_some_and(|dir| missing.contains(&dir)) {
            if is_folder {
                missing.insert(dest.clone());
            }
            continue;
        }
        let there = match fs.stat(dest, false).await {
            Ok(there) => there,
            Err(e) if nothing_there(&e) => {
                if is_folder {
                    missing.insert(dest.clone());
                }
                continue;
            }
            // Whether it is the archive cannot be told.
            Err(e) => return Err(PlannerError::Vfs(e)),
        };
        if there.is_dir() {
            continue;
        }
        for (file, follow, meta) in &files {
            if is_container(fs, (file, meta, *follow), dest, &there).await {
                return Err(PlannerError::OverItsArchive {
                    archive: Box::new((*file).clone()),
                    dest: Box::new(dest.clone()),
                });
            }
        }
    }
    Ok(())
}

/// Whether a `stat` that failed so says that nothing at that path can be
/// replaced: there is nothing, a file is where one of its folders would be, a
/// folder cannot be entered, or the name is no possible one. What is wrong with
/// that item the job reports, and the others are copied.
fn nothing_there(e: &VfsError) -> bool {
    use ErrorKind::{Conflict, NotFound, Permission};
    let source = std::error::Error::source(e).and_then(|e| e.downcast_ref::<std::io::Error>());
    matches!(e.kind(), NotFound | Conflict | Permission)
        || matches!(
            source.and_then(std::io::Error::raw_os_error),
            Some(libc::ENAMETOOLONG | libc::ELOOP)
        )
}

/// Whether `dest`, which looks like `there`, is the archive `file`.
async fn is_container(
    fs: &dyn FileSystem,
    (file, meta, follow): (&VPath, &Metadata, bool),
    dest: &VPath,
    there: &Metadata,
) -> bool {
    if file == dest {
        return true;
    }
    if follow && there.kind == EntryKind::Symlink {
        // A link to it: replacing that harms nothing.
        return false;
    }
    let names = file.inner().file_name().zip(dest.inner().file_name());
    let alike = names.is_some_and(|(a, b)| simplified(a) == simplified(b));
    match same_inode(numbers(meta), numbers(there)) {
        Some(true) => true,
        // Two numbers are two files, unless a file gets another one now and then
        // (FAT).
        Some(false) => !is_another(fs, (file, meta), dest, follow).await,
        // The drive does not number its files. One name written in two ways is
        // two files only if the folder lists both.
        None => {
            let folders = file.parent().zip(dest.parent());
            // (Or a short name, `ARCHIV~1.ZIP`, which no folder lists. One that
            // cannot be looked up may be one.)
            let same_look = (meta.size, meta.modified) == (there.size, there.modified);
            (alike || same_look && is_listed(fs, dest).await != Some(true))
                && folders.and_then(|(a, b)| duet_vfs::local::same_folder(&a, &b)) != Some(false)
                && !(is_listed(fs, file).await == Some(true)
                    && is_listed(fs, dest).await == Some(true)
                    && file.inner().file_name() != dest.inner().file_name())
        }
    }
}

/// `name` as a drive may see it that ignores case, and dots and spaces at the
/// end (FAT).
fn simplified(name: &str) -> String {
    name.trim_end_matches(['.', ' ']).to_lowercase()
}

/// A move would have to delete from the archive.
pub(crate) fn refuse_move_out(sources: &[VPath]) -> Result<(), PlannerError> {
    match sources
        .iter()
        .find(|source| source.mount().parent().is_some())
    {
        None => Ok(()),
        Some(source) => Err(PlannerError::Vfs(Box::new(
            VfsError::new(
                ErrorKind::Fatal,
                "files can't be moved out of an archive; copy them instead",
            )
            .with_path(source.clone()),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use duet_types::UnixPathBuf;

    use super::*;

    fn p(s: &str) -> VPath {
        VPath::local(UnixPathBuf::new(s).unwrap())
    }

    /// Whether the link at `at` (below `/d`) to `target` stays inside.
    fn inside(top_level: &[&str], at: &str, target: &str) -> bool {
        let dest = p("/d");
        let tops: Vec<VPath> = top_level.iter().map(|t| dest.join(t).unwrap()).collect();
        Links::new(&dest, tops.iter()).stays_inside(&p(&format!("/d/{at}")), target)
    }

    #[test]
    fn a_link_goes_up_first_and_then_down_to_what_is_copied() {
        for (target, stays) in [
            ("x", true),
            ("nothing/there", true),
            ("./x//y/", true),
            ("..", true),
            ("../b", true),
            (".././/../top/b", true),
            ("../../other/b", true),
            ("/etc/passwd", false),
            ("//d/top", false),
            ("../..", false),
            ("../../..", false),
            ("../../../d/top", false),
            // Next to what is copied.
            ("../../beside", false),
            ("../../beside/../top", false),
            ("../../Top", false),
            // Up again: from where depends on what `x` is then.
            ("x/..", false),
            ("x/../y", false),
            ("../x/./../y", false),
        ] {
            let got = inside(&["top", "other"], "top/a/l", target);
            assert_eq!(got, stays, "{target}");
        }
        assert!(inside(&["l", "x"], "l", "x"));
        assert!(!inside(&["l"], "l", "x"));
        assert!(!inside(&["l"], "l", "."));
        assert!(!inside(&["l"], "l", "../d/l"));
        // The root as the destination, and a link that is not in it.
        let (root, tops) = (p("/"), [p("/t")]);
        let links = Links::new(&root, tops.iter());
        assert!(links.stays_inside(&p("/t/l"), "../t/x"));
        assert!(!links.stays_inside(&p("/t/l"), "../etc"));
        let (dest, tops) = (p("/d"), [p("/d/t")]);
        assert!(!Links::new(&dest, tops.iter()).stays_inside(&p("/dd/t/l"), "x"));
    }

    /// A tiny archive can have so many. (Following them took minutes.)
    #[test]
    fn many_links_to_a_long_one_take_no_time() {
        let dest = p("/d");
        let tops = [p("/d/t")];
        let links = Links::new(&dest, tops.iter());
        let long = "a/".repeat(2000);
        let deep = p(&format!("/d/t/{long}l"));
        let began = std::time::Instant::now();
        assert!(links.stays_inside(&p("/d/t/long"), &long));
        for i in 0..100_000 {
            assert!(links.stays_inside(&p(&format!("/d/t/{i}")), "long"));
        }
        for _ in 0..10_000 {
            assert!(links.stays_inside(&deep, "../long"));
        }
        assert!(began.elapsed().as_secs() < 30, "{:?}", began.elapsed());
    }

    /// Local files, of which there can be millions, stay as they were planned.
    #[tokio::test]
    async fn what_needs_no_order_is_not_arranged() {
        let copy = |name: &str| Step::CopyFile {
            source: p(name),
            dest: p("/d/x"),
            size: 1,
            conflict: None,
        };
        let steps = vec![copy("/b"), copy("/a")];
        let fs = duet_vfs::LocalFs;
        let got = arrange(&fs, steps.clone(), &CancelToken::new()).await;
        let got = got.unwrap();
        assert!(got.is_as_it_was());
        assert_eq!(got.steps, steps);
        assert_eq!((got.now_at(1), got.skipped.len()), (Some(1), 0));
    }

    #[test]
    fn a_mode_from_an_archive_is_what_the_umask_leaves_of_it() {
        let mut file = Metadata::minimal(EntryKind::File);
        let mut dir = Metadata::minimal(EntryKind::Directory);
        assert_eq!(patch(0o022, &file).mode, Some(0o644));
        assert_eq!(patch(0o022, &dir).mode, Some(0o755));
        file.mode = Some(0o104_777);
        file.uid = Some(0);
        file.gid = Some(0);
        let got = patch(0o027, &file);
        assert_eq!((got.mode, got.uid, got.gid), (Some(0o750), None, None));
        dir.mode = Some(0o1555);
        assert_eq!(patch(0o022, &dir).mode, Some(0o555));
        assert_eq!(folder_mode(0o022, &dir), 0o755);
        assert_eq!(folder_mode(0o777, &dir), 0o700);
        dir.mode = Some(0);
        file.mode = Some(0);
        assert_eq!(patch(0o022, &dir).mode, Some(0o500));
        assert_eq!(patch(0o022, &file).mode, Some(0));
    }
}
