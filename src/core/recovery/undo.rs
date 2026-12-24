//! ARIES Undo Phase Implementation
//!
//! The Undo phase is the third and final phase of the ARIES recovery algorithm.
//! It undoes the effects of transactions that were active at the time of the crash,
//! ensuring that only committed transactions remain in the database.
//!
//! Key responsibilities:
//! - Process active transactions identified during the Analysis phase
//! - Traverse the log backwards using the prevLSN chain
//! - Generate Compensation Log Records (CLRs) for each undo operation
//! - Continue until all active transactions are fully undone
//! - Handle nested transactions and savepoints if supported

use super::redo::RedoPhase;
use crate::core::common::types::{Lsn, TransactionId};
use crate::core::recovery::tables::TransactionTable;
use crate::core::recovery::types::{RecoveryError, RecoveryState};
use crate::core::storage::engine::buffer_pool_manager::BufferPoolManager;
use crate::core::wal::log_record::LogRecord;
use crate::core::wal::reader::WalReader;
use crate::core::wal::writer::{WalWriter, WalWriterConfig};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Statistics collected during the Undo phase.
#[derive(Debug, Clone)]
pub struct UndoStatistics {
    /// Number of transactions that needed to be undone
    pub transactions_undone: usize,
    /// Number of log records processed during undo
    pub records_processed: usize,
    /// Number of CLRs (Compensation Log Records) generated
    pub clrs_generated: usize,
    /// Current state of the undo phase
    pub state: RecoveryState,
}

impl UndoStatistics {
    /// Creates new empty undo statistics.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            transactions_undone: 0,
            records_processed: 0,
            clrs_generated: 0,
            state: RecoveryState::NotStarted,
        }
    }
}

impl Default for UndoStatistics {
    fn default() -> Self {
        Self::new()
    }
}

/// The Undo phase implementation for ARIES recovery.
pub struct UndoPhase {
    /// Transaction table from the Analysis phase
    transaction_table: TransactionTable,
    /// Buffer pool manager for page operations
    buffer_pool: Option<Arc<Mutex<BufferPoolManager>>>,
    /// Current state of the undo phase
    state: RecoveryState,
    /// Statistics collected during undo
    statistics: UndoStatistics,
}

impl UndoPhase {
    /// Creates a new Undo phase with the given transaction table.
    #[must_use]
    pub fn new(transaction_table: TransactionTable) -> Self {
        Self {
            transaction_table,
            buffer_pool: None,
            state: RecoveryState::NotStarted,
            statistics: UndoStatistics::new(),
        }
    }

    /// Sets the buffer pool manager for page operations
    pub fn set_buffer_pool(&mut self, buffer_pool: Arc<Mutex<BufferPoolManager>>) {
        self.buffer_pool = Some(buffer_pool);
    }

    /// Undo supported slotted-page mutations in descending log order after
    /// redo, under exclusive recovery ownership. On an I/O error restart
    /// from analysis and redo, since the durable prefix may have advanced.
    pub fn undo<P: AsRef<Path>>(&mut self, wal_path: P) -> Result<(), RecoveryError> {
        self.state = RecoveryState::Undo;
        self.statistics = UndoStatistics::new();
        self.statistics.state = RecoveryState::Undo;
        let mut work = std::collections::BTreeMap::new();
        let invalid =
            || RecoveryError::UndoError("Missing, foreign or nondecreasing undo link".into());
        for (_, tx) in self.transaction_table.active_transactions() {
            if work.insert(tx.last_lsn, (tx.tx_id, tx.last_lsn)).is_some() {
                return Err(invalid());
            }
        }
        if !work.is_empty() {
            let path = wal_path.as_ref();
            let reader = WalReader::with_defaults(path);
            let mut records = HashMap::new();
            let mut high = 0;
            for entry in
                reader.iter_records().map_err(|e| RecoveryError::WalError(e.to_string()))?
            {
                let record = entry.map_err(|e| RecoveryError::WalError(e.to_string()))?;
                high = self.extract_lsn(&record);
                if records.insert(high, record).is_some() {
                    return Err(invalid());
                }
            }
            let mut writer = WalWriter::new(path.to_path_buf(), WalWriterConfig::default());
            let mut append = |record: &LogRecord| -> Result<(), RecoveryError> {
                writer.add_record(record)?;
                writer.flush()?;
                Ok(())
            };
            while let Some((cursor, (tx_id, mut head))) = work.pop_last() {
                let record = records.get(&cursor).ok_or_else(invalid)?;
                if !self.record_belongs_to_transaction(record, tx_id) {
                    return Err(invalid());
                }
                let next = match record {
                    LogRecord::BeginTransaction { .. } => {
                        high = high.checked_add(1).ok_or_else(invalid)?;
                        append(&LogRecord::AbortTransaction { lsn: high, tx_id, prev_lsn: head })?;
                        self.statistics.transactions_undone += 1;
                        continue;
                    }
                    LogRecord::CompensationLogRecord {
                        next_undo_lsn: Some(next),
                        undone_lsn,
                        ..
                    } => {
                        let original = records.get(undone_lsn).ok_or_else(invalid)?;
                        let pool = self.buffer_pool.as_ref().ok_or_else(invalid)?;
                        RedoPhase::compensate(pool, original, record, false)?;
                        *next
                    }
                    LogRecord::InsertRecord { page_id, slot_id, .. }
                    | LogRecord::UpdateRecord { page_id, slot_id, .. }
                    | LogRecord::DeleteRecord { page_id, slot_id, .. } => {
                        let pool = self.buffer_pool.as_ref().ok_or_else(|| {
                            RecoveryError::UndoError(
                                "Undo requires the recovered buffer pool".into(),
                            )
                        })?;
                        let prev = self
                            .extract_prev_lsn(record)
                            .filter(|p| {
                                *p < cursor
                                    && records.get(p).is_some_and(|r| {
                                        self.record_belongs_to_transaction(r, tx_id)
                                    })
                            })
                            .ok_or_else(invalid)?;
                        let data = match record {
                            LogRecord::UpdateRecord { old_record_data, .. }
                            | LogRecord::DeleteRecord { old_record_data, .. } => {
                                old_record_data.clone()
                            }
                            _ => Vec::new(),
                        };
                        high = high.checked_add(1).ok_or_else(invalid)?;
                        let clr = LogRecord::CompensationLogRecord {
                            lsn: high,
                            tx_id,
                            page_id: *page_id,
                            slot_id: Some(*slot_id),
                            undone_lsn: cursor,
                            data_for_redo_of_undo: data,
                            prev_lsn: head,
                            next_undo_lsn: Some(prev),
                        };
                        RedoPhase::compensate(pool, record, &clr, true)?;
                        append(&clr)?;
                        RedoPhase::compensate(pool, record, &clr, false)?;
                        self.statistics.clrs_generated += 1;
                        self.statistics.records_processed += 1;
                        head = high;
                        prev
                    }
                    _ => {
                        return Err(RecoveryError::UndoError(
                            "Unsupported record on active undo chain".into(),
                        ))
                    }
                };
                if next >= cursor || work.insert(next, (tx_id, head)).is_some() {
                    return Err(invalid());
                }
            }
        }
        self.state = RecoveryState::Completed;
        self.statistics.state = RecoveryState::Completed;
        Ok(())
    }

    /// Checks if a log record belongs to the specified transaction.
    fn record_belongs_to_transaction(&self, record: &LogRecord, tx_id: TransactionId) -> bool {
        match record {
            LogRecord::BeginTransaction { tx_id: record_tx_id, .. }
            | LogRecord::CommitTransaction { tx_id: record_tx_id, .. }
            | LogRecord::AbortTransaction { tx_id: record_tx_id, .. }
            | LogRecord::InsertRecord { tx_id: record_tx_id, .. }
            | LogRecord::DeleteRecord { tx_id: record_tx_id, .. }
            | LogRecord::UpdateRecord { tx_id: record_tx_id, .. }
            | LogRecord::NewPage { tx_id: record_tx_id, .. }
            | LogRecord::CompensationLogRecord { tx_id: record_tx_id, .. } => {
                *record_tx_id == tx_id
            }
            LogRecord::CheckpointBegin { .. } | LogRecord::CheckpointEnd { .. } => false,
        }
    }

    /// Extracts the LSN from a log record.
    const fn extract_lsn(&self, record: &LogRecord) -> Lsn {
        match record {
            LogRecord::BeginTransaction { lsn, .. }
            | LogRecord::CommitTransaction { lsn, .. }
            | LogRecord::AbortTransaction { lsn, .. }
            | LogRecord::InsertRecord { lsn, .. }
            | LogRecord::DeleteRecord { lsn, .. }
            | LogRecord::UpdateRecord { lsn, .. }
            | LogRecord::NewPage { lsn, .. }
            | LogRecord::CompensationLogRecord { lsn, .. }
            | LogRecord::CheckpointBegin { lsn, .. }
            | LogRecord::CheckpointEnd { lsn, .. } => *lsn,
        }
    }

    /// Extracts the previous LSN from a log record.
    const fn extract_prev_lsn(&self, record: &LogRecord) -> Option<Lsn> {
        match record {
            LogRecord::CommitTransaction { prev_lsn, .. }
            | LogRecord::AbortTransaction { prev_lsn, .. }
            | LogRecord::InsertRecord { prev_lsn, .. }
            | LogRecord::DeleteRecord { prev_lsn, .. }
            | LogRecord::UpdateRecord { prev_lsn, .. }
            | LogRecord::NewPage { prev_lsn, .. } => Some(*prev_lsn),
            LogRecord::BeginTransaction { .. }
            | LogRecord::CompensationLogRecord { .. }
            | LogRecord::CheckpointBegin { .. }
            | LogRecord::CheckpointEnd { .. } => None,
        }
    }

    /// Returns the current state of the undo phase.
    #[must_use]
    pub const fn get_state(&self) -> &RecoveryState {
        &self.state
    }

    /// Returns the statistics collected during the undo phase.
    #[must_use]
    pub const fn get_statistics(&self) -> &UndoStatistics {
        &self.statistics
    }

    /// Returns information about buffer pool usage.
    #[must_use]
    pub fn cache_size(&self) -> usize {
        self.buffer_pool
            .as_ref()
            .map_or(0, |pool| pool.lock().unwrap_or_else(|p| p.into_inner()).resident_page_count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::common::types::ids::{PageId, SlotId};
    use crate::core::common::types::TransactionId;
    use crate::core::recovery::types::TransactionInfo;
    use crate::core::wal::log_record::LogRecord;
    use crate::core::wal::writer::{WalWriter, WalWriterConfig};
    use tempfile::NamedTempFile;

    fn create_test_wal_with_records(records: Vec<LogRecord>) -> NamedTempFile {
        let temp_file = NamedTempFile::new().unwrap();
        let config = WalWriterConfig::default();
        let mut writer = WalWriter::new(temp_file.path().to_path_buf(), config);

        for record in records {
            writer.add_record(&record).unwrap();
        }
        writer.flush().unwrap();

        temp_file
    }

    #[test]
    fn test_undo_phase_creation() {
        let mut transaction_table = TransactionTable::new();
        let tx_info = TransactionInfo::new_active(TransactionId(1), 100);
        transaction_table.insert(tx_info);

        let undo_phase = UndoPhase::new(transaction_table);

        assert_eq!(undo_phase.get_state(), &RecoveryState::NotStarted);
        assert_eq!(undo_phase.cache_size(), 0);
        assert_eq!(undo_phase.get_statistics().transactions_undone, 0);
    }

    #[test]
    fn test_undo_phase_no_active_transactions() {
        let transaction_table = TransactionTable::new(); // Empty table
        let mut undo_phase = UndoPhase::new(transaction_table);

        let temp_file = create_test_wal_with_records(vec![]);
        let result = undo_phase.undo(temp_file.path());

        assert!(result.is_ok());
        assert_eq!(undo_phase.get_state(), &RecoveryState::Completed);
        assert_eq!(undo_phase.get_statistics().transactions_undone, 0);
    }

    #[test]
    fn test_undo_phase_with_active_transaction() {
        let tx_id = TransactionId(1);
        use crate::core::storage::engine::heap::table_page::TablePage;
        use crate::core::storage::engine::{DiskManager, Page, PageType, PAGE_SIZE};
        let dir = tempfile::tempdir().unwrap();
        let mut disk = DiskManager::open(dir.path().join("pages")).unwrap();
        let page_id = disk.allocate_page().unwrap();
        let mut page = Page::new(page_id, PageType::Data);
        TablePage::init(&mut page.data).unwrap();
        TablePage::insert_record(&mut page.data, b"kept").unwrap();
        let slot_id = TablePage::insert_record(&mut page.data, &[4, 5, 6]).unwrap();
        page.set_lsn(3);
        disk.write_page(page_id, &page.serialize().unwrap()).unwrap();
        let disk = Arc::new(Mutex::new(disk));
        let pool = Arc::new(Mutex::new(BufferPoolManager::new(1, disk.clone())));

        // Create a transaction table with one active transaction
        let mut transaction_table = TransactionTable::new();
        let tx_info = TransactionInfo::new_active(tx_id, 3); // Last LSN is 3
        transaction_table.insert(tx_info);

        // Create WAL records for the transaction
        let records = vec![
            LogRecord::BeginTransaction { lsn: 1, tx_id },
            LogRecord::InsertRecord {
                lsn: 2,
                tx_id,
                page_id,
                slot_id,
                record_data: vec![1, 2, 3],
                prev_lsn: 1,
            },
            LogRecord::UpdateRecord {
                lsn: 3,
                tx_id,
                page_id,
                slot_id,
                old_record_data: vec![1, 2, 3],
                new_record_data: vec![4, 5, 6],
                prev_lsn: 2,
            },
        ];

        let temp_file = create_test_wal_with_records(records);
        let mut undo_phase = UndoPhase::new(transaction_table);

        let before = std::fs::read(temp_file.path()).unwrap();
        assert!(undo_phase.undo(temp_file.path()).is_err());
        assert_eq!(std::fs::read(temp_file.path()).unwrap(), before);
        undo_phase.set_buffer_pool(pool.clone());
        let result = undo_phase.undo(temp_file.path());

        // Test assertions

        assert!(result.is_ok());
        assert_eq!(undo_phase.get_state(), &RecoveryState::Completed);
        assert_eq!(undo_phase.get_statistics().transactions_undone, 1);
        assert_eq!(undo_phase.get_statistics().records_processed, 2); // Insert and Update
        assert_eq!(undo_phase.get_statistics().clrs_generated, 2);
        assert!(pool.lock().unwrap().unpin_page(page_id, false).is_err());
        // Simulate losing every dirty page immediately after compensation.
        drop(undo_phase);
        drop(pool);
        let mut dirty = crate::core::recovery::DirtyPageTable::new();
        dirty.insert(page_id, 2);
        let mut redo = RedoPhase::new(dirty);
        let pool = Arc::new(Mutex::new(BufferPoolManager::new(1, disk.clone())));
        redo.set_buffer_pool(pool.clone());
        for _ in 0..2 {
            redo.redo(temp_file.path()).unwrap();
        }
        pool.lock().unwrap().flush_page(page_id).unwrap();
        let mut bytes = [0; PAGE_SIZE];
        disk.lock().unwrap().read_page(page_id, &mut bytes).unwrap();
        let actual = Page::deserialize(&bytes).unwrap();
        assert_eq!(actual.get_lsn(), 5);
        assert_eq!(TablePage::get_record(&actual.data, SlotId(0)).unwrap().unwrap(), b"kept");
        assert!(TablePage::get_record(&actual.data, slot_id).unwrap().is_none());
        let history = WalReader::with_defaults(temp_file.path()).read_all_records().unwrap();
        assert_eq!(
            history.last(),
            Some(&LogRecord::AbortTransaction { lsn: 6, prev_lsn: 5, tx_id })
        );
    }

    #[test]
    fn recovery_restores_deleted_and_shortened_rows_and_rejects_torn_undo() {
        use crate::core::storage::engine::heap::table_page::TablePage;
        use crate::core::storage::engine::{DiskManager, Page, PageType, PAGE_SIZE};
        let dir = tempfile::tempdir().unwrap();
        let mut disk = DiskManager::open(dir.path().join("pages")).unwrap();
        let page_id = disk.allocate_page().unwrap();
        let mut page = Page::new(page_id, PageType::Data);
        TablePage::init(&mut page.data).unwrap();
        let a = TablePage::insert_record(&mut page.data, b"was deleted").unwrap();
        let b = TablePage::insert_record(&mut page.data, b"x").unwrap();
        TablePage::insert_record(&mut page.data, b"unchanged").unwrap();
        TablePage::delete_record(&mut page.data, a).unwrap();
        page.set_lsn(12);
        disk.write_page(page_id, &page.serialize().unwrap()).unwrap();
        let disk = Arc::new(Mutex::new(disk));
        let pool = Arc::new(Mutex::new(BufferPoolManager::new(1, disk.clone())));
        let tx_id = TransactionId(4);
        let wal = create_test_wal_with_records(vec![
            LogRecord::BeginTransaction { lsn: 10, tx_id },
            LogRecord::DeleteRecord {
                lsn: 11,
                tx_id,
                page_id,
                slot_id: a,
                old_record_data: b"was deleted".to_vec(),
                prev_lsn: 10,
            },
            LogRecord::UpdateRecord {
                lsn: 12,
                tx_id,
                page_id,
                slot_id: b,
                old_record_data: b"longer value".to_vec(),
                new_record_data: b"x".to_vec(),
                prev_lsn: 11,
            },
        ]);
        let mut table = TransactionTable::new();
        table.insert(TransactionInfo::new_active(tx_id, 12));
        let mut undo = UndoPhase::new(table);
        undo.set_buffer_pool(pool.clone());
        let original = std::fs::read(wal.path()).unwrap();
        for n in 1..4 {
            let mut torn = original.clone();
            torn.resize(torn.len() + n, 0);
            std::fs::write(wal.path(), &torn).unwrap();
            assert!(undo.undo(wal.path()).is_err());
            assert_eq!(std::fs::read(wal.path()).unwrap(), torn);
            assert_eq!(undo.cache_size(), 0);
        }
        std::fs::write(wal.path(), original).unwrap();
        undo.undo(wal.path()).unwrap();
        pool.lock().unwrap().flush_all_pages().unwrap();
        let mut bytes = [0; PAGE_SIZE];
        disk.lock().unwrap().read_page(page_id, &mut bytes).unwrap();
        let result = Page::deserialize(&bytes).unwrap();
        for (id, value) in [(0, "was deleted"), (1, "longer value"), (2, "unchanged")] {
            assert_eq!(
                TablePage::get_record(&result.data, SlotId(id)).unwrap().unwrap(),
                value.as_bytes()
            );
        }
        assert_eq!(result.get_lsn(), 14);
        assert!(pool.lock().unwrap().unpin_page(page_id, false).is_err());
    }

    #[test]
    fn test_record_belongs_to_transaction() {
        let transaction_table = TransactionTable::new();
        let undo_phase = UndoPhase::new(transaction_table);

        let tx_id = TransactionId(1);
        let other_tx_id = TransactionId(2);

        let record = LogRecord::InsertRecord {
            lsn: 1,
            tx_id,
            page_id: PageId(100),
            slot_id: SlotId(1),
            record_data: vec![1, 2, 3],
            prev_lsn: 0,
        };

        assert!(undo_phase.record_belongs_to_transaction(&record, tx_id));
        assert!(!undo_phase.record_belongs_to_transaction(&record, other_tx_id));
    }

    #[test]
    fn test_extract_lsn() {
        let transaction_table = TransactionTable::new();
        let undo_phase = UndoPhase::new(transaction_table);

        let record = LogRecord::InsertRecord {
            lsn: 42,
            tx_id: TransactionId(1),
            page_id: PageId(100),
            slot_id: SlotId(1),
            record_data: vec![1, 2, 3],
            prev_lsn: 0,
        };

        assert_eq!(undo_phase.extract_lsn(&record), 42);
    }

    #[test]
    fn test_extract_prev_lsn() {
        let transaction_table = TransactionTable::new();
        let undo_phase = UndoPhase::new(transaction_table);

        let record_with_prev = LogRecord::InsertRecord {
            lsn: 42,
            tx_id: TransactionId(1),
            page_id: PageId(100),
            slot_id: SlotId(1),
            record_data: vec![1, 2, 3],
            prev_lsn: 41,
        };

        let record_without_prev = LogRecord::BeginTransaction { lsn: 1, tx_id: TransactionId(1) };

        assert_eq!(undo_phase.extract_prev_lsn(&record_with_prev), Some(41));
        assert_eq!(undo_phase.extract_prev_lsn(&record_without_prev), None);
    }

    #[test]
    fn test_undo_statistics() {
        let stats = UndoStatistics::new();

        assert_eq!(stats.transactions_undone, 0);
        assert_eq!(stats.records_processed, 0);
        assert_eq!(stats.clrs_generated, 0);
        assert_eq!(stats.state, RecoveryState::NotStarted);
    }
}
