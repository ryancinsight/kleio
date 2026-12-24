//! Cooperative writer exclusion for independent SQL storage profiles.
use crate::core::common::OxidbError;
use std::fs::{File, TryLockError};

#[derive(Debug)]
pub(crate) struct WriterLease {
    file: File,
    owner: u32,
}

impl WriterLease {
    pub(crate) fn acquire(file: File) -> Result<Self, OxidbError> {
        file.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => {
                OxidbError::LockConflict { message: "SQL directory is already in use".into() }
            }
            TryLockError::Error(io) => io.into(),
        })?;
        Ok(Self { file, owner: std::process::id() })
    }
}

impl Drop for WriterLease {
    fn drop(&mut self) {
        // On Unix a concurrent spawn can retain the open file description
        // between fork and exec. Closing our handle alone need not release
        // its lock. A child must never unlock the parent's lease.
        if self.owner == std::process::id() {
            let _ = self.file.unlock();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn close_releases_lock_even_if_spawn_still_holds_a_descriptor() {
        let marker = tempfile::NamedTempFile::new().unwrap();
        let owner = WriterLease::acquire(marker.reopen().unwrap()).unwrap();
        let inherited = owner.file.try_clone().unwrap();
        assert!(matches!(
            WriterLease::acquire(marker.reopen().unwrap()),
            Err(OxidbError::LockConflict { .. })
        ));
        drop(owner);
        let next = WriterLease::acquire(marker.reopen().unwrap()).unwrap();
        drop(inherited);
        assert!(WriterLease::acquire(marker.reopen().unwrap()).is_err());
        drop(next);
    }
}
