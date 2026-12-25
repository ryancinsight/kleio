//! Cross-platform parent-directory durability helper.

use crate::core::common::OxidbError;
use std::path::Path;

/// Flush directory metadata for the parent directory of `path` so file
/// creation, rename, and unlink operations are durable on POSIX filesystems.
///
/// On non-Unix targets (such as Windows), standard file handles do not support
/// directory `FlushFileBuffers` without backup semantics, so this returns `Ok`.
pub(crate) fn sync_parent_dir(path: &Path) -> Result<(), OxidbError> {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let dir = std::fs::File::open(parent)?;
        dir.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}
