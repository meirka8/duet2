//! Lexical canonicalisation of nested-mount paths.
//!
//! One container file must be one mount, whatever spelling reached it, and
//! a path inside a mount must not climb out of it. Both are decided here,
//! lexically, before any backend sees the path:
//!
//! - every container path in a [`MountId`] chain has `.`/`..` resolved
//!   (`zip:file:///a/../b.zip!/` is `zip:file:///b.zip!/`), and
//! - inside a nested mount, `..` is resolved against the mount's own root;
//!   climbing above it is `NotFound`, never a path in the parent.
//!
//! Root mounts keep their inner paths as given: `LocalFs` resolves `..`
//! through the kernel, symlinks included. For container paths the lexical
//! rule can differ from the kernel's when a directory before a `..` is a
//! symlink; the panels hand the table resolved paths, so this only affects
//! hand-typed ones, and it errs towards one mount per spelling-equivalence
//! rather than following a link the user did not open.

use std::sync::Arc;

use duet_types::{ErrorKind, MountId, Result, UnixPathBuf, VPath, VfsError};

/// Resolves `.`/`..` lexically; `None` if the path climbs above `/`.
pub(crate) fn normalize(p: &UnixPathBuf) -> Option<UnixPathBuf> {
    if !p.components().any(|c| c == "..") {
        return Some(p.clone());
    }
    let mut out: Vec<&str> = Vec::new();
    for c in p.components() {
        if c == ".." {
            out.pop()?;
        } else {
            out.push(c);
        }
    }
    let mut buf = UnixPathBuf::root();
    for c in out {
        buf = buf.join(c).ok()?;
    }
    Some(buf)
}

fn escapes(p: &VPath) -> Box<VfsError> {
    Box::new(
        VfsError::new(
            ErrorKind::NotFound,
            "the path climbs above the root of its archive",
        )
        .with_path(p.clone()),
    )
}

/// The canonical form of `id`: container paths normalised at every level.
///
/// # Errors
/// `NotFound` if a container path climbs above its mount's root.
pub fn canonical_mount(id: &MountId) -> Result<MountId> {
    match id {
        MountId::Root { .. } => Ok(id.clone()),
        MountId::Nested { scheme, parent } => {
            let mount = canonical_mount(parent.mount())?;
            let inner = normalize(parent.inner()).ok_or_else(|| escapes(parent))?;
            if &mount == parent.mount() && &inner == parent.inner() {
                return Ok(id.clone());
            }
            Ok(MountId::Nested {
                scheme: scheme.clone(),
                parent: Arc::new(VPath::new(mount, inner)),
            })
        }
    }
}

/// The canonical form of `p`: its mount canonical and, inside a nested
/// mount, its inner path normalised.
///
/// # Errors
/// `NotFound` if `p` or one of its containers climbs above a mount root.
pub fn canonical_path(p: &VPath) -> Result<VPath> {
    let mount = canonical_mount(p.mount())?;
    let inner = if mount.is_nested() {
        normalize(p.inner()).ok_or_else(|| escapes(p))?
    } else {
        p.inner().clone()
    };
    if &mount == p.mount() && &inner == p.inner() {
        return Ok(p.clone());
    }
    Ok(VPath::new(mount, inner))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    fn vp(s: &str) -> VPath {
        VPath::from_str(s).unwrap()
    }

    #[test]
    fn container_paths_are_normalised_at_every_level() {
        let a = canonical_path(&vp("zip:zip:file:///x/../a.zip!/d/../b.zip!/f")).unwrap();
        assert_eq!(a, vp("zip:zip:file:///a.zip!/b.zip!/f"));
    }

    #[test]
    fn dotdot_inside_a_nested_mount_stays_inside() {
        let p = canonical_path(&vp("zip:file:///a.zip!/d/../f")).unwrap();
        assert_eq!(p, vp("zip:file:///a.zip!/f"));
        let err = canonical_path(&vp("zip:file:///a.zip!/../etc/passwd")).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        let err = canonical_path(&vp("zip:file:///../a.zip!/f")).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn root_mount_paths_are_left_to_their_backend() {
        let p = vp("file:///a/../b");
        assert_eq!(canonical_path(&p).unwrap(), p);
    }
}
