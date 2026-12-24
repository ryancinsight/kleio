//! ARIES Recovery Implementation
//!
//! This module implements the ARIES (Algorithm for Recovery and Isolation Exploiting Semantics)
//! recovery algorithm, which is the industry standard for database recovery.
//!
//! ARIES consists of three phases:
//! 1. **Analysis Phase**: Determines which transactions were active at the time of crash
//!    and which pages might have been dirty.
//! 2. **Redo Phase**: Repeats history by redoing all operations, ensuring that all
//!    committed changes are applied.
//! 3. **Undo Phase**: Undoes the effects of transactions that were active at crash time.
//!
//! ## Module Structure
//!
//! - `analysis`: Implementation of the Analysis phase
//! - `redo`: Implementation of the Redo phase
//! - `tables`: Transaction and dirty page tables used during recovery
//! - `types`: Common types and enums used throughout recovery

pub mod analysis;
pub mod redo;
pub mod tables;
pub mod types;
pub mod undo;

pub use analysis::{AnalysisPhase, AnalysisResult};
pub use redo::RedoPhase;
pub use tables::{DirtyPageTable, TransactionTable};
pub use types::{RecoveryError, RecoveryState, TransactionState};
pub use undo::UndoPhase;

use crate::core::storage::engine::BufferPoolManager;
use crate::core::wal::reader::WalReader;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// The main recovery manager that orchestrates the ARIES recovery process.
///
/// This struct coordinates the three phases of recovery and maintains the overall
/// recovery state.
pub struct RecoveryManager {
    buffer_pool: Option<Arc<Mutex<BufferPoolManager>>>,
    wal_reader: WalReader,
    wal_file_path: std::path::PathBuf,
}

impl RecoveryManager {
    /// Supply the same exclusively owned page cache to redo and undo.
    pub fn set_buffer_pool(&mut self, pool: Arc<Mutex<BufferPoolManager>>) {
        self.buffer_pool = Some(pool);
    }

    /// Creates a new recovery manager with the specified WAL reader.
    pub fn new<P: AsRef<Path>>(wal_reader: WalReader, wal_file_path: P) -> Self {
        Self { buffer_pool: None, wal_reader, wal_file_path: wal_file_path.as_ref().to_path_buf() }
    }

    /// Creates a new recovery manager from a WAL file path.
    pub fn from_wal_file<P: AsRef<Path>>(wal_file_path: P) -> Result<Self, RecoveryError> {
        let wal_reader = WalReader::with_defaults(&wal_file_path);
        Ok(Self::new(wal_reader, wal_file_path))
    }

    /// Performs the complete ARIES recovery process.
    ///
    /// This method executes all three phases of recovery:
    /// 1. Analysis phase to build transaction and dirty page tables
    /// 2. Redo phase to restore the database state
    /// 3. Undo phase to roll back uncommitted transactions
    pub async fn recover(&mut self) -> Result<(), RecoveryError> {
        // Phase 1: Analysis
        let analysis_result = self.run_analysis_phase().await?;

        // Phase 2: Redo
        self.run_redo_phase(&analysis_result)?;

        // Phase 3: Undo
        self.run_undo_phase(&analysis_result)?;

        Ok(())
    }

    /// Runs the Analysis phase of recovery.
    async fn run_analysis_phase(&mut self) -> Result<AnalysisResult, RecoveryError> {
        let mut analysis_phase = AnalysisPhase::new(&mut self.wal_reader);
        analysis_phase.analyze().await
    }

    /// Runs the Redo phase of recovery.
    fn run_redo_phase(&mut self, analysis_result: &AnalysisResult) -> Result<(), RecoveryError> {
        let mut redo_phase = RedoPhase::new(analysis_result.dirty_page_table.clone());
        if let Some(pool) = &self.buffer_pool {
            redo_phase.set_buffer_pool(pool.clone());
        }
        redo_phase.redo(&self.wal_file_path)
    }

    /// Runs the Undo phase of recovery.
    fn run_undo_phase(&mut self, analysis_result: &AnalysisResult) -> Result<(), RecoveryError> {
        let mut undo_phase = UndoPhase::new(analysis_result.transaction_table.clone());
        if let Some(pool) = &self.buffer_pool {
            undo_phase.set_buffer_pool(pool.clone());
        }
        undo_phase.undo(&self.wal_file_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::wal::WalReader;
    use tempfile::NamedTempFile;

    #[tokio::test]
    async fn test_recovery_manager_creation() {
        let temp_file = NamedTempFile::new().unwrap();
        let wal_reader = WalReader::with_defaults(temp_file.path());

        let recovery_manager = RecoveryManager::new(wal_reader, temp_file.path());
        assert!(recovery_manager.wal_reader.get_statistics().unwrap().total_records == 0);
    }

    #[tokio::test]
    async fn test_recovery_manager_from_file() {
        let temp_file = NamedTempFile::new().unwrap();
        let recovery_manager = RecoveryManager::from_wal_file(temp_file.path());
        assert!(recovery_manager.is_ok());
    }

    #[tokio::test]
    async fn restart_after_durable_compensation_preserves_winner_and_finishes_loser_once() {
        use crate::core::common::types::{ids::SlotId, TransactionId};
        use crate::core::storage::engine::heap::table_page::TablePage;
        use crate::core::storage::engine::{DiskManager, Page, PageType, PAGE_SIZE};
        use crate::core::wal::{
            log_record::LogRecord,
            writer::{WalWriter, WalWriterConfig},
        };

        let root = tempfile::tempdir().unwrap();
        let wal = root.path().join("recovery.log");
        let mut disk = DiskManager::open(root.path().join("pages")).unwrap();
        let page_id = disk.allocate_page().unwrap();
        let mut page = Page::new(page_id, PageType::Data);
        TablePage::init(&mut page.data).unwrap();
        disk.write_page(page_id, &page.serialize().unwrap()).unwrap();
        let disk = Arc::new(Mutex::new(disk));
        let winner = TransactionId(5);
        let loser = TransactionId(8);
        let mut writer = WalWriter::new(wal.clone(), WalWriterConfig::default());
        for rec in [
            LogRecord::BeginTransaction { lsn: 1, tx_id: winner },
            LogRecord::InsertRecord {
                lsn: 2,
                tx_id: winner,
                page_id,
                slot_id: SlotId(0),
                record_data: b"winner".to_vec(),
                prev_lsn: 1,
            },
            LogRecord::CommitTransaction { lsn: 3, tx_id: winner, prev_lsn: 2 },
            LogRecord::BeginTransaction { lsn: 4, tx_id: loser },
            LogRecord::InsertRecord {
                lsn: 5,
                tx_id: loser,
                page_id,
                slot_id: SlotId(1),
                record_data: b"loser".to_vec(),
                prev_lsn: 4,
            },
            LogRecord::UpdateRecord {
                lsn: 6,
                tx_id: loser,
                page_id,
                slot_id: SlotId(0),
                old_record_data: b"winner".to_vec(),
                new_record_data: b"change".to_vec(),
                prev_lsn: 5,
            },
            LogRecord::CompensationLogRecord {
                lsn: 7,
                tx_id: loser,
                page_id,
                slot_id: Some(SlotId(0)),
                undone_lsn: 6,
                data_for_redo_of_undo: b"winner".to_vec(),
                prev_lsn: 6,
                next_undo_lsn: Some(5),
            },
        ] {
            writer.add_record(&rec).unwrap();
        }
        writer.flush().unwrap();
        drop(writer);
        // First crash after CLR #7. Second crash loses every dirty page after
        // the final abort. The third pass starts with a fully persisted page.
        for pass in 0..3 {
            let pool = Arc::new(Mutex::new(BufferPoolManager::new(1, disk.clone())));
            let mut manager = RecoveryManager::from_wal_file(&wal).unwrap();
            manager.set_buffer_pool(pool.clone());
            manager.recover().await.unwrap();
            let records = WalReader::with_defaults(&wal).read_all_records().unwrap();
            assert_eq!(records.len(), 9);
            assert!(matches!(
                records[7],
                LogRecord::CompensationLogRecord {
                    lsn: 8,
                    undone_lsn: 5,
                    prev_lsn: 7,
                    next_undo_lsn: Some(4),
                    ..
                }
            ));
            assert_eq!(
                records[8],
                LogRecord::AbortTransaction { lsn: 9, tx_id: loser, prev_lsn: 8 }
            );
            assert!(pool.lock().unwrap().unpin_page(page_id, false).is_err());
            if pass == 0 {
                continue;
            }
            pool.lock().unwrap().flush_all_pages().unwrap();
            let mut bytes = [0; PAGE_SIZE];
            disk.lock().unwrap().read_page(page_id, &mut bytes).unwrap();
            let actual = Page::deserialize(&bytes).unwrap();
            assert_eq!(actual.get_lsn(), 8);
            assert_eq!(TablePage::get_record(&actual.data, SlotId(0)).unwrap().unwrap(), b"winner");
            assert_eq!(TablePage::get_record(&actual.data, SlotId(1)).unwrap(), None);
        }
    }
}
