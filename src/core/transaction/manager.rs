use crate::core::common::types::TransactionId as CommonTransactionId;
use crate::core::transaction::{Transaction, TransactionState}; // Removed INVALID_LSN, adjusted path
use crate::core::wal::log_manager::LogManager;
use crate::core::wal::log_record::LogRecord;
use crate::core::wal::writer::WalWriter;
use std::collections::HashMap;
use std::io::Error as IoError;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug)]
pub struct TransactionManager {
    active_transactions: HashMap<CommonTransactionId, Transaction>,
    next_transaction_id: CommonTransactionId,
    pub(crate) current_active_transaction_id: Option<CommonTransactionId>, // Made pub(crate)
    committed_tx_ids: Vec<CommonTransactionId>,
    wal_writer: Option<WalWriter>,
    log_manager: Arc<LogManager>,
}

impl Default for TransactionManager {
    fn default() -> Self {
        let default_wal_path = PathBuf::from("default_transaction_manager.wal");
        let wal_config = crate::core::wal::writer::WalWriterConfig::default();
        let wal_writer = WalWriter::new(default_wal_path, wal_config);
        let log_manager = Arc::new(LogManager::default());
        Self {
            active_transactions: HashMap::new(),
            next_transaction_id: CommonTransactionId(1), // Initialize with TransactionId struct
            current_active_transaction_id: None,
            committed_tx_ids: Vec::new(),
            wal_writer: Some(wal_writer),
            log_manager,
        }
    }
}

impl TransactionManager {
    #[must_use]
    pub fn new(wal_writer: WalWriter, log_manager: Arc<LogManager>) -> Self {
        Self {
            active_transactions: HashMap::new(),
            next_transaction_id: CommonTransactionId(1), // Initialize with TransactionId struct
            current_active_transaction_id: None,
            committed_tx_ids: Vec::new(),
            wal_writer: Some(wal_writer),
            log_manager,
        }
    }

    pub(crate) fn new_external(log_manager: Arc<LogManager>) -> Self {
        Self {
            active_transactions: HashMap::new(),
            next_transaction_id: CommonTransactionId(1),
            current_active_transaction_id: None,
            committed_tx_ids: Vec::new(),
            wal_writer: None,
            log_manager,
        }
    }
    pub(crate) fn initialize_physical_epoch(&mut self, committed: Vec<u64>, next: u64) {
        self.committed_tx_ids = committed.into_iter().map(CommonTransactionId).collect();
        self.committed_tx_ids.sort_unstable();
        self.next_transaction_id = CommonTransactionId(next);
    }

    /// Begin a metadata-only transaction. Physical WAL owns all durable decisions.
    pub(crate) fn begin_physical(&mut self) -> Result<Transaction, IoError> {
        self.log_manager.require_write_capacity()?;
        if self.current_active_transaction_id.is_some() || self.next_transaction_id.0 == u64::MAX {
            return Err(IoError::other("Cannot start nested transaction or exhausted ID epoch"));
        }
        let id = self.generate_tx_id();
        let transaction = Transaction::new(id);
        self.active_transactions.insert(id, transaction.clone());
        self.current_active_transaction_id = Some(id);
        Ok(transaction)
    }

    /// Finish only after the physical store confirms its durable marker.
    pub(crate) fn finish_physical_decision(
        &mut self,
        tx_id: CommonTransactionId,
        committed: bool,
    ) -> Result<(), IoError> {
        if self.current_active_transaction_id != Some(tx_id) {
            return Err(IoError::other("Physical decision does not match external transaction"));
        }
        let mut transaction = self.take_for_completion(tx_id, "physical decision")?;
        transaction.set_state(if committed {
            TransactionState::Committed
        } else {
            TransactionState::Aborted
        });
        if committed {
            self.add_committed_tx_id(tx_id);
        }
        Ok(())
    }
    pub fn generate_tx_id(&mut self) -> CommonTransactionId {
        let id = self.next_transaction_id;
        self.next_transaction_id += 1_u64; // Explicitly use u64 for AddAssign
        id
    }

    /// Begins a new transaction
    ///
    /// Creates a new transaction with a unique ID, logs a BEGIN record to the WAL,
    /// and adds it to the active transactions list.
    ///
    /// # Errors
    /// Returns `IoError` if:
    /// - Writing the BEGIN record to the WAL fails
    /// - Flushing the WAL fails
    pub fn begin_transaction(&mut self) -> Result<Transaction, IoError> {
        let id: CommonTransactionId = self.generate_tx_id(); // id is CommonTransactionId
        let mut transaction = Transaction::new(id); // Pass TransactionId struct

        let lsn = self.log_manager.next_lsn();
        let begin_log_record = LogRecord::BeginTransaction {
            lsn,
            tx_id: transaction.id, // Already CommonTransactionId
        };
        transaction.prev_lsn = lsn;

        self.wal_writer
            .as_mut()
            .ok_or_else(|| IoError::other("No logical WAL in physical authority"))?
            .add_record(&begin_log_record)?; // This can fail
        self.wal_writer
            .as_mut()
            .ok_or_else(|| IoError::other("No logical WAL in physical authority"))?
            .flush()?; // Ensure WAL is written for tests

        self.active_transactions.insert(id, transaction.clone());
        self.current_active_transaction_id = Some(id);
        Ok(transaction)
    }

    // Method to begin a transaction with a specific ID, e.g., for Tx0 auto-commit
    pub fn begin_transaction_with_id(
        &mut self,
        tx_id: CommonTransactionId,
    ) -> Result<Transaction, IoError> {
        if self.active_transactions.contains_key(&tx_id)
            || self.current_active_transaction_id.is_some()
        {
            // Or handle more gracefully depending on desired behavior for nested/overlapping auto-commits
            return Err(IoError::other(
                "Cannot begin specific transaction; another is active or ID exists.",
            ));
        }

        let mut transaction = Transaction::new(tx_id);

        if tx_id != CommonTransactionId(0) {
            // Only log BeginTransaction for non-Tx0
            let lsn = self.log_manager.next_lsn();
            let begin_log_record = LogRecord::BeginTransaction { lsn, tx_id: transaction.id };
            transaction.prev_lsn = lsn;
            self.wal_writer
                .as_mut()
                .ok_or_else(|| IoError::other("No logical WAL in physical authority"))?
                .add_record(&begin_log_record)?;
        } else {
            // For Tx0 (auto-commit), its conceptual "begin" doesn't need a log record in TM's WAL.
            // Its operations will be logged, then a Commit/Rollback for Tx0.
            // prev_lsn for Tx0 will be set by its first actual operation's LSN.
            // Or, more consistently, QueryExecutor::handle_commit_transaction for Tx0
            // should use the LSN of the *last data operation* as prev_lsn for the physical commit WAL entry.
            // For now, let's ensure prev_lsn for Tx0 is handled by its first data op,
            // or correctly set by QueryExecutor::handle_commit_transaction.
            // The current handle_commit_transaction uses active_tx.prev_lsn, which for Tx0
            // would be 0 if not set by a data op, or the LSN of the Begin Tx0 if it was logged.
            // Let's ensure prev_lsn is 0 for a fresh Tx0.
            transaction.prev_lsn = self.log_manager.current_lsn(); // Or a more specific initial LSN for Tx0
        }

        // For Tx0 auto-commit, immediate flush might be debated, but for safety/testing:
        // if tx_id == CommonTransactionId(0) { // Flushing moved to execute_command logic if needed
        //     self.wal_writer.as_mut().ok_or_else(|| IoError::other("No logical WAL in physical authority"))?.flush()?;
        // }

        self.active_transactions.insert(tx_id, transaction.clone());
        self.current_active_transaction_id = Some(tx_id);
        Ok(transaction)
    }

    #[must_use]
    pub fn get_active_transaction(&self) -> Option<&Transaction> {
        self.current_active_transaction_id.and_then(|id| self.active_transactions.get(&id))
    }

    pub fn get_active_transaction_mut(&mut self) -> Option<&mut Transaction> {
        self.current_active_transaction_id.and_then(move |id| self.active_transactions.get_mut(&id))
    }

    #[must_use]
    pub const fn current_active_transaction_id(&self) -> Option<CommonTransactionId> {
        // Use CommonTransactionId
        self.current_active_transaction_id
    }

    /// Commits the current active transaction
    ///
    /// Logs a COMMIT record to the WAL, removes the transaction from active transactions,
    /// and marks it as committed.
    ///
    /// # Errors
    /// Returns `IoError` if:
    /// - No active transaction exists
    /// - Transaction not found in active transactions
    /// - Writing the COMMIT record to the WAL fails
    pub fn commit_transaction(&mut self) -> Result<(), IoError> {
        let Some(tx_id) = self.current_active_transaction_id else {
            return Ok(());
        };
        let result = self.commit_transaction_by_id(tx_id);
        if result.is_err() {
            // Implicit statements all use ID 0. A failed one must not block the next.
            self.active_transactions.remove(&tx_id);
        }
        result
    }

    /// Commit one transaction. After a failed log write it stays active, so that
    /// an abort can log its own decision.
    pub(crate) fn commit_transaction_by_id(
        &mut self,
        tx_id: CommonTransactionId,
    ) -> Result<(), IoError> {
        let mut transaction = self.take_for_completion(tx_id, "commit")?;

        let lsn = self.log_manager.next_lsn();
        // Note: The LogRecord::CommitTransaction's prev_lsn is the LSN of the *previous*
        // log record for this transaction. This is already stored in transaction.prev_lsn.
        let commit_log_record = LogRecord::CommitTransaction {
            lsn,
            tx_id: transaction.id,
            prev_lsn: transaction.prev_lsn, // Use the LSN of the prior record for this txn
        };

        let logged = self
            .wal_writer
            .as_mut()
            .ok_or_else(|| IoError::other("No logical WAL in physical authority"))
            .and_then(|writer| writer.add_record(&commit_log_record));
        transaction.prev_lsn = lsn; // Update transaction's prev_lsn to this commit record's LSN
        if let Err(error) = logged {
            // The writer keeps the record and writes it with the next flush. An
            // abort must still be able to log its own decision after it.
            self.active_transactions.insert(tx_id, transaction);
            return Err(error);
        }

        transaction.set_state(TransactionState::Committed);
        self.add_committed_tx_id(tx_id);

        Ok(())
    }

    /// Aborts the current active transaction
    ///
    /// Logs an ABORT record to the WAL, removes the transaction from active transactions,
    /// and marks it as aborted.
    ///
    /// # Errors
    /// Returns `IoError` if:
    /// - No active transaction exists
    /// - Transaction not found in active transactions
    /// - Writing the ABORT record to the WAL fails
    pub fn abort_transaction(&mut self) -> Result<(), IoError> {
        self.current_active_transaction_id
            .map_or(Ok(()), |tx_id| self.abort_transaction_by_id(tx_id))
    }

    pub(crate) fn abort_transaction_by_id(
        &mut self,
        tx_id: CommonTransactionId,
    ) -> Result<(), IoError> {
        let mut transaction = self.take_for_completion(tx_id, "abort")?;

        let lsn = self.log_manager.next_lsn();
        let abort_log_record = LogRecord::AbortTransaction {
            lsn,
            tx_id: transaction.id,
            prev_lsn: transaction.prev_lsn, // LSN of the prior record for this txn
        };

        // Attempt to write to WAL. If this fails, the transaction is still considered aborted locally.
        // The recovery process would handle inconsistencies if the abort record isn't durable.
        self.wal_writer
            .as_mut()
            .ok_or_else(|| IoError::other("No logical WAL in physical authority"))?
            .add_record(&abort_log_record)?;
        self.wal_writer
            .as_mut()
            .ok_or_else(|| IoError::other("No logical WAL in physical authority"))?
            .flush()?; // Ensure WAL is written for tests

        transaction.prev_lsn = lsn; // Update transaction's prev_lsn to this abort record's LSN
        transaction.set_state(TransactionState::Aborted);
        // Do not add to committed_tx_ids.
        // The transaction (and its undo_log) is removed.
        // Executor is responsible for using the undo_log *before* calling this.
        Ok(())
    }

    fn take_for_completion(
        &mut self,
        tx_id: CommonTransactionId,
        operation: &str,
    ) -> Result<Transaction, IoError> {
        // Finishing a non-selected transaction leaves the legacy current pointer unchanged.
        if self.current_active_transaction_id == Some(tx_id) {
            self.current_active_transaction_id = None;
        }
        self.active_transactions.remove(&tx_id).ok_or_else(|| {
            IoError::new(
                std::io::ErrorKind::NotFound,
                format!("Transaction {tx_id} not found in active transactions during {operation}."),
            )
        })
    }

    #[must_use]
    pub fn is_committed(&self, tx_id: CommonTransactionId) -> bool {
        // Use CommonTransactionId
        self.committed_tx_ids.binary_search(&tx_id).is_ok()
    }

    #[must_use]
    /// The greatest committed ID in the current physical epoch. The committed
    /// set is sorted; no snapshot allocation is needed for a revision check.
    pub(crate) fn latest_committed_tx_id(&self) -> u64 {
        self.committed_tx_ids.last().map_or(0, |id| id.0)
    }

    /// Borrow the immutable committed set while the manager is exclusively
    /// owned by the executor, avoiding a temporary cloned snapshot.
    pub(crate) fn committed_tx_ids(&self) -> &[CommonTransactionId] {
        &self.committed_tx_ids
    }

    pub fn get_committed_tx_ids_snapshot(&self) -> Vec<CommonTransactionId> {
        // Use CommonTransactionId
        self.committed_tx_ids.clone()
    }

    pub fn add_committed_tx_id(&mut self, tx_id: CommonTransactionId) {
        // Use CommonTransactionId
        if let Err(position) = self.committed_tx_ids.binary_search(&tx_id) {
            self.committed_tx_ids.insert(position, tx_id);
        }
    }

    /// Whether this manager still admits an earlier transaction view.
    pub(crate) fn has_active_transactions(&self) -> bool {
        !self.active_transactions.is_empty()
    }

    #[must_use]
    pub fn get_oldest_active_tx_id(&self) -> Option<CommonTransactionId> {
        // Use CommonTransactionId
        self.active_transactions.values().map(|tx| tx.id).min()
    }

    #[must_use]
    pub const fn get_next_transaction_id_peek(&self) -> CommonTransactionId {
        // Use CommonTransactionId
        self.next_transaction_id
    }

    // #[cfg(test)]
    // pub(crate) fn set_current_active_transaction_id_for_test(&mut self, tx_id: Option<CommonTransactionId>) {
    //     self.current_active_transaction_id = tx_id;
    // }

    // This is the old rollback, which doesn't log. Replaced by abort_transaction.
    // pub fn rollback_transaction(&mut self) {
    //     if let Some(id) = self.current_active_transaction_id.take() {
    //         if let Some(mut transaction) = self.active_transactions.remove(&id) {
    //             transaction.set_state(TransactionState::Aborted);
    //         }
    //     }
    // }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Use the fully qualified path for TransactionId from common::types if that's what LogRecord uses
    // or ensure LogRecord's TransactionId is the one from common::types.
    // For LogRecord tests, its internal TransactionId (u32) was used.
    // Here, CommonTransactionId (u64) is used for manager's maps.
    // LogRecord itself uses crate::core::common::types::TransactionId which is u64.
    // TransactionId from common::types is TransactionId(u64).
    // LogRecord variants use this TransactionId.
    use crate::core::wal::log_manager::LogManager;
    use crate::core::wal::log_record::LogRecord;
    use crate::core::wal::writer::WalWriter;
    // Removed unused CommonTransactionId_Test alias
    use std::fs::{self, File};
    use std::io::{BufReader, Error as IoError, ErrorKind as IoErrorKind, Read};
    use std::path::{Path, PathBuf};
    use std::sync::Arc; // For Arc<LogManager>

    // Helper function to clean up a directory
    fn cleanup_dir(path: &Path) {
        // Now specifically cleans the test's own directory
        if path.exists() {
            let _ = fs::remove_dir_all(path);
        }
    }

    fn read_records_from_file(path: &Path) -> Result<Vec<LogRecord>, IoError> {
        let file = File::open(path)?;
        let mut reader = BufReader::new(file);
        let mut records = Vec::new();
        loop {
            let mut len_bytes = [0u8; 4];
            match reader.read_exact(&mut len_bytes) {
                Ok(_) => (),
                Err(ref e) if e.kind() == IoErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }
            let len = u32::from_be_bytes(len_bytes);
            if len == 0 {
                break;
            }
            let mut record_bytes = vec![0u8; len as usize];
            reader.read_exact(&mut record_bytes)?;
            let record: LogRecord =
                crate::core::common::bincode_compat::deserialize(&mut record_bytes.as_slice())
                    .map_err(|e| {
                        IoError::new(
                            IoErrorKind::InvalidData,
                            format!("Deserialization failed: {}", e),
                        )
                    })?;
            records.push(record);
        }
        Ok(records)
    }

    const TEST_WAL_BASE_DIR: &str = "test_tm_wal_files_isolated/";

    fn setup_test_tm(test_name: &str) -> (TransactionManager, PathBuf, PathBuf) {
        let base_dir = PathBuf::from(TEST_WAL_BASE_DIR);
        let test_specific_dir = base_dir.join(test_name);

        if test_specific_dir.exists() {
            cleanup_dir(&test_specific_dir); // Clean up from previous run if necessary
        }
        fs::create_dir_all(&test_specific_dir)
            .expect("Failed to create test-specific WAL directory.");

        let wal_path = test_specific_dir.join("test.wal");
        // cleanup_file(&wal_path); // Not needed as whole dir is cleaned

        let wal_config = crate::core::wal::writer::WalWriterConfig::default();
        let wal_writer = WalWriter::new(wal_path.clone(), wal_config);
        let log_manager = Arc::new(LogManager::new());
        (TransactionManager::new(wal_writer, log_manager), wal_path, test_specific_dir)
    }

    #[test]
    fn test_begin_transaction_logs_record() {
        let (mut manager, wal_path, test_dir_path) = setup_test_tm("begin_tx_logs");

        let transaction_result = manager.begin_transaction();
        assert!(transaction_result.is_ok());
        let transaction = transaction_result.unwrap();
        let tx_id_val = transaction.id;

        assert_eq!(transaction.prev_lsn, 0, "Transaction's prev_lsn should be 0 (first LSN)");

        let records = read_records_from_file(&wal_path).expect("Should read WAL records");
        assert_eq!(records.len(), 1, "Should be one BeginTransaction log record");

        match records.first() {
            Some(LogRecord::BeginTransaction { lsn, tx_id }) => {
                assert_eq!(*lsn, 0, "LSN of BeginTransaction should be 0");
                assert_eq!(*tx_id, tx_id_val, "Transaction ID should match"); // tx_id_val is TransactionId
            }
            other => panic!("Expected BeginTransaction, got {:?}", other),
        }
        cleanup_dir(&test_dir_path);
    }

    #[test]
    fn test_commit_transaction_writes_correct_log_record() {
        let (mut manager, wal_path, test_dir_path) = setup_test_tm("commit_tx_correct_log");

        let begin_tx = manager.begin_transaction().unwrap();
        let tx_id_val = begin_tx.id; // This is TransactionId
        let begin_lsn = begin_tx.prev_lsn;

        let commit_result = manager.commit_transaction();
        assert!(commit_result.is_ok(), "Commit should succeed. Error: {:?}", commit_result.err());

        let records = read_records_from_file(&wal_path).expect("Should read WAL records");
        assert_eq!(records.len(), 2, "Should be two log records: Begin and Commit");

        match records.first() {
            Some(LogRecord::BeginTransaction { lsn, tx_id }) => {
                assert_eq!(*lsn, begin_lsn);
                assert_eq!(*tx_id, tx_id_val); // Compare TransactionId with TransactionId
            }
            other => panic!("Expected BeginTransaction at index 0, got {:?}", other),
        }

        match records.get(1) {
            Some(LogRecord::CommitTransaction { lsn, tx_id, prev_lsn }) => {
                assert_eq!(*lsn, begin_lsn + 1, "Commit LSN should be Begin LSN + 1");
                assert_eq!(*tx_id, tx_id_val); // Compare TransactionId
                assert_eq!(*prev_lsn, begin_lsn, "Commit's prev_lsn should be Begin's LSN");
            }
            other => panic!("Expected CommitTransaction at index 1, got {:?}", other),
        }

        assert!(manager.is_committed(tx_id_val)); // Pass TransactionId
        cleanup_dir(&test_dir_path);
    }

    #[test]
    fn test_abort_transaction_logs_record() {
        let (mut manager, wal_path, test_dir_path) = setup_test_tm("abort_tx_logs");

        let begin_tx = manager.begin_transaction().unwrap();
        let tx_id_val = begin_tx.id; // This is TransactionId
        let begin_lsn = begin_tx.prev_lsn;

        let abort_result = manager.abort_transaction();
        assert!(abort_result.is_ok(), "Abort should succeed. Error: {:?}", abort_result.err());

        let records = read_records_from_file(&wal_path).expect("Should read WAL records");
        assert_eq!(records.len(), 2, "Should be two log records: Begin and Abort");

        match records.get(1) {
            Some(LogRecord::AbortTransaction { lsn, tx_id, prev_lsn }) => {
                assert_eq!(*lsn, begin_lsn + 1, "Abort LSN should be Begin LSN + 1");
                assert_eq!(*tx_id, tx_id_val); // Compare TransactionId
                assert_eq!(*prev_lsn, begin_lsn, "Abort's prev_lsn should be Begin's LSN");
            }
            other => panic!("Expected AbortTransaction at index 1, got {:?}", other),
        }
        assert!(!manager.is_committed(tx_id_val)); // Pass TransactionId
        assert!(!manager.active_transactions.contains_key(&tx_id_val)); // Use TransactionId for get
        cleanup_dir(&test_dir_path);
    }

    #[test]
    fn test_commit_transaction_fails_if_wal_write_fails() {
        let base_dir = PathBuf::from(TEST_WAL_BASE_DIR);
        let test_specific_dir = base_dir.join("commit_fail_dir");
        if test_specific_dir.exists() {
            cleanup_dir(&test_specific_dir);
        }
        // Do not create the directory, make WalWriter::new use a path that will fail on open/create
        // To make it fail, we make the *parent* a file, or make the path itself a directory.
        // Let's make the path itself a directory for WalWriter to fail.
        fs::create_dir_all(&test_specific_dir).expect("Should create dir to cause WAL write fail");

        let wal_config = crate::core::wal::writer::WalWriterConfig {
            max_buffer_size: 1,      // Small buffer to force flush
            flush_interval_ms: None, // Disable periodic to isolate failure
        };
        let wal_writer = WalWriter::new(test_specific_dir.clone(), wal_config); // WalWriter will try to open this directory as a file
        let log_manager = Arc::new(LogManager::new());
        let mut manager = TransactionManager::new(wal_writer, log_manager);

        // Begin transaction might also fail if it tries to flush to a directory
        let begin_result = manager.begin_transaction();
        if let Ok(transaction) = begin_result {
            let tx_id_val = transaction.id;
            let commit_result = manager.commit_transaction();
            assert!(commit_result.is_err(), "Commit should fail due to WAL write error");
            assert!(!manager.is_committed(tx_id_val));
        }
        cleanup_dir(&test_specific_dir); // Clean up the created directory
    }

    #[test]
    fn a_failed_implicit_commit_does_not_block_the_next_statement() {
        // A directory in the log's place makes every write fail.
        let directory = tempfile::tempdir().unwrap();
        let writer = WalWriter::new(directory.path().to_path_buf(), Default::default());
        let mut manager = TransactionManager::new(writer, Arc::new(LogManager::new()));
        for _ in 0..2 {
            manager.begin_transaction_with_id(CommonTransactionId(0)).unwrap();
            assert!(manager.commit_transaction().is_err());
        }
    }

    #[test]
    fn test_prev_lsn_after_begin_transaction() {
        let (mut manager, _wal_path, test_dir_path) = setup_test_tm("prev_lsn_begin");

        // LSNs start from 0. First call to next_lsn() in begin_transaction will return 0.
        let expected_begin_lsn = 0;

        let transaction_result = manager.begin_transaction();
        assert!(transaction_result.is_ok(), "begin_transaction failed");
        let transaction = transaction_result.unwrap();

        assert_eq!(
            transaction.prev_lsn, expected_begin_lsn,
            "Transaction.prev_lsn should be updated to the LSN of the BeginTransaction record."
        );

        // Verify that the LogManager's counter has advanced.
        // current_lsn() returns the *next* LSN to be allocated if called after fetch_add.
        // So, if 0 was allocated, current_lsn (which loads the atomic) should be 1.
        assert_eq!(
            manager.log_manager.current_lsn(),
            expected_begin_lsn + 1,
            "LogManager current_lsn should have advanced past the allocated LSN."
        );

        // Begin another transaction to see LSN increment
        let expected_next_begin_lsn = 1;
        let next_transaction_result = manager.begin_transaction();
        assert!(next_transaction_result.is_ok(), "Second begin_transaction failed");
        let next_transaction = next_transaction_result.unwrap();
        assert_eq!(
            next_transaction.prev_lsn, expected_next_begin_lsn,
            "Second Transaction.prev_lsn should be updated to the next LSN."
        );
        assert_eq!(
            manager.log_manager.current_lsn(),
            expected_next_begin_lsn + 1,
            "LogManager current_lsn should have advanced again."
        );

        cleanup_dir(&test_dir_path);
    }
}
