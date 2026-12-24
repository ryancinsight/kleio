//! ARIES Redo Phase Implementation
//!
//! The Redo phase is the second phase of the ARIES recovery algorithm.
//! It repeats history by redoing all operations from the redo LSN forward,
//! ensuring that all committed changes are properly applied to the database.
//!
//! Key responsibilities:
//! - Start from the redo LSN determined by the Analysis phase
//! - Redo all operations for pages that were dirty at the time of crash
//! - Apply changes only if the page LSN is less than the log record LSN
//! - Update page LSNs after successful redo operations

use crate::core::common::types::ids::SlotId;
use crate::core::common::types::{Lsn, PageId};
use crate::core::recovery::tables::DirtyPageTable;
use crate::core::recovery::types::{RecoveryError, RecoveryState};
use crate::core::storage::engine::buffer_pool_manager::BufferPoolManager;
use crate::core::storage::engine::heap::table_page::TablePage;
use crate::core::storage::engine::page::{PageHeader, PageType, PAGE_HEADER_SIZE, PAGE_SIZE};
use crate::core::wal::log_record::LogRecord;
use crate::core::wal::reader::WalReader;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// The Redo phase of ARIES recovery.
///
/// This phase repeats history by redoing all operations from the redo LSN forward.
/// It ensures that all committed changes are properly applied to the database pages.
pub struct RedoPhase {
    /// The dirty page table from the Analysis phase
    dirty_page_table: DirtyPageTable,
    /// Buffer pool manager for page operations
    buffer_pool: Option<Arc<Mutex<BufferPoolManager>>>,
    /// The LSN to start redoing from
    redo_lsn: Option<Lsn>,
    /// Current state of the redo phase
    state: RecoveryState,
}

impl RedoPhase {
    /// Creates a new `RedoPhase` with the given dirty page table.
    #[must_use]
    pub fn new(dirty_page_table: DirtyPageTable) -> Self {
        let redo_lsn = dirty_page_table.min_recovery_lsn();

        Self { dirty_page_table, buffer_pool: None, redo_lsn, state: RecoveryState::NotStarted }
    }

    /// Sets the buffer pool manager for page operations
    pub fn set_buffer_pool(&mut self, buffer_pool: Arc<Mutex<BufferPoolManager>>) {
        self.buffer_pool = Some(buffer_pool);
    }

    /// Replays supported slotted-page records into the attached buffer pool.
    ///
    /// The pages must already exist and have valid table-page layouts. Page
    /// allocation and compensation without the original DML record are not
    /// implemented; eligible unsupported records fail rather than being skipped.
    /// The pool retains dirty pages for normal writeback, and this phase owns
    /// no pins after each record. The buffer miss path must be failure-atomic
    /// before missing-page recovery can be qualified.
    ///
    /// # Arguments
    /// * `wal_path` - Path to the WAL file
    ///
    /// # Returns
    /// * `Ok(())` if redo completed successfully
    /// * `Err(RecoveryError)` if an error occurred during redo
    pub fn redo<P: AsRef<Path>>(&mut self, wal_path: P) -> Result<(), RecoveryError> {
        self.state = RecoveryState::Redo;

        // If there's no redo LSN, no redo is needed
        let redo_lsn = if let Some(lsn) = self.redo_lsn {
            lsn
        } else {
            // log::info!("No redo LSN found, skipping redo phase");
            return Ok(());
        };

        // log::info!("Starting redo phase from LSN {}", redo_lsn);

        // Create WAL reader from path
        let reader = WalReader::with_defaults(wal_path.as_ref());
        let iterator = reader
            .iter_records()
            .map_err(|e| RecoveryError::WalError(format!("Failed to create WAL iterator: {e}")))?;

        // Read all records and process those from redo LSN forward
        // Ordinary replay stays streaming. Build the position index only
        // when compensation must verify its original row operation.
        let mut source_records = None;
        for result in iterator {
            let log_record = result
                .map_err(|e| RecoveryError::WalError(format!("Failed to read WAL record: {e}")))?;
            let record_lsn = self.get_record_lsn(&log_record);
            if record_lsn >= redo_lsn {
                if let LogRecord::CompensationLogRecord { page_id, undone_lsn, .. } = &log_record {
                    if !self.requires_redo(*page_id, record_lsn) {
                        continue;
                    }
                    if source_records.is_none() {
                        let mut records = std::collections::HashMap::new();
                        for result in reader
                            .iter_records()
                            .map_err(|e| RecoveryError::WalError(e.to_string()))?
                        {
                            let item =
                                result.map_err(|e| RecoveryError::WalError(e.to_string()))?;
                            if records.insert(self.get_record_lsn(&item), item).is_some() {
                                return Err(RecoveryError::RedoError(
                                    "Ambiguous compensation history".into(),
                                ));
                            }
                        }
                        source_records = Some(records);
                    }
                    let original =
                        source_records.as_ref().and_then(|r| r.get(undone_lsn)).ok_or_else(
                            || RecoveryError::RedoError("Missing compensated operation".into()),
                        )?;
                    let pool = self.buffer_pool.as_ref().ok_or_else(|| {
                        RecoveryError::RedoError(
                            "Compensation requires the recovered buffer pool".into(),
                        )
                    })?;
                    Self::compensate(pool, original, &log_record, false)?;
                } else {
                    self.process_log_record(&log_record)?;
                }
            }
        }

        // log::info!("Redo phase completed successfully");
        Ok(())
    }

    /// Processes a single log record during the redo phase.
    ///
    /// # Arguments
    /// * `log_record` - The log record to process
    ///
    /// # Returns
    /// * `Ok(())` if the record was processed successfully
    /// * `Err(RecoveryError)` if an error occurred
    fn process_log_record(&mut self, log_record: &LogRecord) -> Result<(), RecoveryError> {
        let (lsn, page_id, slot_id, operation) = match log_record {
            LogRecord::UpdateRecord {
                lsn,
                page_id,
                slot_id,
                old_record_data,
                new_record_data,
                ..
            } => {
                (*lsn, *page_id, *slot_id, RedoOperation::Update(old_record_data, new_record_data))
            }
            LogRecord::InsertRecord { lsn, page_id, slot_id, record_data, .. } => {
                (*lsn, *page_id, *slot_id, RedoOperation::Insert(record_data))
            }
            LogRecord::DeleteRecord { lsn, page_id, slot_id, old_record_data, .. } => {
                (*lsn, *page_id, *slot_id, RedoOperation::Delete(old_record_data))
            }
            LogRecord::NewPage { lsn, page_id, .. }
            | LogRecord::CompensationLogRecord { lsn, page_id, .. } => {
                // Compensation must pass through the source-checked log reader.
                // Do not report successful recovery until those contracts exist.
                if self.requires_redo(*page_id, *lsn) {
                    return Err(RecoveryError::RedoError(format!(
                        "Unsupported allocation or compensation redo on page {}",
                        page_id.0
                    )));
                }
                return Ok(());
            }
            _ => return Ok(()),
        };

        if !self.requires_redo(page_id, lsn) {
            return Ok(());
        }
        self.redo_slot(lsn, page_id, slot_id, operation)
    }

    fn requires_redo(&self, page_id: PageId, lsn: Lsn) -> bool {
        self.dirty_page_table.get(&page_id).is_some_and(|entry| lsn >= entry.recovery_lsn)
    }

    fn redo_slot(
        &self,
        lsn: Lsn,
        page_id: PageId,
        slot_id: SlotId,
        operation: RedoOperation<'_>,
    ) -> Result<(), RecoveryError> {
        let pool = self.buffer_pool.as_ref().ok_or_else(|| {
            RecoveryError::RedoError("Redo requires an attached buffer pool".into())
        })?;
        BufferPoolManager::edit_existing(
            pool,
            page_id,
            |bytes| Self::apply_slot(bytes, page_id, lsn, slot_id, operation),
            |error| RecoveryError::RedoError(error.to_string()),
        )
    }

    // Check the logged operation against the actual page before appending a
    // compensation record. A retry after a durable CLR reuses its exact LSN.
    // Callers serialize recovery against writers. No WAL I/O under a page latch.
    pub(super) fn compensate(
        pool: &Mutex<BufferPoolManager>,
        original: &LogRecord,
        clr: &LogRecord,
        preflight: bool,
    ) -> Result<(), RecoveryError> {
        let invalid = || RecoveryError::RedoError("Invalid compensation record".into());
        let LogRecord::CompensationLogRecord {
            lsn,
            tx_id,
            page_id,
            slot_id: Some(slot),
            undone_lsn,
            data_for_redo_of_undo,
            prev_lsn,
            next_undo_lsn,
        } = clr
        else {
            return Err(invalid());
        };
        let (source, owner, page, target, prev, expected, restore) = match original {
            LogRecord::InsertRecord { lsn, tx_id, page_id, slot_id, prev_lsn, record_data } => {
                (*lsn, *tx_id, *page_id, *slot_id, *prev_lsn, Some(record_data.as_slice()), None)
            }
            LogRecord::DeleteRecord { lsn, tx_id, page_id, slot_id, prev_lsn, old_record_data } => {
                (
                    *lsn,
                    *tx_id,
                    *page_id,
                    *slot_id,
                    *prev_lsn,
                    None,
                    Some(old_record_data.as_slice()),
                )
            }
            LogRecord::UpdateRecord {
                lsn,
                tx_id,
                page_id,
                slot_id,
                prev_lsn,
                old_record_data,
                new_record_data,
            } => (
                *lsn,
                *tx_id,
                *page_id,
                *slot_id,
                *prev_lsn,
                Some(new_record_data.as_slice()),
                Some(old_record_data.as_slice()),
            ),
            _ => return Err(invalid()),
        };
        if source != *undone_lsn
            || *lsn <= *prev_lsn
            || source > *prev_lsn
            || prev >= source
            || *next_undo_lsn != Some(prev)
            || owner != *tx_id
            || page != *page_id
            || target != *slot
            || restore.unwrap_or_default() != data_for_redo_of_undo.as_slice()
            || restore.is_some_and(<[u8]>::is_empty)
            || expected.is_some_and(<[u8]>::is_empty)
        {
            return Err(invalid());
        }
        BufferPoolManager::edit_existing(
            pool,
            page,
            |bytes| {
                let header =
                    PageHeader::deserialize(&bytes[..PAGE_HEADER_SIZE]).map_err(|_| invalid())?;
                if header.lsn < source || (preflight && header.lsn >= *lsn) {
                    return Err(invalid());
                }
                let op = RedoOperation::Restore(expected, restore);
                if preflight {
                    let mut copy = *bytes;
                    Self::apply_slot(&mut copy, page, *lsn, target, op)?;
                    Ok(false)
                } else {
                    Self::apply_slot(bytes, page, *lsn, target, op)
                }
            },
            |e| RecoveryError::RedoError(e.to_string()),
        )
    }

    fn apply_slot(
        bytes: &mut [u8; PAGE_SIZE],
        page_id: PageId,
        lsn: Lsn,
        slot_id: SlotId,
        operation: RedoOperation<'_>,
    ) -> Result<bool, RecoveryError> {
        let map_error =
            |e: crate::core::common::OxidbError| RecoveryError::RedoError(e.to_string());
        let mut header = PageHeader::deserialize(&bytes[..PAGE_HEADER_SIZE]).map_err(map_error)?;
        if header.page_id != page_id || header.page_type != PageType::Data {
            return Err(RecoveryError::RedoError("Mismatched page identity or type".into()));
        }
        if header.lsn >= lsn {
            return Ok(false);
        }

        // A bounded stack copy keeps malformed records, wrong slot IDs and
        // capacity failures from publishing either bytes or a new page LSN.
        let mut staged = *bytes;
        let data = &mut staged[PAGE_HEADER_SIZE..];
        TablePage::validate_layout(data).map_err(map_error)?;
        match operation {
            RedoOperation::Restore(expected, restore) => {
                TablePage::restore_record(data, slot_id, expected, restore).map_err(map_error)?
            }
            RedoOperation::Insert(record) => {
                let inserted = TablePage::insert_record(data, record).map_err(map_error)?;
                if inserted != slot_id {
                    return Err(RecoveryError::RedoError(format!(
                        "Logged insert slot {} does not match allocated slot {}",
                        slot_id.0, inserted.0
                    )));
                }
            }
            RedoOperation::Delete(old) => {
                Self::require_before_image(data, slot_id, old)?;
                TablePage::delete_record(data, slot_id).map_err(map_error)?;
            }
            RedoOperation::Update(old, new) => {
                Self::require_before_image(data, slot_id, old)?;
                TablePage::update_record(data, slot_id, new).map_err(map_error)?;
            }
        }
        header.lsn = lsn;
        header.serialize(&mut staged[..PAGE_HEADER_SIZE]).map_err(map_error)?;
        *bytes = staged;
        Ok(true)
    }

    fn require_before_image(
        data: &[u8],
        slot_id: SlotId,
        expected: &[u8],
    ) -> Result<(), RecoveryError> {
        let slot = TablePage::get_slot_info(data, slot_id)
            .map_err(|e| RecoveryError::RedoError(e.to_string()))?;
        if slot.is_some_and(|slot| {
            slot.length != 0
                && &data
                    [usize::from(slot.offset)..usize::from(slot.offset) + usize::from(slot.length)]
                    == expected
        }) {
            Ok(())
        } else {
            Err(RecoveryError::RedoError(format!("Before-image mismatch for slot {}", slot_id.0)))
        }
    }

    /// Returns the redo LSN determined for this phase.
    #[must_use]
    pub const fn get_redo_lsn(&self) -> Option<Lsn> {
        self.redo_lsn
    }

    /// Returns the current state of the redo phase.
    #[must_use]
    pub const fn get_state(&self) -> &RecoveryState {
        &self.state
    }

    /// Returns the number of resident pages in the attached shared buffer pool.
    #[must_use]
    pub fn cache_size(&self) -> usize {
        self.buffer_pool.as_ref().map_or(0, |pool| {
            pool.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).resident_page_count()
        })
    }

    /// Clears any redo-local cache. The shared buffer pool is not evicted.
    pub fn clear_cache(&mut self) {
        // No-op since buffer pool manages its own cache
    }

    /// Returns statistics about the redo phase.
    #[must_use]
    pub fn get_statistics(&self) -> RedoStatistics {
        RedoStatistics {
            redo_lsn: self.redo_lsn,
            dirty_pages_count: self.dirty_page_table.len(),
            cached_pages_count: self.cache_size(),
            state: self.state.clone(),
        }
    }

    /// Extracts the LSN from a log record.
    const fn get_record_lsn(&self, record: &LogRecord) -> Lsn {
        self.extract_lsn(record)
    }

    /// Extract LSN from a log record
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
}

enum RedoOperation<'a> {
    Insert(&'a [u8]),
    Delete(&'a [u8]),
    Update(&'a [u8], &'a [u8]),
    Restore(Option<&'a [u8]>, Option<&'a [u8]>),
}

/// Statistics about the redo phase execution.
#[derive(Debug, Clone)]
pub struct RedoStatistics {
    /// The LSN from which redo started
    pub redo_lsn: Option<Lsn>,
    /// Number of dirty pages at the start of redo
    pub dirty_pages_count: usize,
    /// Number of pages currently cached
    pub cached_pages_count: usize,
    /// Current state of the redo phase
    pub state: RecoveryState,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::common::types::{PageId, TransactionId};
    use tempfile::NamedTempFile;

    fn create_test_wal_with_records() -> NamedTempFile {
        // For now, just create an empty temp file
        // In a real implementation, this would write actual WAL records
        NamedTempFile::new().unwrap()
    }

    #[test]
    fn test_redo_phase_creation() {
        let mut dirty_page_table = DirtyPageTable::new();
        dirty_page_table.insert(PageId(100), 50);
        dirty_page_table.insert(PageId(200), 75);

        let redo_phase = RedoPhase::new(dirty_page_table);

        assert_eq!(redo_phase.get_redo_lsn(), Some(50));
        assert_eq!(redo_phase.get_state(), &RecoveryState::NotStarted);
        assert_eq!(redo_phase.cache_size(), 0);
    }

    #[test]
    fn test_redo_phase_empty_dirty_page_table() {
        let dirty_page_table = DirtyPageTable::new();
        let redo_phase = RedoPhase::new(dirty_page_table);

        assert_eq!(redo_phase.get_redo_lsn(), None);
    }

    #[test]
    fn test_redo_phase_with_wal() {
        let temp_file = create_test_wal_with_records();

        let mut dirty_page_table = DirtyPageTable::new();
        dirty_page_table.insert(PageId(100), 1); // Start redo from LSN 1

        let mut redo_phase = RedoPhase::new(dirty_page_table);

        // Perform redo
        let result = redo_phase.redo(temp_file.path());
        assert!(result.is_ok());

        // Since the test WAL file is empty, no pages should be loaded into cache
        // In a real scenario with actual WAL records, pages would be loaded
        assert_eq!(redo_phase.cache_size(), 0);
    }

    #[test]
    fn test_redo_phase_no_redo_needed() {
        let temp_file = create_test_wal_with_records();

        // Empty dirty page table means no redo needed
        let dirty_page_table = DirtyPageTable::new();
        let mut redo_phase = RedoPhase::new(dirty_page_table);

        let result = redo_phase.redo(temp_file.path());
        assert!(result.is_ok());

        // No pages should be cached since no redo was needed
        assert_eq!(redo_phase.cache_size(), 0);
    }

    #[test]
    fn test_redo_statistics() {
        let mut dirty_page_table = DirtyPageTable::new();
        dirty_page_table.insert(PageId(100), 50);
        dirty_page_table.insert(PageId(200), 75);

        let redo_phase = RedoPhase::new(dirty_page_table);
        let stats = redo_phase.get_statistics();

        assert_eq!(stats.redo_lsn, Some(50));
        assert_eq!(stats.dirty_pages_count, 2);
        assert_eq!(stats.cached_pages_count, 0);
        assert_eq!(stats.state, RecoveryState::NotStarted);
    }

    fn write_wal(path: &Path, records: &[LogRecord]) {
        use crate::core::wal::writer::WalWriter;
        let mut writer = WalWriter::new(path.to_path_buf(), Default::default());
        for record in records {
            writer.add_record(record).unwrap();
        }
        writer.flush().unwrap();
    }

    fn seed_page(disk: &mut crate::core::storage::engine::disk_manager::DiskManager) -> PageId {
        use crate::core::storage::engine::page::Page;
        let id = disk.allocate_page().unwrap();
        let mut page = Page::new(id, PageType::Data);
        page.set_lsn(3);
        TablePage::init(&mut page.data).unwrap();
        assert_eq!(TablePage::insert_record(&mut page.data, b"other!").unwrap(), SlotId(0));
        assert_eq!(TablePage::insert_record(&mut page.data, b"before").unwrap(), SlotId(1));
        disk.write_page(id, &page.serialize().unwrap()).unwrap();
        id
    }

    #[test]
    fn test_cache_operations() {
        use crate::core::storage::engine::disk_manager::DiskManager;
        use crate::core::storage::engine::page::Page;
        let dir = tempfile::tempdir().unwrap();
        let mut disk = DiskManager::open(dir.path().join("pages")).unwrap();
        let first = seed_page(&mut disk);
        let second = seed_page(&mut disk);
        let disk = Arc::new(Mutex::new(disk));
        let pool = Arc::new(Mutex::new(BufferPoolManager::new(1, disk.clone())));
        let path = dir.path().join("redo.wal");
        let tx_id = TransactionId(1);
        write_wal(
            &path,
            &[
                LogRecord::UpdateRecord {
                    lsn: 7,
                    tx_id,
                    page_id: first,
                    slot_id: SlotId(1),
                    old_record_data: b"before".to_vec(),
                    new_record_data: b"after!".to_vec(),
                    prev_lsn: 3,
                },
                LogRecord::DeleteRecord {
                    lsn: 8,
                    tx_id,
                    page_id: first,
                    slot_id: SlotId(0),
                    old_record_data: b"other!".to_vec(),
                    prev_lsn: 7,
                },
                LogRecord::InsertRecord {
                    lsn: 9,
                    tx_id,
                    page_id: first,
                    slot_id: SlotId(0),
                    record_data: b"replacement".to_vec(),
                    prev_lsn: 8,
                },
            ],
        );
        let mut dirty = DirtyPageTable::new();
        dirty.insert(first, 7);
        let mut redo = RedoPhase::new(dirty.clone());
        assert!(redo.redo(&path).is_err(), "ownerless mutation must fail");
        redo.set_buffer_pool(pool.clone());
        redo.redo(&path).unwrap();
        redo.redo(&path).unwrap(); // Idempotent by actual page LSN.

        assert_eq!(redo.cache_size(), 1);
        assert_eq!(redo.get_statistics().cached_pages_count, 1);
        redo.clear_cache();
        assert_eq!(redo.cache_size(), 1, "shared pool is not a redo-local cache");

        // A one-frame pool must be able to evict; redo owns no persistent pins.
        let mut guard = pool.lock().unwrap();
        drop(guard.fetch_page(second).unwrap());
        guard.unpin_page(second, false).unwrap();
        let mut persisted = [0; PAGE_SIZE];
        disk.lock().unwrap().read_page(first, &mut persisted).unwrap();
        let page = Page::deserialize(&persisted).unwrap();
        assert_eq!(page.get_lsn(), 9);
        assert_eq!(
            TablePage::get_record(&page.data, SlotId(0)).unwrap().as_deref(),
            Some(b"replacement".as_slice())
        );
        assert_eq!(
            TablePage::get_record(&page.data, SlotId(1)).unwrap().as_deref(),
            Some(b"after!".as_slice())
        );
    }

    #[test]
    fn rejected_redo_keeps_bytes_and_lsn_and_releases_pin() {
        use crate::core::storage::engine::disk_manager::DiskManager;
        let dir = tempfile::tempdir().unwrap();
        let mut disk = DiskManager::open(dir.path().join("pages")).unwrap();
        let first = seed_page(&mut disk);
        let second = seed_page(&mut disk);
        let mut original = [0; PAGE_SIZE];
        disk.read_page(first, &mut original).unwrap();
        let pool = Arc::new(Mutex::new(BufferPoolManager::new(1, Arc::new(Mutex::new(disk)))));
        let path = dir.path().join("redo.wal");
        let tx_id = TransactionId(2);
        let records = [
            LogRecord::UpdateRecord {
                lsn: 7,
                tx_id,
                page_id: first,
                slot_id: SlotId(1),
                old_record_data: b"wrong!".to_vec(),
                new_record_data: b"after!".to_vec(),
                prev_lsn: 3,
            },
            LogRecord::InsertRecord {
                lsn: 7,
                tx_id,
                page_id: first,
                slot_id: SlotId(5),
                record_data: b"oops".to_vec(),
                prev_lsn: 3,
            },
            LogRecord::UpdateRecord {
                lsn: 7,
                tx_id,
                page_id: first,
                slot_id: SlotId(0),
                old_record_data: b"other!".to_vec(),
                new_record_data: b"too large".to_vec(),
                prev_lsn: 3,
            },
        ];
        for record in records {
            let mut dirty = DirtyPageTable::new();
            dirty.insert(first, 7);
            let mut redo = RedoPhase::new(dirty);
            redo.set_buffer_pool(pool.clone());
            write_wal(&path, &[record]);
            assert!(redo.redo(&path).is_err());
            let mut guard = pool.lock().unwrap();
            let frame = guard.fetch_page(first).unwrap();
            assert_eq!(*frame.read().unwrap(), original);
            drop(frame);
            guard.unpin_page(first, false).unwrap();
            drop(guard.fetch_page(second).unwrap());
            guard.unpin_page(second, false).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn malformed_layout_and_identity_are_failure_atomic() {
        use crate::core::storage::engine::heap::table_page::Slot;
        use crate::core::storage::engine::page::Page;
        let id = PageId(1);
        let mut page = Page::new(id, PageType::Data);
        page.set_lsn(3);
        TablePage::init(&mut page.data).unwrap();
        TablePage::insert_record(&mut page.data, b"first").unwrap();
        TablePage::insert_record(&mut page.data, b"second").unwrap();
        let first = TablePage::get_slot_info(&page.data, SlotId(0)).unwrap().unwrap();
        TablePage::set_slot_info(
            &mut page.data,
            SlotId(1),
            Slot { offset: first.offset, length: 2 },
        )
        .unwrap();
        let mut bytes: [u8; PAGE_SIZE] = page.serialize().unwrap().try_into().unwrap();
        let original = bytes;
        assert!(RedoPhase::apply_slot(
            &mut bytes,
            id,
            7,
            SlotId(0),
            RedoOperation::Delete(b"first")
        )
        .is_err());
        assert_eq!(bytes, original);
        assert!(RedoPhase::apply_slot(
            &mut bytes,
            PageId(2),
            7,
            SlotId(0),
            RedoOperation::Delete(b"first")
        )
        .is_err());
        assert_eq!(bytes, original);
    }

    #[test]
    fn redo_filters_by_page_recovery_lsn_and_retains_other_pins() {
        use crate::core::storage::engine::disk_manager::DiskManager;
        use crate::core::storage::engine::page::Page;
        let dir = tempfile::tempdir().unwrap();
        let mut disk = DiskManager::open(dir.path().join("pages")).unwrap();
        let first = seed_page(&mut disk);
        let second = seed_page(&mut disk);
        let pool = Arc::new(Mutex::new(BufferPoolManager::new(1, Arc::new(Mutex::new(disk)))));
        let external = pool.lock().unwrap().fetch_page(first).unwrap();
        let mut dirty = DirtyPageTable::new();
        dirty.insert(first, 7);
        dirty.insert(second, 1); // Global start precedes this page's recovery LSN.
        let mut redo = RedoPhase::new(dirty);
        redo.set_buffer_pool(pool.clone());
        let path = dir.path().join("redo.wal");
        let tx_id = TransactionId(1);
        write_wal(
            &path,
            &[
                LogRecord::UpdateRecord {
                    lsn: 6,
                    tx_id,
                    page_id: first,
                    slot_id: SlotId(0),
                    old_record_data: b"bad".to_vec(),
                    new_record_data: b"not eligible".to_vec(),
                    prev_lsn: 3,
                },
                LogRecord::UpdateRecord {
                    lsn: 7,
                    tx_id,
                    page_id: first,
                    slot_id: SlotId(1),
                    old_record_data: b"before".to_vec(),
                    new_record_data: b"after!".to_vec(),
                    prev_lsn: 6,
                },
            ],
        );
        redo.redo(&path).unwrap();
        let page = Page::deserialize(&external.read().unwrap()[..]).unwrap();
        assert_eq!(page.get_lsn(), 7);
        assert_eq!(
            TablePage::get_record(&page.data, SlotId(0)).unwrap().as_deref(),
            Some(b"other!".as_slice())
        );
        let mut guard = pool.lock().unwrap();
        assert!(guard.fetch_page(second).is_err(), "redo must not steal another caller's pin");
        drop(external);
        guard.unpin_page(first, false).unwrap();
        drop(guard.fetch_page(second).unwrap());
        guard.unpin_page(second, false).unwrap();
    }

    #[test]
    fn test_process_different_log_record_types() {
        let mut dirty_page_table = DirtyPageTable::new();
        let page_id = PageId(100);
        dirty_page_table.insert(page_id, 1);

        let mut redo_phase = RedoPhase::new(dirty_page_table);
        let tx_id = TransactionId(1);

        // Test Begin record (should not cause errors)
        let begin_record = LogRecord::BeginTransaction { lsn: 1, tx_id };
        assert!(redo_phase.process_log_record(&begin_record).is_ok());

        // Test Commit record (should not cause errors)
        let commit_record = LogRecord::CommitTransaction { lsn: 2, tx_id, prev_lsn: 1 };
        assert!(redo_phase.process_log_record(&commit_record).is_ok());
    }
}
