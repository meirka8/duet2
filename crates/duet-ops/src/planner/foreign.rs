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
//! - **Symlinks** may lead anywhere: only those that stay within what is copied
//!   are made ([`Links`]).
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

/// So many files in a row that the known password does not open, and it is taken
/// for the wrong one for the rest too. (Each try can cost a key derivation.)
const WRONG_PASSWORDS: u32 = 16;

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
    /// By the old index. `None`: left out, see `skipped`.
    pub(super) now_at: Vec<Option<u32>>,
    pub(super) skipped: Vec<Step>,
}

/// Puts the files of `steps` (folders and files only) in the order of their
/// data, behind all folders, and leaves out those whose password is not known. Where order does not matter, as for
/// local files, nothing moves.
pub(super) async fn arrange(
    fs: &dyn FileSystem,
    steps: Vec<Step>,
    cancel: &CancelToken,
) -> Result<Arranged, PlannerError> {
    let mut mounts: HashMap<MountId, usize> = HashMap::new();
    let mut files: Vec<(usize, u64, usize)> = Vec::new();
    let mut protected = false;
    let mut ordered = false;
    for (i, step) in steps.iter().enumerate() {
        let Step::CopyFile { source, .. } = step else {
            continue;
        };
        if i % 1024 == 0 && cancel.is_cancelled() {
            return Err(PlannerError::Cancelled);
        }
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
        ordered |= place.is_some();
        protected |= fs.content_traits(source).encrypted;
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
                skipped.push(Step::Skip {
                    path: source.clone(),
                    reason: format!("{PASSWORD_PROTECTED}: {why}; left out of the copy"),
                });
                continue;
            }
        }
        now_at[i] = Some(arranged.len() as u32);
        arranged.push(step);
    }
    Ok(Arranged {
        steps: arranged,
        now_at,
        skipped,
    })
}

/// What is known of the passwords of the archives.
#[derive(Default)]
struct Passwords(HashMap<MountId, Password>);

#[derive(Clone, Copy)]
enum Password {
    /// It opened a file: the rest is copied, or fails by itself.
    Known,
    Missing,
    /// It did not open the last so many files.
    Wrong(u32),
}

impl Passwords {
    /// Why the protected file `source` cannot be read, if so. Opens it (which
    /// asks nobody, and unpacks nothing) unless the answer is known.
    async fn missing(&mut self, fs: &dyn FileSystem, source: &VPath) -> Option<&'static str> {
        const MISSING: &str = "its password is not known";
        const WRONG: &str = "the password that was given does not open it";
        let tried = match self.0.get(source.mount()) {
            Some(Password::Known) => return None,
            Some(Password::Missing) => return Some(MISSING),
            Some(Password::Wrong(n)) if *n >= WRONG_PASSWORDS => return Some(WRONG),
            Some(Password::Wrong(n)) => *n,
            None => 0,
        };
        let (now, why) = match fs.open_read(source).await {
            Ok(_) => (Password::Known, None),
            Err(e) => match e.kind() {
                ErrorKind::NeedsPassword => (Password::Missing, Some(MISSING)),
                ErrorKind::BadPassword => (Password::Wrong(tried + 1), Some(WRONG)),
                // No matter of passwords: the job reports it.
                _ => return None,
            },
        };
        self.0.insert(source.mount().clone(), now);
        why
    }
}

/// So many components are followed to find where a link leads. The kernel gives
/// up after 40 links, and a longer path is no honest one.
const LINK_STEPS: usize = 256;

/// The symlinks a job makes, to see where one of them leads once all are there.
///
/// Step by step, as the kernel does it: `l -> a/m/../..` looks harmless, unless
/// `a/m` is a link itself.
pub(super) struct Links<'a> {
    dest_dir: &'a VPath,
    /// The names the job puts into the destination folder.
    top_level: HashSet<&'a str>,
    /// By path below the destination in lower case: a drive may take two names
    /// for one. Each with its path as it is.
    by_path: HashMap<String, Vec<(String, &'a str)>>,
}

impl<'a> Links<'a> {
    pub(super) fn new(
        dest_dir: &'a VPath,
        top_level: impl Iterator<Item = &'a VPath>,
        links: impl Iterator<Item = &'a Step>,
    ) -> Self {
        let mut this = Links {
            dest_dir,
            top_level: top_level.filter_map(|p| p.inner().file_name()).collect(),
            by_path: HashMap::new(),
        };
        for step in links {
            if let Step::Symlink {
                target, link_path, ..
            } = step
                && let Some(at) = this.below_destination(link_path)
            {
                let at = at.join("/");
                let same = this.by_path.entry(at.to_lowercase()).or_default();
                same.push((at, target));
            }
        }
        this
    }

    /// The names on the way from the destination folder to `path`.
    fn below_destination(&self, path: &VPath) -> Option<Vec<String>> {
        let mut names = Vec::new();
        let mut at = path.clone();
        while at != *self.dest_dir {
            names.push(at.inner().file_name()?.to_string());
            at = at.parent()?;
        }
        names.reverse();
        Some(names)
    }

    fn target_at(&self, path: &str) -> Option<&'a str> {
        let same = self.by_path.get(&path.to_lowercase())?;
        let exact = same.iter().find(|(at, _)| at == path);
        exact.or(same.first()).map(|(_, target)| *target)
    }

    /// Whether the link `link_path` leads to something the job makes, or at
    /// least to a place within it.
    pub(super) fn stays_inside<'b>(&self, link_path: &VPath, target: &'b str) -> bool
    where
        'a: 'b,
    {
        let Some(mut at) = self.below_destination(link_path) else {
            return false;
        };
        at.pop();
        // What is still to follow, the next name last.
        let mut todo: Vec<&'b str> = Vec::new();
        let follow = |target: &'b str, todo: &mut Vec<&'b str>| {
            todo.extend(target.split('/').rev());
            !target.starts_with('/')
        };
        if !follow(target, &mut todo) {
            return false;
        }
        for _ in 0..LINK_STEPS {
            match todo.pop() {
                None => return !at.is_empty(),
                Some("" | ".") => {}
                Some("..") => {
                    if at.pop().is_none() {
                        return false;
                    }
                }
                Some(name) => {
                    if at.is_empty() && !self.top_level.contains(name) {
                        return false;
                    }
                    at.push(name.to_string());
                    if let Some(target) = self.target_at(&at.join("/")) {
                        at.pop();
                        if !follow(target, &mut todo) {
                            return false;
                        }
                    }
                }
            }
        }
        false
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
            alike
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

    /// For each of `links` (path below `/d`, target), whether it stays inside.
    fn inside(top_level: &[&str], links: &[(&str, &str)]) -> Vec<bool> {
        let dest = p("/d");
        let tops: Vec<VPath> = top_level.iter().map(|t| dest.join(t).unwrap()).collect();
        let steps: Vec<Step> = links
            .iter()
            .map(|(at, target)| Step::Symlink {
                target: target.to_string(),
                link_path: p(&format!("/d/{at}")),
                depends_on: None,
            })
            .collect();
        let all = Links::new(&dest, tops.iter(), steps.iter());
        links
            .iter()
            .map(|(at, target)| all.stays_inside(&p(&format!("/d/{at}")), target))
            .collect()
    }

    #[test]
    fn a_link_is_followed_name_by_name() {
        for (target, stays) in [
            ("x", true),
            ("nothing/there", true),
            ("./x//y/", true),
            ("..", true),
            ("../b", true),
            ("../../top/b", true),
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
        ] {
            let got = inside(&["top", "other"], &[("top/a/l", target)]);
            assert_eq!(got, [stays], "{target}");
        }
        assert_eq!(inside(&["l", "x"], &[("l", "x")]), [true]);
        assert_eq!(inside(&["l"], &[("l", "x")]), [false]);
        assert_eq!(inside(&["l"], &[("l", ".")]), [false]);
    }

    #[test]
    fn links_through_links_count_as_where_they_lead() {
        // Taken by its text alone, `l2` is `t/a`.
        let links = [("t/a/b/l1", "../.."), ("t/l2", "a/b/l1/..")];
        assert_eq!(inside(&["t"], &links), [true, false]);
        // Written in other case, which a drive may not mind.
        let links = [("t/a/b/L1", "../.."), ("t/l2", "A/b/l1/..")];
        assert_eq!(inside(&["t"], &links), [true, false]);
        // Through one that is absolute, whichever comes first.
        let links = [("t/l2", "l1/x"), ("t/l1", "/etc"), ("t/l3", "l2")];
        assert_eq!(inside(&["t"], &links), [false, false, false]);
        // The name of the link itself is no detour.
        let links = [("t/l", "l/../../x"), ("t/m", "m")];
        assert_eq!(inside(&["t"], &links), [false, false]);
        // One that stays, over two others.
        let links = [("t/a", "b/c"), ("t/b", "d"), ("t/d/c", "../e")];
        assert_eq!(inside(&["t"], &links), [true, true, true]);
        let long = "a/../".repeat(200);
        assert_eq!(inside(&["t"], &[("t/l", &long)]), [false]);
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
