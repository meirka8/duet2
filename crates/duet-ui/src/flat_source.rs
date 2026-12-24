//! Operations on a flat listing -- a branch view (T-6.1.13) or fed search
//! results (T-5.3.7) -- whose entries are named by a path *below* the
//! panel's folder (`sub/dir/file.txt`).
//!
//! Two things differ from an ordinary listing:
//!
//! - **The folders between the panel's folder and an entry can change
//!   after listing.** If `sub` is replaced by a symlink to `/elsewhere`,
//!   `root/sub/file.txt` names `/elsewhere/file.txt`, and the job's
//!   path-based syscalls follow it. [`check_beneath`] runs (off the UI
//!   thread) right before an operation is planned and refuses it when any
//!   such folder is now a symlink or not a folder. This narrows the window
//!   to the time between the check and planning; from then on the job
//!   itself refuses, at each system call, to reach an entry through such
//!   a folder ([`confine_plan`]: the plan's source root is the panel's
//!   folder, and `duet-vfs` resolves beneath it with
//!   `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`).
//! - **The dialogs say what is being acted on**: how many folders the
//!   items come from, the first few relative paths, and that a branch view
//!   still listing only includes what it has listed so far
//!   ([`scope_lines`], [`STILL_LISTING`]).

use std::collections::{BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};

use duet_types::VPath;
use duet_vfs::local::local_path;

use crate::file_table::FileTable;

/// What a dialog shows when a branch view has not finished listing.
pub(crate) const STILL_LISTING: &str = "Still listing: only the files listed so far are included.";

/// A flat listing's folder, and whether it is still being listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlatSource {
    pub(crate) root: PathBuf,
    pub(crate) still_listing: bool,
}

impl FlatSource {
    /// `Some` when `table` shows a flat listing of a folder on disk.
    pub(crate) fn of(table: &FileTable) -> Option<Self> {
        table.fed_listing()?;
        Some(FlatSource {
            root: table.local_dir()?.to_path_buf(),
            still_listing: table.is_branch_listing(),
        })
    }
}

/// Refuses an operation on `targets` when a folder between `root` and a
/// target is now a symlink or no longer a folder (see the module
/// documentation), or when a target is not below `root` at all. Blocking
/// (`lstat` per folder, each checked once): call it off the UI thread.
///
/// # Errors
/// The message to show, naming the target and the folder.
pub(crate) fn check_beneath(root: &Path, targets: &[VPath]) -> Result<(), String> {
    let mut checked: HashSet<PathBuf> = HashSet::new();
    for target in targets {
        let path = local_path(target).map_err(|e| format!("{target}: {}", e.message()))?;
        let outside = || {
            format!(
                "\u{201c}{}\u{201d} is not inside the listed folder. Nothing was changed.",
                path.display()
            )
        };
        let Ok(rel) = path.strip_prefix(root) else {
            return Err(outside());
        };
        let mut dir = root.to_path_buf();
        let parts: Vec<Component<'_>> = rel.components().collect();
        if parts.iter().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(outside());
        }
        let Some((_, folders)) = parts.split_last() else {
            return Err(outside());
        };
        for part in folders {
            dir.push(part.as_os_str());
            if !checked.insert(dir.clone()) {
                continue;
            }
            let moved = match std::fs::symlink_metadata(&dir) {
                Ok(meta) => meta.file_type().is_symlink() || !meta.is_dir(),
                Err(_) => true,
            };
            if moved {
                let folder = dir.strip_prefix(root).unwrap_or(&dir).display().to_string();
                let item = rel.display().to_string();
                return Err(format!(
                    "\u{201c}{folder}\u{201d} was replaced or removed after listing, so \
                     \u{201c}{item}\u{201d} may not be the file you saw. Nothing was changed. \
                     Close this dialog and press F2 to list again."
                ));
            }
        }
    }
    Ok(())
}

/// [`check_beneath`] for an optional flat source, on a blocking thread.
pub(crate) async fn check_flat(flat: Option<FlatSource>, targets: &[VPath]) -> Result<(), String> {
    let Some(flat) = flat else {
        return Ok(());
    };
    let targets = targets.to_vec();
    tokio::task::spawn_blocking(move || check_beneath(&flat.root, &targets))
        .await
        .unwrap_or_else(|e| Err(format!("the check before the operation failed: {e}")))
}

/// Says `plan`'s sources were listed from `flat`'s folder, when there is
/// one: the job then refuses, at each system call, to reach a source
/// through a folder below it that has become a symlink since
/// (`duet_ops::Plan::list_sources_from`). [`check_flat`] refuses the
/// operation up front; this covers the time until the job's steps run.
/// The folder is recorded as it is now (`Plan::record_root_identities`),
/// so a panel folder replaced while the job waits fails it too. Does I/O:
/// call it on the core runtime.
pub(crate) async fn confine_plan(
    flat: Option<&FlatSource>,
    plan: &mut duet_ops::Plan,
    fs: &dyn duet_vfs::FileSystem,
) {
    let Some(root) = flat
        .and_then(|flat| flat.root.to_str())
        .and_then(|root| duet_types::UnixPathBuf::new(root).ok())
    else {
        return;
    };
    plan.list_sources_from(&VPath::local(root));
    plan.record_root_identities(fs).await;
}

/// The relative paths of `targets` below `root`, in order.
fn relative_paths(root: &Path, targets: &[VPath]) -> Vec<String> {
    targets
        .iter()
        .map(|t| {
            // Only shown; a path of another mount is shown whole.
            local_path(t).map_or_else(
                |_| t.to_string(),
                |path| {
                    path.strip_prefix(root)
                        .unwrap_or(&path)
                        .display()
                        .to_string()
                },
            )
        })
        .collect()
}

/// How many paths to name before "and N more".
const NAMED: usize = 5;

/// The lines a confirmation adds for a flat listing: where the items come
/// from ("from 12 folders below “src”") and the first few relative paths,
/// then "and N more". Empty for a single target -- the title names it
/// ([`single_name`]). One whole message per line, ready for Fluent.
pub(crate) fn scope_lines(root: &Path, targets: &[VPath]) -> Vec<String> {
    if targets.len() < 2 {
        return Vec::new();
    }
    let rels = relative_paths(root, targets);
    let folders: BTreeSet<&str> = rels
        .iter()
        .map(|r| r.rsplit_once('/').map_or("", |(dir, _)| dir))
        .collect();
    let base = root.file_name().map_or_else(
        || root.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    // The panel's own folder ("") is not a folder *below* it.
    let mut lines = vec![match (folders.len(), folders.contains("")) {
        (1, true) => format!("In \u{201c}{base}\u{201d}:"),
        (1, false) => format!("From 1 folder below \u{201c}{base}\u{201d}:"),
        (n, _) => format!("From {n} folders in \u{201c}{base}\u{201d}:"),
    }];
    lines.extend(rels.iter().take(NAMED).cloned());
    match rels.len().saturating_sub(NAMED) {
        0 => {}
        1 => lines.push("and 1 more".to_string()),
        n => lines.push(format!("and {n} more")),
    }
    lines
}

/// The relative path of a single target, for a title that names it.
pub(crate) fn single_name(root: &Path, targets: &[VPath]) -> Option<String> {
    match targets {
        [only] => relative_paths(root, std::slice::from_ref(only)).pop(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use duet_types::UnixPathBuf;

    use super::*;

    fn vpath(p: &Path) -> VPath {
        VPath::local(UnixPathBuf::new(p.to_str().unwrap()).unwrap())
    }

    #[test]
    fn a_folder_replaced_by_a_symlink_refuses_the_operation() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("sub/deep")).unwrap();
        std::fs::write(root.path().join("sub/deep/x"), b"").unwrap();
        std::fs::write(outside.path().join("x"), b"precious").unwrap();
        let target = vec![vpath(&root.path().join("sub/deep/x"))];
        assert_eq!(check_beneath(root.path(), &target), Ok(()));

        // `sub/deep` swapped for a link to the outside folder.
        std::fs::remove_file(root.path().join("sub/deep/x")).unwrap();
        std::fs::remove_dir(root.path().join("sub/deep")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("sub/deep")).unwrap();
        let err = check_beneath(root.path(), &target).unwrap_err();
        assert!(err.contains("sub/deep"), "{err}");
        assert!(outside.path().join("x").exists());

        // A plain file in its place refuses too.
        std::fs::remove_file(root.path().join("sub/deep")).unwrap();
        std::fs::write(root.path().join("sub/deep"), b"").unwrap();
        assert!(check_beneath(root.path(), &target).is_err());
    }

    #[test]
    fn a_target_outside_the_root_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let target = vec![vpath(&elsewhere.path().join("x"))];
        assert!(check_beneath(root.path(), &target).is_err());
        assert!(check_beneath(root.path(), &[vpath(root.path())]).is_err());
    }

    /// `x` exists below the root under the very path the target has
    /// inside the archive: only its mount tells them apart.
    #[test]
    fn a_target_inside_an_archive_is_refused_not_taken_for_the_local_path() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("x"), b"").unwrap();
        let real = root.path().join("x");
        let nested: VPath = format!("zip:file:///a.zip!{}", real.display())
            .parse()
            .unwrap();
        assert_eq!(check_beneath(root.path(), &[vpath(&real)]), Ok(()));
        let err = check_beneath(root.path(), std::slice::from_ref(&nested)).unwrap_err();
        assert!(err.contains("not a local path"), "{err}");
        assert_eq!(
            single_name(root.path(), std::slice::from_ref(&nested)),
            Some(nested.to_string())
        );
    }

    #[test]
    fn a_symlinked_root_and_top_level_entries_are_fine() {
        // The panel's own folder may well be reached through a link.
        let real = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let root = links.path().join("via");
        std::os::unix::fs::symlink(real.path(), &root).unwrap();
        std::fs::write(real.path().join("top"), b"").unwrap();
        // The target itself being a link is fine too (deleting it removes
        // the link).
        std::os::unix::fs::symlink("/etc/passwd", real.path().join("link")).unwrap();
        let targets = vec![vpath(&root.join("top")), vpath(&root.join("link"))];
        assert_eq!(check_beneath(&root, &targets), Ok(()));
    }

    #[test]
    fn scope_lines_count_folders_and_name_the_first_five() {
        let root = Path::new("/data/src");
        let names = ["a/1", "a/2", "b/3", "4", "c/d/5", "c/d/6", "c/d/7"];
        let targets: Vec<VPath> = names.iter().map(|n| vpath(&root.join(n))).collect();
        assert_eq!(
            scope_lines(root, &targets),
            [
                "From 4 folders in \u{201c}src\u{201d}:",
                "a/1",
                "a/2",
                "b/3",
                "4",
                "c/d/5",
                "and 2 more"
            ]
        );
        assert!(scope_lines(root, &targets[..1]).is_empty());
        let top: Vec<VPath> = ["x", "y"].iter().map(|n| vpath(&root.join(n))).collect();
        assert_eq!(scope_lines(root, &top)[0], "In \u{201c}src\u{201d}:");
        assert_eq!(
            scope_lines(root, &targets[..2])[0],
            "From 1 folder below \u{201c}src\u{201d}:"
        );
        assert_eq!(single_name(root, &targets[4..5]).as_deref(), Some("c/d/5"));
        assert_eq!(single_name(root, &targets), None);
    }
}
