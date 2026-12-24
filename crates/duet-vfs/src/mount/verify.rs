// SPDX-License-Identifier: MIT
//! Reading a container through once before it is parsed in place.
//!
//! Some streams only say at their very end whether what they returned was
//! genuine (`ContentTraits::checked_at_end`: an authenticated, encrypted
//! archive member). A format parser and the member reads after it jump
//! about and may never get there. A spill copy reads such a stream to its
//! end anyway; a container opened in place is read here first, once per
//! open, so nothing is parsed or served from one that fails its check.

use std::sync::Arc;

use duet_types::{ErrorKind, Result, VPath, VfsError};
use tokio::io::AsyncReadExt;

use super::provider::CancelToken;
use crate::FileSystem;

const CHUNK: usize = 256 * 1024;

/// Reads all `size` bytes of `path` and its end. Checks `cancel` and yields
/// to the runtime between chunks.
pub(crate) async fn read_through(
    fs: &Arc<dyn FileSystem>,
    path: &VPath,
    size: u64,
    cancel: &CancelToken,
) -> Result<()> {
    let mut r = fs.open_read(path).await?;
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    loop {
        cancel.check()?;
        let n = r
            .read(&mut buf)
            .await
            .map_err(|e| Box::new(VfsError::from_io(e).with_path(path.clone())))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        tokio::task::yield_now().await;
    }
    if total != size {
        return Err(Box::new(
            VfsError::new(
                ErrorKind::Retryable,
                "the container changed size while it was being checked",
            )
            .with_path(path.clone()),
        ));
    }
    Ok(())
}
