use super::{ExecutionResult, QueryExecutor};
use crate::core::common::OxidbError; // Changed
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::storage::engine::wal::WalEntry;
use crate::core::transaction::{Transaction, UndoOperation}; // Removed TransactionState, adjusted path
use std::collections::{HashMap, HashSet}; // Use super to refer to parent mod

impl<S: KeyValueStore<Vec<u8>, Vec<u8>>> QueryExecutor<S> {
    /// Handles the BEGIN TRANSACTION command.
    /// Starts a new transaction using the transaction manager.
    pub(crate) fn handle_begin_transaction(&mut self) -> Result<ExecutionResult, OxidbError> {
        if !self
            .store
            .read()
            .map_err(|e| OxidbError::LockTimeout(format!("store read: {e}")))?
            .supports_physical_decisions()
        {
            return Err(OxidbError::NotImplemented {
                feature: "Explicit transactions require storage decision semantics".into(),
            });
        }
        self.transaction_manager.begin_physical()?;
        Ok(ExecutionResult::Success)
    }

    /// Handles the COMMIT TRANSACTION command.
    /// Commits the currently active transaction, releasing its locks and making its changes permanent.
    pub(crate) fn handle_commit_transaction(&mut self) -> Result<ExecutionResult, OxidbError> {
        if self.transaction_manager.current_active_transaction_id().is_some_and(|id| id.0 != 0) {
            return self.finish_physical(true);
        }
        // Changed
        if let Some(active_tx) = self.transaction_manager.get_active_transaction_mut() {
            let tx_id_to_release = active_tx.id;
            active_tx.redo_log.clear();
            active_tx.undo_log.clear();

            // let lsn = self.log_manager.next_lsn(); // This LSN was for the store's WAL entry, now removed.
            // active_tx.prev_lsn = lsn; // DO NOT UPDATE prev_lsn here with this.
            // TM::commit_transaction will use the existing active_tx.prev_lsn
            // (set by the last data op) and then update it to the commit record's LSN.

            // Physical WAL entry for commit is removed.
            // The TransactionManager's commit_transaction will log a LogRecord::CommitTransaction
            // to the Transaction Manager's WAL. The store's physical WAL should only contain
            // physical data changes (Put/Delete WalEntry items).

            self.lock_manager.release_locks(tx_id_to_release.0); // Pass u64 for release_locks
            self.transaction_manager.commit_transaction().map_err(OxidbError::Io)?;
            Ok(ExecutionResult::Success)
        } else {
            Err(OxidbError::NoActiveTransaction) // Changed
        }
    }

    /// Handles the ROLLBACK TRANSACTION command.
    /// Aborts the currently active transaction, reverting any changes made by it
    /// using the undo log and releasing its locks.
    pub(crate) fn handle_rollback_transaction(&mut self) -> Result<ExecutionResult, OxidbError> {
        if self.physical_authority {
            return self.finish_physical(false);
        }
        // Changed
        let tx_id_to_release = if let Some(tx) = self.transaction_manager.get_active_transaction() {
            tx.id
        } else {
            return Err(OxidbError::NoActiveTransaction);
        };

        let explicit_physical = tx_id_to_release.0 != 0;
        if explicit_physical {
            // Keep the connection and its locks unavailable on ambiguous I/O
            // or later derived-index failure. Recovery owns the durable decision.
            self.poisoned = true;
            let marker = WalEntry::TransactionRollback {
                lsn: self.log_manager.next_lsn(),
                transaction_id: tx_id_to_release.0,
            };
            self.store
                .write()
                .map_err(|e| OxidbError::LockTimeout(format!("store write: {e}")))?
                .log_wal_entry(&marker)?;
        }
        // For rollback, the committed_ids set should be those transactions committed *before* this one.
        // The current transaction (tx_id_to_release) is NOT committed.
        let committed_ids_for_undo: HashSet<u64> = self
            .transaction_manager
            .get_committed_tx_ids_snapshot()
            .into_iter()
            .map(|id| id.0) // Convert TransactionId to u64
            .filter(|&id| id != tx_id_to_release.0) // Ensure current tx_id is not in this set
            .collect();

        if let Some(active_tx) = self.transaction_manager.get_active_transaction_mut() {
            // Ensure active_tx.id is indeed tx_id_to_release (it should be, barring concurrent modification)
            assert_eq!(
                active_tx.id, tx_id_to_release,
                "Mismatch in transaction ID during rollback prep"
            );

            let temp_transaction_for_undo = Transaction::new(tx_id_to_release);

            for undo_op in active_tx.undo_log.iter().rev() {
                match undo_op {
                    UndoOperation::RevertInsert { key } => {
                        if explicit_physical {
                            continue;
                        }
                        let lsn = self.log_manager.next_lsn();
                        self.store
                            .write()
                            .map_err(|e| OxidbError::LockTimeout(format!("Failed to acquire write lock on store for rollback (revert insert): {e}")))?
                            .delete(
                                key,
                                &temp_transaction_for_undo,
                                lsn,
                                &committed_ids_for_undo,
                            )?;
                    }
                    UndoOperation::RevertUpdate { key, old_value: _ } => {
                        if explicit_physical {
                            continue;
                        }
                        // old_value is used for index, not directly here for store
                        let lsn = self.log_manager.next_lsn();
                        // This delete operation finds the version created by temp_transaction_for_undo (the transaction being rolled back)
                        // and marks its expired_tx_id to its own transaction ID.
                        // This correctly invalidates the version created by the transaction being rolled back.
                        // The previously existing version (which was expired by this transaction) will become visible again
                        // because its expirer_tx_id points to a non-committed transaction.
                        self.store
                            .write()
                            .map_err(|e| OxidbError::LockTimeout(format!("Failed to acquire write lock on store for rollback (revert update): {e}")))?
                            .delete(
                                key,
                                &temp_transaction_for_undo, // The transaction being rolled back
                                lsn,
                                &committed_ids_for_undo,
                            )?;
                    }
                    UndoOperation::RevertDelete { key, old_value } => {
                        if explicit_physical {
                            continue;
                        }
                        let lsn = self.log_manager.next_lsn();
                        self.store
                            .write()
                            .map_err(|e| OxidbError::LockTimeout(format!("Failed to acquire write lock on store for rollback (revert delete): {e}")))?
                            .put(
                                key.clone(),
                                old_value.clone(),
                                &temp_transaction_for_undo,
                            lsn,
                        )?;
                    }
                    UndoOperation::IndexRevertInsert { index_name, key, value_for_index } => {
                        let mut indexed_values_map = HashMap::new();
                        indexed_values_map.insert(index_name.clone(), value_for_index.clone());
                        self.index_manager
                            .write()
                            .map_err(|e| OxidbError::LockTimeout(format!("Failed to acquire write lock on index manager for rollback (revert index insert): {e}")))?
                            .on_delete_data(&indexed_values_map, key)?;
                    }
                    UndoOperation::IndexRevertDelete { index_name, key, old_value_for_index } => {
                        let mut indexed_values_map = HashMap::new();
                        indexed_values_map.insert(index_name.clone(), old_value_for_index.clone());
                        self.index_manager
                            .write()
                            .map_err(|e| OxidbError::LockTimeout(format!("Failed to acquire write lock on index manager for rollback (revert index delete): {e}")))?
                            .on_insert_data(&indexed_values_map, key)?;
                    }
                    UndoOperation::IndexRevertUpdate {
                        index_name,
                        key,
                        old_value_for_index,
                        new_value_for_index,
                    } => {
                        // To revert an update in the index:
                        // 1. Delete the new value that was inserted.
                        let mut new_values_map = HashMap::new();
                        new_values_map.insert(index_name.clone(), new_value_for_index.clone());
                        self.index_manager
                            .write()
                            .map_err(|e| OxidbError::LockTimeout(format!("Failed to acquire write lock on index manager for rollback (revert index update - delete part): {e}")))?
                            .on_delete_data(&new_values_map, key)?;

                        // 2. Re-insert the old value.
                        let mut old_values_map = HashMap::new();
                        old_values_map.insert(index_name.clone(), old_value_for_index.clone());
                        self.index_manager
                            .write()
                            .map_err(|e| OxidbError::LockTimeout(format!("Failed to acquire write lock on index manager for rollback (revert index update - insert part): {e}")))?
                            .on_insert_data(&old_values_map, key)?;
                    }
                }
            }
            active_tx.undo_log.clear();
            active_tx.redo_log.clear();

            if explicit_physical {
                self.transaction_manager.finish_physical_decision(tx_id_to_release, false)?;
                self.lock_manager.release_locks(tx_id_to_release.0);
                self.poisoned = false;
            } else {
                self.lock_manager.release_locks(tx_id_to_release.0);
                self.transaction_manager.abort_transaction().map_err(OxidbError::Io)?;
            }
            Ok(ExecutionResult::Success)
        } else {
            Err(OxidbError::NoActiveTransaction) // Changed
        }
    }

    fn finish_physical(&mut self, committed: bool) -> Result<ExecutionResult, OxidbError> {
        let tx = self
            .transaction_manager
            .current_active_transaction_id()
            .ok_or(OxidbError::NoActiveTransaction)?;
        // The candidate contains only transaction-visible canonical rows.
        // Reject before writing a durable COMMIT, never after acknowledgment.
        let candidate = if committed && self.decimal_catalog_mode {
            match self.prepare_decimal_catalog(tx.0) {
                Ok(candidate) => candidate,
                Err(error) => {
                    self.finish_physical(false)?;
                    return Err(error);
                }
            }
        } else {
            None
        };
        let lsn = self.log_manager.allocate_physical::<true>()?;
        let marker = if committed {
            WalEntry::TransactionCommit { lsn, transaction_id: tx.0 }
        } else {
            WalEntry::TransactionRollback { lsn, transaction_id: tx.0 }
        };
        self.poisoned = true;
        self.store
            .write()
            .map_err(|e| OxidbError::LockTimeout(format!("store write: {e}")))?
            .log_wal_entry(&marker)?;
        self.transaction_manager.finish_physical_decision(tx, committed)?;
        if !committed {
            self.rebuild_primary_indexes()?;
        } else if self.decimal_catalog_mode {
            self.decimal_catalog = candidate;
        }
        self.lock_manager.release_locks(tx.0);
        self.poisoned = false;
        Ok(ExecutionResult::Success)
    }
    /// Handles the VACUUM command.
    /// Reclaim only versions beyond the current reader eligibility horizon.
    pub(crate) fn handle_vacuum(&mut self) -> Result<ExecutionResult, OxidbError> {
        use crate::core::storage::engine::traits::GcHorizon;
        if self.poisoned {
            return Err(OxidbError::Storage("authority outcome uncertain; reopen".into()));
        }
        if self.physical_authority {
            return Err(OxidbError::NotImplemented {
                feature: "VACUUM is outside the leased transactional profile".into(),
            });
        }
        if self.transaction_manager.has_active_transactions()
            || self.transaction_manager.current_active_transaction_id().is_some()
        {
            return Err(OxidbError::Transaction(
                "VACUUM requires an idle transaction manager".into(),
            ));
        }
        // A unique Arc (including no Weak handles) proves no external store
        // reader can still acquire a frozen view. Otherwise stay conservative.
        let horizon = if std::sync::Arc::get_mut(&mut self.store).is_some() {
            GcHorizon::Quiescent
        } else {
            GcHorizon::ReadersMayBeActive
        };
        // Maintenance is optional: do not block a caller retaining a read guard.
        let mut store = self.store.try_write().map_err(|e| {
            OxidbError::LockTimeout(format!(
                "Failed to acquire write lock on store for vacuum: {e}"
            ))
        })?;
        if !store.supports_physical_decisions() {
            return Err(OxidbError::NotImplemented {
                feature: "VACUUM requires storage decision semantics".into(),
            });
        }
        let committed_ids =
            self.transaction_manager.committed_tx_ids().iter().map(|id| id.0).collect();
        store.gc(horizon, &committed_ids)?;
        Ok(ExecutionResult::Success)
    }
}
