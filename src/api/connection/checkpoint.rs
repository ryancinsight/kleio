//! Durable checkpoint and WAL compaction API for leased transactional profiles.

use super::Connection;
use crate::core::common::OxidbError;

/// Summary of a completed crash-safe checkpoint and WAL rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointReceipt {
    /// Next LSN watermark recorded in the checkpoint.
    pub base_lsn: u64,
    /// Highest committed or retired transaction ID recorded in the checkpoint.
    pub highest_tx_id: u64,
    /// Number of live key-value entries written to `checkpoint.snap`.
    pub live_entries: usize,
    /// Byte length of the newly published `checkpoint.snap` file.
    pub checkpoint_bytes: u64,
    /// Byte length of `rows.db.wal` immediately before rotation.
    pub wal_bytes_before: u64,
}

impl Connection {
    /// Write a crash-safe checkpoint snapshot (`checkpoint.snap`) and rotate
    /// the retained WAL for a leased transactional profile, preserving LSN and
    /// transaction ID high watermarks.
    ///
    /// Fails if the connection is poisoned, has an active transaction, or is
    /// not a leased transactional profile.
    pub fn checkpoint(&mut self) -> Result<CheckpointReceipt, OxidbError> {
        if self.executor.poisoned {
            return Err(OxidbError::Storage("authority outcome uncertain; reopen".into()));
        }
        if !self.executor.physical_authority {
            return Err(OxidbError::NotImplemented {
                feature: "checkpoint() requires a leased transactional profile".into(),
            });
        }
        if self.executor.transaction_manager.current_active_transaction_id().is_some()
            || self.executor.transaction_manager.has_active_transactions()
        {
            return Err(OxidbError::Transaction(
                "Cannot checkpoint while a transaction is active".into(),
            ));
        }
        if std::sync::Arc::strong_count(&self.executor.store) > 1 {
            return Err(OxidbError::LockConflict {
                message: "Cannot checkpoint while a SnapshotReader is active".into(),
            });
        }
        let written = {
            let mut store =
                self.executor.store.write().map_err(|_| {
                    OxidbError::Storage("Store lock poisoned during checkpoint".into())
                })?;
            store.checkpoint_leased()?
        };
        Ok(CheckpointReceipt {
            base_lsn: written.watermark.base_lsn,
            highest_tx_id: written.watermark.highest_tx_id,
            live_entries: written.live_entries,
            checkpoint_bytes: written.checkpoint_bytes,
            wal_bytes_before: written.wal_bytes_before,
        })
    }
}
