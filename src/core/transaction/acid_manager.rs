//! ACID Transaction Manager
//!
//! Combines transaction decisions with a lock table and a per-transaction
//! list of modifications. It holds no rows and writes no row images: the
//! storage owner logs its own changes and supplies the undo of an abort.
//! `Connection` does not use this manager.

use crate::core::common::OxidbError;
use crate::core::transaction::lock_manager::{LockManager, LockMode};
use crate::core::transaction::manager::TransactionManager;
use crate::core::types::TransactionId;
use crate::core::wal::log_manager::LogManager;
use crate::core::wal::writer::WalWriter;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

/// Transaction decisions, locks and undo lists for a separate storage owner
pub struct AcidTransactionManager {
    /// Core transaction manager
    transaction_manager: Arc<Mutex<TransactionManager>>,

    /// Lock manager for isolation
    lock_manager: Arc<Mutex<LockManager>>,

    /// Active transactions with their metadata
    active_transactions: Arc<RwLock<HashMap<TransactionId, TransactionMetadata>>>,
}

/// Metadata for active transactions
#[derive(Debug, Clone)]
struct TransactionMetadata {
    pub modifications: Vec<Modification>,
    pub isolation_level: IsolationLevel,
}

/// Types of modifications for rollback
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modification {
    Insert { table: String, key: Vec<u8>, value: Vec<u8> },
    Update { table: String, key: Vec<u8>, old_value: Vec<u8>, new_value: Vec<u8> },
    Delete { table: String, key: Vec<u8>, old_value: Vec<u8> },
}

/// Transaction isolation levels
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationLevel {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl AcidTransactionManager {
    /// Create a new ACID transaction manager
    #[must_use]
    pub fn new(wal_writer: WalWriter, log_manager: Arc<LogManager>) -> Self {
        let transaction_manager =
            Arc::new(Mutex::new(TransactionManager::new(wal_writer, log_manager)));

        Self {
            transaction_manager,
            lock_manager: Arc::new(Mutex::new(LockManager::new())),
            active_transactions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Begin a new transaction with specified isolation level
    pub fn begin_transaction(
        &self,
        isolation_level: IsolationLevel,
    ) -> Result<TransactionId, OxidbError> {
        let mut tx_manager = self.transaction_manager.lock().unwrap();
        let transaction = tx_manager
            .begin_transaction()
            .map_err(|e| OxidbError::Transaction(format!("Failed to begin transaction: {e}")))?;

        let tx_id = transaction.id;

        // Record transaction metadata
        let metadata = TransactionMetadata { modifications: Vec::new(), isolation_level };

        self.active_transactions.write().unwrap().insert(tx_id, metadata);

        Ok(tx_id)
    }

    /// Try to grant a lock for an active transaction without waiting on a conflicting holder.
    ///
    /// An incompatible grant returns `LockConflict`; no waiter remains registered after return.
    pub fn acquire_lock(
        &self,
        tx_id: TransactionId,
        resource: &str,
        lock_mode: LockMode,
    ) -> Result<(), OxidbError> {
        // Serialize the active-state check and grant with lock release at finish.
        let mut lock_manager = self.lock_manager.lock().unwrap();
        if !self.active_transactions.read().unwrap().contains_key(&tx_id) {
            return Err(OxidbError::TransactionNotFound(format!(
                "Transaction {tx_id:?} not found"
            )));
        }
        lock_manager.acquire_lock(tx_id.0, &resource.as_bytes().to_vec(), lock_mode)
    }

    /// Remember a change so that an abort can undo it. Nothing is written to
    /// the log here.
    pub fn record_modification(
        &self,
        tx_id: TransactionId,
        modification: Modification,
    ) -> Result<(), OxidbError> {
        self.active_transactions
            .write()
            .unwrap()
            .get_mut(&tx_id)
            .ok_or_else(|| {
                OxidbError::TransactionNotFound(format!("Transaction {tx_id:?} not found"))
            })?
            .modifications
            .push(modification);
        Ok(())
    }

    /// Commit a transaction through the write-ahead log and release its locks
    pub fn commit_transaction(&self, tx_id: TransactionId) -> Result<(), OxidbError> {
        if !self.active_transactions.read().unwrap().contains_key(&tx_id) {
            return Err(OxidbError::TransactionNotFound(format!(
                "Transaction {tx_id:?} not found"
            )));
        }

        // Commit the transaction
        let mut tx_manager = self.transaction_manager.lock().unwrap();
        tx_manager
            .commit_transaction_by_id(tx_id)
            .map_err(|e| OxidbError::Transaction(format!("Failed to commit transaction: {e}")))?;

        self.finish_lock_ownership(tx_id);

        Ok(())
    }

    /// Abort a transaction: undo its modifications, newest first, then log the
    /// decision and release its locks.
    ///
    /// This manager holds no rows, so `undo` must restore each one. The locks
    /// stay held until the last is restored, and no other transaction sees an
    /// aborted change.
    ///
    /// # Errors
    /// If `undo` fails, the transaction stays active with that modification and
    /// the older ones, and the abort can be repeated. If only the log write
    /// fails, everything is undone and the transaction has ended.
    pub fn abort_transaction(
        &self,
        tx_id: TransactionId,
        mut undo: impl FnMut(&Modification) -> Result<(), OxidbError>,
    ) -> Result<(), OxidbError> {
        let take = || {
            let mut active = self.active_transactions.write().unwrap();
            active.get_mut(&tx_id).map(|metadata| std::mem::take(&mut metadata.modifications))
        };
        let mut remaining = take().ok_or_else(|| {
            OxidbError::TransactionNotFound(format!("Transaction {tx_id:?} not found"))
        })?;
        while let Some(newest) = remaining.pop() {
            if let Err(error) = undo(&newest) {
                remaining.push(newest);
                if let Some(metadata) = self.active_transactions.write().unwrap().get_mut(&tx_id) {
                    remaining.append(&mut metadata.modifications);
                    metadata.modifications = remaining;
                }
                return Err(error);
            }
        }

        let mut tx_manager = self.transaction_manager.lock().unwrap();
        let logged = tx_manager.abort_transaction_by_id(tx_id);
        self.finish_lock_ownership(tx_id);
        logged.map_err(|e| OxidbError::Transaction(format!("Failed to log the abort: {e}")))
    }

    fn finish_lock_ownership(&self, tx_id: TransactionId) {
        // Match acquire_lock and can_read: lock manager before active metadata.
        let mut lock_manager = self.lock_manager.lock().unwrap();
        self.active_transactions.write().unwrap().remove(&tx_id);
        lock_manager.release_locks(tx_id.0);
    }

    /// Check read-lock eligibility for an active transaction.
    ///
    /// A successful check does not grant a lock, select a visible row version, or
    /// ensure repeatable reads or serializability.
    #[must_use]
    pub fn can_read(&self, tx_id: TransactionId, resource: &str) -> bool {
        // Match acquire_lock's order: lock manager before active metadata.
        let lock_manager = self.lock_manager.lock().unwrap();
        let active = self.active_transactions.read().unwrap();
        let Some(level) = active.get(&tx_id).map(|metadata| metadata.isolation_level) else {
            return false;
        };
        match level {
            IsolationLevel::ReadUncommitted
            | IsolationLevel::ReadCommitted
            | IsolationLevel::RepeatableRead
            | IsolationLevel::Serializable => {
                lock_manager.can_acquire(tx_id.0, resource.as_bytes(), LockMode::Shared)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn test_acid_manager_creation() {
        let temp_file = NamedTempFile::new().unwrap();
        let wal_writer = WalWriter::new(temp_file.path().to_path_buf(), Default::default());
        let log_manager = Arc::new(LogManager::new());

        let acid_manager = AcidTransactionManager::new(wal_writer, log_manager);

        // Should be able to create the manager
        assert!(acid_manager.active_transactions.read().unwrap().is_empty());
    }

    fn insert(key: u8) -> Modification {
        Modification::Insert { table: "t".into(), key: vec![key], value: vec![key] }
    }

    fn undone(_: &Modification) -> Result<(), OxidbError> {
        Ok(())
    }

    #[test]
    fn abort_undoes_newest_first_under_lock_and_commit_drops_the_list() {
        let temp_file = NamedTempFile::new().unwrap();
        let wal_writer = WalWriter::new(temp_file.path().to_path_buf(), Default::default());
        let manager = AcidTransactionManager::new(wal_writer, Arc::new(LogManager::new()));

        let aborted = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        let observer = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        manager.acquire_lock(aborted, "row", LockMode::Exclusive).unwrap();
        for key in 1..=3 {
            manager.record_modification(aborted, insert(key)).unwrap();
        }
        // A failed undo keeps its modification, the older ones and the lock.
        let mut seen = Vec::new();
        let failure = manager.abort_transaction(aborted, |modification| {
            assert!(!manager.can_read(observer, "row"), "undo runs under the lock");
            seen.push(modification.clone());
            if *modification == insert(2) {
                return Err(OxidbError::Storage("undo failed".into()));
            }
            Ok(())
        });
        assert!(matches!(failure, Err(OxidbError::Storage(_))), "{failure:?}");
        assert!(!manager.can_read(observer, "row"));
        let retry = manager.abort_transaction(aborted, |modification| {
            seen.push(modification.clone());
            Ok(())
        });
        retry.unwrap();
        assert_eq!(seen, [insert(3), insert(2), insert(2), insert(1)]);
        assert!(manager.can_read(observer, "row"));
        assert!(manager.abort_transaction(aborted, undone).is_err());
        assert!(manager.record_modification(aborted, insert(4)).is_err());

        let committed = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        manager.record_modification(committed, insert(5)).unwrap();
        manager.commit_transaction(committed).unwrap();
        assert!(manager.abort_transaction(committed, undone).is_err());
    }

    #[test]
    fn an_unwritable_log_does_not_keep_the_locks_of_an_abort() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("abort.wal");
        let wal = WalWriter::new(path.clone(), Default::default());
        let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
        let aborted = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        manager.acquire_lock(aborted, "row", LockMode::Exclusive).unwrap();
        manager.record_modification(aborted, insert(1)).unwrap();
        // A directory in the log's place makes the next write fail.
        std::fs::rename(&path, temp.path().join("begin.wal")).unwrap();
        std::fs::create_dir(&path).unwrap();
        let mut seen = Vec::new();
        let failure = manager.abort_transaction(aborted, |modification| {
            seen.push(modification.clone());
            Ok(())
        });
        assert!(matches!(failure, Err(OxidbError::Transaction(_))), "{failure:?}");
        assert_eq!(seen, [insert(1)]);
        std::fs::remove_dir(&path).unwrap();
        let next = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        manager.acquire_lock(next, "row", LockMode::Exclusive).unwrap();
    }

    #[test]
    fn test_begin_transaction() {
        let temp_file = NamedTempFile::new().unwrap();
        let wal_writer = WalWriter::new(temp_file.path().to_path_buf(), Default::default());
        let log_manager = Arc::new(LogManager::new());

        let acid_manager = AcidTransactionManager::new(wal_writer, log_manager);

        let tx_id = acid_manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();

        // Transaction should be active
        assert!(acid_manager.active_transactions.read().unwrap().contains_key(&tx_id));
    }

    #[test]
    fn read_eligibility_respects_granted_lock_modes() {
        let temp = tempfile::tempdir().unwrap();
        let wal = WalWriter::new(temp.path().join("read-locks.wal"), Default::default());
        let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
        let owner = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        let levels = [
            IsolationLevel::ReadUncommitted,
            IsolationLevel::ReadCommitted,
            IsolationLevel::RepeatableRead,
            IsolationLevel::Serializable,
        ];
        let readers = levels.map(|level| manager.begin_transaction(level).unwrap());
        manager.acquire_lock(owner, "shared-row", LockMode::Shared).unwrap();
        manager.acquire_lock(owner, "exclusive-row", LockMode::Exclusive).unwrap();

        for (reader, level) in readers.into_iter().zip(levels) {
            assert!(manager.can_read(reader, "unlocked-row"), "{level:?}");
            assert!(manager.can_read(reader, "shared-row"), "{level:?}");
            manager.acquire_lock(reader, "shared-row", LockMode::Shared).unwrap();
            assert!(!manager.can_read(reader, "exclusive-row"), "{level:?}");
        }
        assert!(manager.can_read(owner, "exclusive-row"));
        assert!(!manager.can_read(TransactionId(u64::MAX), "unlocked-row"));
    }

    #[test]
    fn completing_older_transaction_keeps_current_transaction_and_its_lock() {
        let temp = tempfile::tempdir().unwrap();
        let wal = WalWriter::new(temp.path().join("by-id.wal"), Default::default());
        let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
        for commit in [true, false] {
            let older = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
            let current = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
            manager.acquire_lock(older, "older", LockMode::Exclusive).unwrap();
            manager.acquire_lock(current, "current", LockMode::Exclusive).unwrap();
            if commit {
                manager.commit_transaction(older).unwrap();
            } else {
                manager.abort_transaction(older, undone).unwrap();
            }
            {
                let core = manager.transaction_manager.lock().unwrap();
                assert_eq!(core.current_active_transaction_id(), Some(current));
                assert_eq!(core.is_committed(older), commit);
                assert!(!core.is_committed(current));
            }
            assert!(manager.can_read(current, "older"));
            assert!(!manager.can_read(older, "older"));
            let observer = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
            assert!(!manager.can_read(observer, "current"));
            manager.abort_transaction(observer, undone).unwrap();
            manager.abort_transaction(current, undone).unwrap();
        }
    }

    #[test]
    fn committing_out_of_order_keeps_both_ids_visible() {
        let temp = tempfile::tempdir().unwrap();
        let wal = WalWriter::new(temp.path().join("out-of-order.wal"), Default::default());
        let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
        let older = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        let newer = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        manager.commit_transaction(newer).unwrap();
        manager.commit_transaction(older).unwrap();
        let core = manager.transaction_manager.lock().unwrap();
        assert_eq!(core.current_active_transaction_id(), None);
        assert!(core.is_committed(older));
        assert!(core.is_committed(newer));
    }

    #[test]
    fn fail_fast_conflicts_do_not_create_waiters() {
        let temp = tempfile::tempdir().unwrap();
        let wal = WalWriter::new(temp.path().join("nowait.wal"), Default::default());
        let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
        let left = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        let right = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
        manager.acquire_lock(left, "left", LockMode::Exclusive).unwrap();
        manager.acquire_lock(right, "right", LockMode::Exclusive).unwrap();

        assert!(manager.acquire_lock(left, "right", LockMode::Exclusive).is_err());
        let opposite = manager.acquire_lock(right, "left", LockMode::Exclusive);
        assert!(matches!(opposite, Err(OxidbError::LockConflict { .. })), "{opposite:?}");
        let retry = manager.acquire_lock(left, "right", LockMode::Exclusive);
        assert!(matches!(retry, Err(OxidbError::LockConflict { .. })), "{retry:?}");
        assert!(manager.can_read(left, "left"));
        assert!(manager.can_read(right, "right"));
    }

    #[test]
    fn fail_fast_grants_cannot_outlive_commit_or_abort() {
        let temp = tempfile::tempdir().unwrap();
        let wal = WalWriter::new(temp.path().join("finish.wal"), Default::default());
        let manager = AcidTransactionManager::new(wal, Arc::new(LogManager::new()));
        assert!(matches!(
            manager.acquire_lock(TransactionId(u64::MAX), "row", LockMode::Exclusive),
            Err(OxidbError::TransactionNotFound(_))
        ));

        for commit in [true, false] {
            let owner = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
            // Concurrent calls need not acquire the mutex in either particular order.
            // The owner may win a grant, but that grant cannot survive transaction finish.
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let grant = scope.spawn(|| {
                    barrier.wait();
                    manager.acquire_lock(owner, "row", LockMode::Exclusive)
                });
                barrier.wait();
                let finish = if commit {
                    manager.commit_transaction(owner)
                } else {
                    manager.abort_transaction(owner, undone)
                };
                finish.unwrap();
                let result = grant.join().unwrap();
                assert!(
                    matches!(result, Ok(()) | Err(OxidbError::TransactionNotFound(_))),
                    "{result:?}"
                );
            });

            assert!(matches!(
                manager.acquire_lock(owner, "row", LockMode::Exclusive),
                Err(OxidbError::TransactionNotFound(_))
            ));
            let next = manager.begin_transaction(IsolationLevel::ReadCommitted).unwrap();
            manager.acquire_lock(next, "row", LockMode::Exclusive).unwrap();
            manager.abort_transaction(next, undone).unwrap();
        }
    }
}
