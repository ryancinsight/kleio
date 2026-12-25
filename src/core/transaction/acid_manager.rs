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
use std::sync::{Arc, Mutex, PoisonError, RwLock};

/// Transaction decisions, locks and undo lists for a separate storage owner
pub struct AcidTransactionManager {
    /// Core transaction manager
    transaction_manager: Arc<Mutex<TransactionManager>>,

    /// Lock manager for isolation
    lock_manager: Arc<Mutex<LockManager>>,

    /// Active transactions with their metadata
    active_transactions: Arc<RwLock<HashMap<TransactionId, TransactionMetadata>>>,
}

/// Who may act on a transaction. Every change happens under the write lock of
/// `active_transactions`, so exactly one caller decides how it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Takes locks and modifications, and may commit or abort.
    Active,
    /// One caller is committing it or undoing its modifications.
    Ending,
    /// A commit or an undo failed. Only an abort may continue.
    MustAbort,
}

#[derive(Debug, Clone)]
struct TransactionMetadata {
    phase: Phase,
    modifications: Vec<Modification>,
    isolation_level: IsolationLevel,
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
        let metadata = TransactionMetadata {
            phase: Phase::Active,
            modifications: Vec::new(),
            isolation_level,
        };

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
        if self.active_transactions.read().unwrap().get(&tx_id).map(|metadata| metadata.phase)
            != Some(Phase::Active)
        {
            return Err(not_active(tx_id));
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
            .filter(|metadata| metadata.phase == Phase::Active)
            .ok_or_else(|| not_active(tx_id))?
            .modifications
            .push(modification);
        Ok(())
    }

    /// Commit a transaction through the write-ahead log and release its locks.
    ///
    /// # Errors
    /// If the log write fails, the transaction keeps its locks and
    /// modifications, and only [`Self::abort_transaction`] can end it. The
    /// commit record may still reach the log, and the abort record after it
    /// then decides.
    pub fn commit_transaction(&self, tx_id: TransactionId) -> Result<(), OxidbError> {
        let ending = self.claim(tx_id, &[Phase::Active])?;
        let mut tx_manager = self.transaction_manager.lock().unwrap();
        tx_manager
            .commit_transaction_by_id(tx_id)
            .map_err(|e| OxidbError::Transaction(format!("Failed to commit transaction: {e}")))?;
        ending.finish();
        Ok(())
    }

    /// Abort a transaction: undo its modifications, newest first, then log the
    /// decision and release its locks.
    ///
    /// This manager holds no rows, so `undo` must restore each one. From the
    /// first undo to the last, the locks stay held and every other call that
    /// would commit, abort or extend the transaction is refused.
    ///
    /// # Errors
    /// If `undo` fails, the locks stay held with that modification and the
    /// older ones, and only another abort can end the transaction. If just the
    /// log write fails, everything is undone and the transaction has ended.
    /// Its record is then durable only after the next successful flush, which
    /// matters if a failed commit came before it.
    pub fn abort_transaction(
        &self,
        tx_id: TransactionId,
        mut undo: impl FnMut(&Modification) -> Result<(), OxidbError>,
    ) -> Result<(), OxidbError> {
        let mut ending = self.claim(tx_id, &[Phase::Active, Phase::MustAbort])?;
        while let Some(newest) = ending.modifications.last() {
            undo(newest)?;
            ending.modifications.pop();
        }
        let mut tx_manager = self.transaction_manager.lock().unwrap();
        let logged = tx_manager.abort_transaction_by_id(tx_id);
        ending.finish();
        logged.map_err(|e| OxidbError::Transaction(format!("Failed to log the abort: {e}")))
    }

    /// Make the caller the only one that ends the transaction.
    fn claim(&self, tx_id: TransactionId, from: &[Phase]) -> Result<Ending<'_>, OxidbError> {
        let mut transactions = self.active_transactions.write().unwrap();
        let metadata = transactions
            .get_mut(&tx_id)
            .filter(|metadata| from.contains(&metadata.phase))
            .ok_or_else(|| not_active(tx_id))?;
        metadata.phase = Phase::Ending;
        let modifications = std::mem::take(&mut metadata.modifications);
        Ok(Ending { manager: self, tx_id, modifications })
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

/// The right to end one transaction, with the modifications not yet undone.
/// Dropped early, by an error or a panic, it returns them and leaves the
/// transaction to a later abort.
struct Ending<'a> {
    manager: &'a AcidTransactionManager,
    tx_id: TransactionId,
    modifications: Vec<Modification>,
}

impl Ending<'_> {
    fn finish(self) {
        self.manager.finish_lock_ownership(self.tx_id);
    }
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        // This also runs while a panic unwinds, where a second one would abort
        // the process. The map itself is never left half changed.
        let mut transactions =
            self.manager.active_transactions.write().unwrap_or_else(PoisonError::into_inner);
        // After `finish` the transaction is gone and nothing remains to do.
        if let Some(metadata) = transactions.get_mut(&self.tx_id) {
            metadata.phase = Phase::MustAbort;
            metadata.modifications = std::mem::take(&mut self.modifications);
        }
    }
}

fn not_active(tx_id: TransactionId) -> OxidbError {
    OxidbError::TransactionNotFound(format!("Transaction {tx_id:?} is not active"))
}

#[cfg(test)]
mod tests;
