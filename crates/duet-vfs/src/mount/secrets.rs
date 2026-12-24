// SPDX-License-Identifier: MIT
//! [`PasswordCache`] — the session's archive passwords.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use duet_types::{MountId, Result};

use super::canon::canonical_mount;
use super::provider::{Secret, SecretSource};

/// Passwords the user typed, one per mount, for this session only: a
/// [`SecretSource`] that never asks. Give it to
/// [`super::MountTable::set_secret_source`]; when an open fails with
/// `NeedsPassword` or `BadPassword`, ask the user, [`Self::set`] the answer
/// for the error path's mount and open again.
///
/// In memory only, wiped when replaced, removed or cleared. An entry
/// outlives its mount, so leaving an archive and entering it again does not
/// ask twice; it goes on [`Self::forget`], [`Self::clear`], the table's
/// shutdown, or when a reader reports it as suspect
/// ([`SecretSource::reject`]). Readers already open keep their derived keys
/// until they are dropped.
///
/// Cloning shares the cache. No call blocks on I/O: safe on the UI thread.
#[derive(Clone, Default)]
pub struct PasswordCache(Arc<Mutex<HashMap<MountId, Secret>>>);

impl PasswordCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<MountId, Secret>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Remembers `secret` for `mount`, replacing (and wiping) an earlier
    /// one. Build it with [`Secret::take`].
    ///
    /// # Errors
    /// `NotFound` if the mount id climbs above its own root.
    pub fn set(&self, mount: &MountId, secret: Secret) -> Result<()> {
        let mount = canonical_mount(mount)?;
        self.lock().insert(mount, secret);
        Ok(())
    }

    /// Whether there is a password for `mount`.
    pub fn contains(&self, mount: &MountId) -> bool {
        canonical_mount(mount).is_ok_and(|m| self.lock().contains_key(&m))
    }

    /// Drops the password of `mount`.
    pub fn forget(&self, mount: &MountId) {
        if let Ok(m) = canonical_mount(mount) {
            self.lock().remove(&m);
        }
    }

    /// Drops every password.
    pub fn clear(&self) {
        // The table goes too, not only its entries.
        *self.lock() = HashMap::new();
    }
}

impl fmt::Debug for PasswordCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PasswordCache({} redacted)", self.lock().len())
    }
}

#[async_trait]
impl SecretSource for PasswordCache {
    async fn secret(&self, mount: &MountId, attempt: u32) -> Option<Secret> {
        // One password per mount: there is no second answer.
        if attempt > 0 {
            return None;
        }
        self.lock().get(mount).map(Secret::duplicate)
    }

    fn reject(&self, mount: &MountId, serial: u64) {
        let mut map = self.lock();
        if map.get(mount).is_some_and(|s| s.serial() == serial) {
            map.remove(mount);
        }
    }

    fn clear(&self) {
        PasswordCache::clear(self);
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use duet_types::VPath;

    use super::*;

    fn mount(s: &str) -> MountId {
        VPath::from_str(s).unwrap().mount().clone()
    }

    #[tokio::test]
    async fn one_password_per_canonical_mount() {
        let c = PasswordCache::new();
        let a = mount("zip:file:///d/a.zip!/");
        c.set(
            &mount("zip:file:///d/x/../a.zip!/"),
            Secret::from_slice(b"pw"),
        )
        .unwrap();
        assert!(c.contains(&a));
        assert_eq!(c.secret(&a, 0).await.unwrap().expose(), b"pw");
        assert!(c.secret(&a, 1).await.is_none(), "never asks again");
        let other = mount("zip:file:///d/b.zip!/");
        assert!(c.secret(&other, 0).await.is_none());
        c.forget(&a);
        assert!(!c.contains(&a));
    }

    #[tokio::test]
    async fn reject_drops_only_the_password_it_names() {
        let c = PasswordCache::new();
        let a = mount("zip:file:///a.zip!/");
        c.set(&a, Secret::from_slice(b"old")).unwrap();
        let old = c.secret(&a, 0).await.unwrap();
        // The same text typed again is a new password.
        c.set(&a, Secret::from_slice(b"old")).unwrap();
        c.reject(&a, old.serial());
        assert!(c.contains(&a), "a late report must not drop a newer one");
        let new = c.secret(&a, 0).await.unwrap();
        c.reject(&a, new.serial());
        assert!(!c.contains(&a));
    }

    #[test]
    fn debug_never_shows_a_password() {
        let c = PasswordCache::new();
        c.set(
            &mount("zip:file:///a.zip!/"),
            Secret::from_slice(b"hunter2"),
        )
        .unwrap();
        assert_eq!(format!("{c:?}"), "PasswordCache(1 redacted)");
        c.clear();
        assert_eq!(format!("{c:?}"), "PasswordCache(0 redacted)");
    }
}
