use std::fs::OpenOptions;
use std::io::{Error as IoError, ErrorKind as IoErrorKind, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::Instant;

use crate::core::wal::log_record::LogRecord;

// Measure with the wire codec before cloning or publishing a record. A rejected
// record must never strand already buffered records behind a failing flush.
struct RecordBudget(usize);

impl Write for RecordBudget {
    fn write(&mut self, bytes: &[u8]) -> Result<usize, IoError> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
            IoError::new(IoErrorKind::InvalidData, "Logical WAL record too large")
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> Result<(), IoError> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WalWriterConfig {
    pub max_buffer_size: usize,
    pub flush_interval_ms: Option<u64>,
}

impl Default for WalWriterConfig {
    fn default() -> Self {
        Self {
            max_buffer_size: DEFAULT_MAX_BUFFER_SIZE, // Default max buffer size (number of records)
            flush_interval_ms: Some(DEFAULT_FLUSH_INTERVAL_MS), // Default 1 second interval
        }
    }
}

/// Default maximum buffer size for the WAL writer.
/// This value was chosen to balance memory usage and I/O performance.
/// Users can override this value by modifying the `DEFAULT_MAX_BUFFER_SIZE` constant.
pub const DEFAULT_MAX_BUFFER_SIZE: usize = 100;

/// Default flush interval in milliseconds for the WAL writer.
/// This represents 1 second and provides a balance between durability and performance.
pub const DEFAULT_FLUSH_INTERVAL_MS: u64 = 1000;
/// Write-Ahead Log writer for reliable durability guarantees.
///
/// The `WalWriter` buffers log records in memory and flushes them to disk
/// based on configurable policies including commit-based flushing,
/// buffer size limits, and periodic intervals.
#[derive(Debug)]
pub struct WalWriter {
    /// Buffer holding log records until flush
    buffer: Vec<LogRecord>,
    /// Path to the WAL file on disk
    wal_file_path: PathBuf,
    /// Configuration for flush behavior
    config: WalWriterConfig,
    /// Timestamp of the last flush operation
    last_flush_time: Option<Instant>,
    /// Last known complete-record file length when a failed flush could not immediately
    /// truncate its torn tail. Must be truncated and synced before any subsequent append.
    pending_truncate_len: Option<u64>,
    #[cfg(test)]
    test_now: Option<Instant>,
}

impl WalWriter {
    /// Create a new WAL writer.
    ///
    /// # Arguments
    ///
    /// * `wal_file_path` - Path where the WAL file will be stored
    /// * `config` - Configuration for flush behavior
    #[must_use]
    pub fn new(wal_file_path: PathBuf, config: WalWriterConfig) -> Self {
        let last_flush_time =
            if config.flush_interval_ms.is_some() { Some(Instant::now()) } else { None };

        Self {
            buffer: Vec::new(),
            wal_file_path,
            config,
            last_flush_time,
            pending_truncate_len: None,
            #[cfg(test)]
            test_now: None,
        }
    }

    // Test-only clock state is compiled out of production.
    #[inline]
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        Instant::now()
    }

    /// Add a log record to the buffer and optionally trigger a flush.
    ///
    /// # Errors
    ///
    /// Returns `IoError` if:
    /// - The encoded record exceeds the reader limit
    /// - Automatic flush is triggered and fails
    /// - File system errors occur during write operations
    pub fn add_record(&mut self, record: &LogRecord) -> Result<(), IoError> {
        let mut budget = RecordBudget(super::MAX_RECORD_SIZE as usize);
        crate::core::common::bincode_compat::serialize(record, &mut budget)
            .map_err(|e| IoError::new(IoErrorKind::InvalidData, e))?;
        self.buffer.push(record.clone());

        // Check if we need to flush based on various criteria
        let should_flush = match &record {
            LogRecord::CommitTransaction { .. } => true,
            _ => self.should_auto_flush(),
        };

        if should_flush {
            self.flush()?;
        }

        Ok(())
    }

    /// Flush all buffered records to disk.
    ///
    /// This operation ensures durability by writing all records to the WAL file
    /// and calling fsync to guarantee persistence.
    ///
    /// # Errors
    ///
    /// Returns `IoError` if:
    /// - File creation or opening fails
    /// - Serialization of records fails
    /// - Write operations fail
    /// - Fsync operation fails
    pub fn flush(&mut self) -> Result<(), IoError> {
        self.flush_with_io(
            |file, bytes| file.write_all(bytes),
            |file| file.sync_all(),
            |file, len| {
                // Only truncate when the file actually extends past the last complete
                // record boundary; never zero-extend an externally shortened WAL file.
                if file.metadata()?.len() > len {
                    file.set_len(len)?;
                }
                file.sync_all()
            },
        )
    }

    fn flush_with_io<W, S, R>(
        &mut self,
        mut write_fn: W,
        mut sync_fn: S,
        mut rollback_fn: R,
    ) -> Result<(), IoError>
    where
        W: FnMut(&mut std::fs::File, &[u8]) -> Result<(), IoError>,
        S: FnMut(&mut std::fs::File) -> Result<(), IoError>,
        R: FnMut(&mut std::fs::File, u64) -> Result<(), IoError>,
    {
        if self.buffer.is_empty() && self.pending_truncate_len.is_none() {
            return Ok(());
        }

        // Encode all buffered records up front so a serialization or size error can never
        // leave a half-flushed batch on disk and the batch is written in a single write call.
        let mut encoded_batch = Vec::new();
        for record in &self.buffer {
            let serialized_record = crate::core::common::bincode_compat::serialize_to_vec(record)
                .map_err(|e| {
                IoError::new(
                    IoErrorKind::InvalidData,
                    format!("Log record serialization failed: {e}"),
                )
            })?;

            let len = u32::try_from(serialized_record.len())
                .ok()
                .filter(|len| *len <= super::MAX_RECORD_SIZE)
                .ok_or_else(|| IoError::new(IoErrorKind::InvalidData, "WAL record too large"))?;

            encoded_batch.extend_from_slice(&len.to_be_bytes());
            encoded_batch.extend_from_slice(&serialized_record);
        }

        let existed = self.wal_file_path.exists();
        if !existed {
            if let Some(parent) =
                self.wal_file_path.parent().filter(|parent| !parent.as_os_str().is_empty())
            {
                std::fs::create_dir_all(parent).map_err(|e| {
                    let error_msg = format!("Failed to create WAL parent directory: {e}");
                    IoError::other(error_msg)
                })?;
            }
        }

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&self.wal_file_path)
            .map_err(|e| {
                let error_msg = if existed {
                    format!("Failed to open existing WAL file: {e}")
                } else {
                    format!("Failed to create WAL file: {e}")
                };
                IoError::other(error_msg)
            })?;

        // If a previous failed flush also failed to roll back its torn bytes, restore the
        // last complete record boundary before appending anything new.
        if let Some(rollback_len) = self.pending_truncate_len {
            rollback_fn(&mut file, rollback_len)?;
            self.pending_truncate_len = None;
        }

        if encoded_batch.is_empty() {
            return Ok(());
        }

        let durable_len = file.seek(SeekFrom::End(0))?;

        let write_and_sync = (|| -> Result<(), IoError> {
            write_fn(&mut file, &encoded_batch)?;
            sync_fn(&mut file)?;
            Ok(())
        })();

        if let Err(err) = write_and_sync {
            // Truncate back to the last complete record boundary so a subsequent append
            // cannot place valid records behind a torn frame.
            if rollback_fn(&mut file, durable_len).is_err() {
                self.pending_truncate_len = Some(durable_len);
            }
            return Err(err);
        }

        // Clear buffer and update flush time only after the entire batch is durable.
        self.buffer.clear();
        self.last_flush_time = Some(self.now());

        Ok(())
    }

    /// Check if automatic flush should be triggered based on buffer size or time.
    fn should_auto_flush(&self) -> bool {
        // Check buffer size limit
        if self.buffer.len() >= self.config.max_buffer_size {
            return true;
        }

        // Check periodic flush interval
        self.is_periodic_flush_due()
    }

    /// Check if periodic flush is due based on configuration.
    ///
    /// This method determines whether a periodic flush should be triggered
    /// based on the `flush_interval_ms` configuration and the time elapsed
    /// since the last flush (`last_flush_time`).
    ///
    /// # Behavior
    /// - If `flush_interval_ms` is `None`, periodic flushes are disabled, and this method returns `false`.
    /// - If `last_flush_time` is `None`, this method assumes no flush has occurred yet and returns `true`.
    /// - Otherwise, it calculates the time elapsed since the last flush and compares it to `flush_interval_ms`.
    ///
    /// # Returns
    /// - `true` if a periodic flush is due.
    /// - `false` otherwise.
    fn is_periodic_flush_due(&self) -> bool {
        self.config.flush_interval_ms.is_some_and(|interval_ms| {
            self.last_flush_time.is_none_or(|last_flush| {
                let elapsed_ms = self.now().saturating_duration_since(last_flush).as_millis();
                elapsed_ms >= u128::from(interval_ms)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::common::types::TransactionId;
    use crate::core::wal::log_record::LogRecord;
    use std::fs::{self, File};
    use std::io::{BufReader, Read};
    use std::path::Path;
    use std::time::Duration as StdDuration;

    fn deterministic_clock(writer: &mut WalWriter) {
        writer.test_now = Some(writer.last_flush_time.unwrap_or_else(Instant::now));
    }

    fn advance_clock(writer: &mut WalWriter, milliseconds: u64) {
        writer.test_now = Some(writer.test_now.unwrap() + StdDuration::from_millis(milliseconds));
    }

    #[test]
    fn reader_limit_is_enforced_before_buffering_or_appending() {
        use crate::core::common::bincode_compat::serialize_to_vec;
        use crate::core::common::types::ids::{PageId, SlotId};
        use crate::core::wal::{WalReader, MAX_RECORD_SIZE};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bounded.wal");
        let config = WalWriterConfig { max_buffer_size: 2, flush_interval_ms: None };
        let mut writer = WalWriter::new(path.clone(), config);
        let tx_id = TransactionId(1);
        let begin = LogRecord::BeginTransaction { lsn: 1, tx_id };
        let insert = |size| LogRecord::InsertRecord {
            lsn: 2,
            tx_id,
            page_id: PageId(1),
            slot_id: SlotId(1),
            record_data: vec![42; size],
            prev_lsn: 1,
        };
        let room = MAX_RECORD_SIZE as usize - serialize_to_vec(&insert(0)).unwrap().len();
        writer.add_record(&begin).unwrap();
        let error = writer.add_record(&insert(room + 1)).unwrap_err();
        assert_eq!(error.kind(), IoErrorKind::InvalidData);
        assert!(!path.exists());
        assert_eq!(writer.buffer.len(), 1);

        let exact = insert(room);
        writer.add_record(&exact).unwrap();
        assert!(writer.buffer.is_empty());
        let reader = WalReader::with_defaults(&path);
        assert_eq!(reader.read_all_records().unwrap(), [begin, exact]);
    }

    #[test]
    fn test_wal_writer_initialization() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        let config = WalWriterConfig::default();

        let writer = WalWriter::new(test_file_path.clone(), config);
        assert!(writer.buffer.is_empty());
        assert_eq!(writer.wal_file_path, test_file_path);
        assert_eq!(writer.config.max_buffer_size, config.max_buffer_size);
        assert_eq!(writer.config.flush_interval_ms, config.flush_interval_ms);
        if config.flush_interval_ms.is_some() {
            assert!(writer.last_flush_time.is_some());
        } else {
            assert!(writer.last_flush_time.is_none());
        }
    }

    #[test]
    fn test_add_commit_flush_fails_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let test_dir_path = dir.path().join("not-a-file");
        fs::create_dir_all(&test_dir_path).expect("Should be able to create test directory");
        // Disable other flush mechanisms for this test
        let config = WalWriterConfig { max_buffer_size: usize::MAX, flush_interval_ms: None };

        let mut writer = WalWriter::new(test_dir_path.clone(), config);

        let record1 = LogRecord::BeginTransaction { lsn: 0, tx_id: TransactionId(404) };
        // This add_record should be Ok because max_buffer_size is usize::MAX and no periodic flush
        assert!(writer.add_record(&record1.clone()).is_ok());

        let record2 =
            LogRecord::CommitTransaction { lsn: 1, tx_id: TransactionId(404), prev_lsn: 0 };
        // This add_record should trigger flush due to Commit, which will fail
        let result = writer.add_record(&record2.clone());

        assert!(result.is_err(), "add_record with commit should return Err when flush fails");
        assert!(!writer.buffer.is_empty(), "Buffer should not be cleared if flush fails");
        assert_eq!(
            writer.buffer.len(),
            2,
            "Buffer should still contain all records because flush failed"
        );
        assert_eq!(writer.buffer[0], record1);
        assert_eq!(writer.buffer[1], record2);
    }

    #[test]
    fn test_add_commit_record_flushes_and_clears_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        // Disable other flush mechanisms
        let config = WalWriterConfig { max_buffer_size: usize::MAX, flush_interval_ms: None };

        let mut writer = WalWriter::new(test_file_path.clone(), config);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(789) };
        let record2 = LogRecord::InsertRecord {
            lsn: next_lsn(),
            tx_id: TransactionId(789),
            page_id: crate::core::common::types::ids::PageId(1),
            slot_id: crate::core::common::types::ids::SlotId(0),
            record_data: vec![1, 2, 3],
            prev_lsn: 0,
        };
        let record3 = LogRecord::CommitTransaction {
            lsn: next_lsn(),
            tx_id: TransactionId(789),
            prev_lsn: 1,
        };

        assert!(writer.add_record(&record1.clone()).is_ok());
        assert!(writer.add_record(&record2.clone()).is_ok());
        assert_eq!(writer.buffer.len(), 2, "Buffer should have two records before commit");
        assert!(!test_file_path.exists(), "WAL file should not exist before commit");

        // Add commit record - this should trigger flush
        let result = writer.add_record(&record3.clone());
        assert!(result.is_ok(), "add_record for commit should return Ok on successful flush");
        assert!(writer.buffer.is_empty(), "Buffer should be empty after commit and flush");
        assert!(test_file_path.exists(), "WAL file should be created after commit and flush");

        // Verify contents
        let records_from_file =
            read_records_from_file(&test_file_path).expect("Failed to read records from WAL file");
        assert_eq!(records_from_file.len(), 3);
        assert_eq!(records_from_file[0], record1);
        assert_eq!(records_from_file[1], record2);
        assert_eq!(records_from_file[2], record3);
    }

    #[test]
    fn test_add_non_commit_record_does_not_flush() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        // Configure high max buffer and no periodic flush to isolate non-commit behavior
        let config = WalWriterConfig { max_buffer_size: 100, flush_interval_ms: None };

        let mut writer = WalWriter::new(test_file_path.clone(), config);
        let record = LogRecord::BeginTransaction { lsn: 0, tx_id: TransactionId(123) };

        let result = writer.add_record(&record.clone());
        assert!(result.is_ok(), "add_record for non-commit should return Ok");
        assert_eq!(writer.buffer.len(), 1, "Buffer should contain the added record");
        assert_eq!(writer.buffer[0], record);
        assert!(!test_file_path.exists(), "WAL file should not be created by non-commit record");
    }

    #[test]
    fn test_wal_writer_add_record() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        // For this specific test, we rely on commit-based flush.
        // Disable other flush mechanisms to keep test focused.
        let config = WalWriterConfig { max_buffer_size: usize::MAX, flush_interval_ms: None };

        let mut writer = WalWriter::new(test_file_path.clone(), config);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(1) };
        assert!(writer.add_record(&record1.clone()).is_ok());
        assert_eq!(writer.buffer.len(), 1);
        assert_eq!(writer.buffer[0], record1);
        assert!(
            !test_file_path.exists(),
            "File should not be created by non-commit record (config dependent)"
        );

        let record2 =
            LogRecord::CommitTransaction { lsn: next_lsn(), tx_id: TransactionId(1), prev_lsn: 0 };
        assert!(writer.add_record(&record2.clone()).is_ok());
        assert!(writer.buffer.is_empty(), "Buffer should be empty after commit record (flush)");
        assert!(test_file_path.exists(), "File should be created by commit record");

        let records_from_file =
            read_records_from_file(&test_file_path).expect("Failed to read records");
        assert_eq!(records_from_file.len(), 2);
        assert_eq!(records_from_file[0], record1);
        assert_eq!(records_from_file[1], record2);
    }

    #[test]
    fn test_flush_empty_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        let config = WalWriterConfig::default(); // Use default config

        let mut writer = WalWriter::new(test_file_path.clone(), config);
        let result = writer.flush();
        assert!(result.is_ok());
        assert!(!test_file_path.exists(), "File should not be created for empty flush");
    }

    fn read_records_from_file(path: &Path) -> Result<Vec<LogRecord>, IoError> {
        let file = File::open(path)?;
        let mut reader = BufReader::new(file);
        let mut records = Vec::new();

        loop {
            let mut len_bytes = [0u8; 4]; // u32 for length
            match reader.read_exact(&mut len_bytes) {
                Ok(_) => (),
                Err(ref e) if e.kind() == IoErrorKind::UnexpectedEof => {
                    // Reached end of file, expected if no more records
                    break;
                }
                Err(e) => return Err(e),
            }

            let len = u32::from_be_bytes(len_bytes);
            let mut record_bytes = vec![0u8; len as usize];
            reader.read_exact(&mut record_bytes)?;

            let record: LogRecord =
                crate::core::common::bincode_compat::deserialize(&mut record_bytes.as_slice())
                    .map_err(|e| {
                        IoError::new(
                            IoErrorKind::InvalidData,
                            format!("Log record deserialization failed: {}", e),
                        )
                    })?;
            records.push(record);
        }
        Ok(records)
    }

    #[test]
    fn test_flush_writes_records() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        // High max buffer, no periodic to isolate commit flush
        let config = WalWriterConfig { max_buffer_size: 100, flush_interval_ms: None };

        let mut writer = WalWriter::new(test_file_path.clone(), config);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(10) };
        let record2 =
            LogRecord::CommitTransaction { lsn: next_lsn(), tx_id: TransactionId(10), prev_lsn: 1 };

        assert!(writer.add_record(&record1.clone()).is_ok());
        assert_eq!(writer.buffer.len(), 1, "Buffer should contain one record before commit");
        assert!(
            !test_file_path.exists(),
            "WAL file should not be created before commit (config dependent)"
        );

        let add_commit_result = writer.add_record(&record2.clone()); // auto-flushes on commit
        assert!(add_commit_result.is_ok());
        assert!(
            writer.buffer.is_empty(),
            "Buffer should be empty after commit record (auto-flush)"
        );
        assert!(test_file_path.exists(), "WAL file should be created after commit");

        let flush_result = writer.flush(); // Explicit flush (should do nothing)
        assert!(flush_result.is_ok());
        assert!(writer.buffer.is_empty(), "Buffer should remain empty after explicit flush");

        let records_from_file =
            read_records_from_file(&test_file_path).expect("Failed to read records from WAL file");
        assert_eq!(records_from_file.len(), 2);
        assert_eq!(records_from_file[0], record1);
        assert_eq!(records_from_file[1], record2);
    }

    #[test]
    fn test_flush_appends_records() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        // High max buffer, no periodic to isolate explicit and commit flushes
        let config = WalWriterConfig { max_buffer_size: 100, flush_interval_ms: None };

        let mut writer = WalWriter::new(test_file_path.clone(), config);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        // First batch - explicit flush
        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(20) };
        assert!(writer.add_record(&record1.clone()).is_ok());
        assert_eq!(writer.buffer.len(), 1);
        let flush_result1 = writer.flush(); // Explicit flush
        assert!(flush_result1.is_ok());
        assert!(writer.buffer.is_empty());
        assert!(test_file_path.exists());

        // Second batch - commit flush
        let record2 = LogRecord::InsertRecord {
            lsn: next_lsn(),
            tx_id: TransactionId(20),
            page_id: crate::core::common::types::ids::PageId(1),
            slot_id: crate::core::common::types::ids::SlotId(0),
            record_data: vec![1, 2, 3],
            prev_lsn: 0,
        };
        let record3 =
            LogRecord::CommitTransaction { lsn: next_lsn(), tx_id: TransactionId(20), prev_lsn: 1 };

        assert!(writer.add_record(&record2.clone()).is_ok());
        assert_eq!(writer.buffer.len(), 1);
        let add_commit_result = writer.add_record(&record3.clone()); // Auto-flush on commit
        assert!(add_commit_result.is_ok());
        assert!(writer.buffer.is_empty());

        let flush_result2 = writer.flush(); // Explicit flush (should do nothing)
        assert!(flush_result2.is_ok());
        assert!(writer.buffer.is_empty());

        let records_from_file =
            read_records_from_file(&test_file_path).expect("Failed to read records from WAL file");
        assert_eq!(records_from_file.len(), 3);
        assert_eq!(records_from_file[0], record1);
        assert_eq!(records_from_file[1], record2);
        assert_eq!(records_from_file[2], record3);
    }

    #[test]
    fn test_max_buffer_size_triggers_flush() {
        use tempfile::NamedTempFile;
        let temp_file = NamedTempFile::new().expect("Failed to create temp WAL file");
        let test_file_path = temp_file.path().to_path_buf();
        // Flush when 2 records are in buffer, disable periodic flush
        let config = WalWriterConfig { max_buffer_size: 2, flush_interval_ms: None };

        let mut writer = WalWriter::new(test_file_path.clone(), config);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(300) };
        let record2 = LogRecord::InsertRecord {
            lsn: next_lsn(),
            tx_id: TransactionId(300),
            prev_lsn: 0,
            page_id: crate::core::common::types::ids::PageId(1),
            slot_id: crate::core::common::types::ids::SlotId(0),
            record_data: vec![1],
        };
        let record3 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(301) };

        // Add first record, buffer size = 1, no flush
        assert!(writer.add_record(&record1.clone()).is_ok());
        assert_eq!(writer.buffer.len(), 1);

        // Add second record, buffer size = 2, should trigger flush (as per config.max_buffer_size = 2)
        assert!(writer.add_record(&record2.clone()).is_ok());
        assert!(writer.buffer.is_empty(), "Buffer should be empty after max_buffer_size flush");
        assert!(test_file_path.exists(), "WAL file should exist after max_buffer_size flush");

        let records_from_file1 =
            read_records_from_file(&test_file_path).expect("Read failed stage 1");
        assert_eq!(records_from_file1.len(), 2);
        assert_eq!(records_from_file1[0], record1);
        assert_eq!(records_from_file1[1], record2);

        // Add third record, buffer size = 1, no flush
        assert!(writer.add_record(&record3.clone()).is_ok());
        assert_eq!(writer.buffer.len(), 1);

        // Explicitly flush the third record for cleanup and verification
        assert!(writer.flush().is_ok());
        assert!(writer.buffer.is_empty());

        let records_from_file2 =
            read_records_from_file(&test_file_path).expect("Read failed stage 2");
        assert_eq!(records_from_file2.len(), 3, "Should have all three records now");
        assert_eq!(records_from_file2[2], record3);
        // No explicit cleanup needed
    }

    #[test]
    fn test_periodic_flush_triggers_flush() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        let flush_interval_ms = 50;
        // Set high max_buffer_size to ensure periodic flush is the trigger
        let config =
            WalWriterConfig { max_buffer_size: 100, flush_interval_ms: Some(flush_interval_ms) };

        let mut writer = WalWriter::new(test_file_path.clone(), config);
        deterministic_clock(&mut writer);
        let initial_last_flush_time = writer.last_flush_time;
        assert!(initial_last_flush_time.is_some(), "last_flush_time should be set at init");

        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(400) };

        // Add record, buffer should not be empty yet, file should not exist
        assert!(writer.add_record(&record1.clone()).is_ok());
        assert_eq!(writer.buffer.len(), 1);
        assert!(!test_file_path.exists());
        // last_flush_time should not change as no flush condition met yet (other than init)
        assert_eq!(writer.last_flush_time, initial_last_flush_time);

        // Wait for longer than the flush interval
        advance_clock(&mut writer, flush_interval_ms + 50);

        // Add another record. This add_record call should notice the interval has passed and trigger a flush.
        // The flush will include record1 (already in buffer) and record2 (being added).
        let record2 = LogRecord::InsertRecord {
            lsn: next_lsn(),
            tx_id: TransactionId(400),
            prev_lsn: 0,
            page_id: crate::core::common::types::ids::PageId(2),
            slot_id: crate::core::common::types::ids::SlotId(0),
            record_data: vec![2],
        };
        assert!(writer.add_record(&record2.clone()).is_ok());

        assert!(
            writer.buffer.is_empty(),
            "Buffer should be empty after periodic flush processing during add_record"
        );
        assert!(test_file_path.exists(), "WAL file should exist after periodic flush");
        assert!(
            writer.last_flush_time.is_some() && writer.last_flush_time > initial_last_flush_time,
            "last_flush_time should be updated after periodic flush"
        );

        let records_from_file =
            read_records_from_file(&test_file_path).expect("Failed to read records");
        assert_eq!(records_from_file.len(), 2, "Should have flushed both records");
        assert_eq!(records_from_file[0], record1);
        assert_eq!(records_from_file[1], record2);
    }

    #[test]
    fn test_periodic_flush_disabled_no_auto_flush() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        // Disable periodic flush, high max buffer size
        let config = WalWriterConfig { max_buffer_size: 100, flush_interval_ms: None };

        let mut writer = WalWriter::new(test_file_path.clone(), config);
        deterministic_clock(&mut writer);
        assert!(
            writer.last_flush_time.is_none(),
            "last_flush_time should be None when interval is None"
        );

        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };
        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(500) };

        assert!(writer.add_record(&record1.clone()).is_ok());
        assert_eq!(writer.buffer.len(), 1);

        advance_clock(&mut writer, 100);
        let record2 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(501) };
        writer.add_record(&record2).unwrap();

        // Even a later arrival cannot trigger a disabled interval.
        assert_eq!(writer.buffer.len(), 2);
        assert!(!test_file_path.exists(), "WAL file should not exist");

        // Explicit flush to write record and clean up
        assert!(writer.flush().is_ok());
        assert!(writer.buffer.is_empty());
        assert!(test_file_path.exists());
        let records_from_file =
            read_records_from_file(&test_file_path).expect("Failed to read records");
        assert_eq!(records_from_file.len(), 2);
        assert_eq!(records_from_file[0], record1);
        assert_eq!(records_from_file[1], record2);
    }

    #[test]
    fn test_max_buffer_size_zero_flushes_every_record() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        // max_buffer_size = 0 means it should flush after every non-commit record if buffer becomes >= 0.
        // However, our current logic is `self.buffer.len() >= self.config.max_buffer_size`.
        // If max_buffer_size is 0, and buffer is empty, len (0) is not >= 0. This is wrong.
        // It should be len > 0 and len >= max_buffer_size.
        // Let's assume current logic: len (1) >= 0 is true. So it flushes after 1 record.
        // If max_buffer_size is 0, it implies an intent to flush immediately.
        // The condition `self.buffer.len() >= self.config.max_buffer_size` with size 0 means
        // `self.buffer.len() >= 0`. After one push, len is 1, so `1 >= 0` is true.
        // This means it will flush *after* the first record is added.
        let config = WalWriterConfig { max_buffer_size: 0, flush_interval_ms: None };
        let mut writer = WalWriter::new(test_file_path.clone(), config);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(600) };
        assert!(writer.add_record(&record1.clone()).is_ok());
        assert!(
            writer.buffer.is_empty(),
            "Buffer should be empty after adding one record with max_buffer_size=0"
        );
        assert!(test_file_path.exists(), "WAL file should exist");
        let records_from_file1 =
            read_records_from_file(&test_file_path).expect("Read failed stage 1");
        assert_eq!(records_from_file1.len(), 1);
        assert_eq!(records_from_file1[0], record1);

        fs::remove_file(&test_file_path).expect("Remove the first phase WAL before the next check");

        let record2 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(601) };
        assert!(writer.add_record(&record2.clone()).is_ok());
        assert!(
            writer.buffer.is_empty(),
            "Buffer should be empty after adding second record with max_buffer_size=0"
        );
        let records_from_file2 =
            read_records_from_file(&test_file_path).expect("Read failed stage 2");
        assert_eq!(
            records_from_file2.len(),
            1,
            "File should contain only the second record as it was flushed"
        );
        assert_eq!(records_from_file2[0], record2);
    }

    #[test]
    fn test_max_buffer_size_one_flushes_every_record() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        let config = WalWriterConfig { max_buffer_size: 1, flush_interval_ms: None };
        let mut writer = WalWriter::new(test_file_path.clone(), config);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(700) };
        // Add first record, buffer size becomes 1. Since 1 >= 1, it flushes.
        assert!(writer.add_record(&record1.clone()).is_ok());
        assert!(
            writer.buffer.is_empty(),
            "Buffer should be empty after adding one record with max_buffer_size=1"
        );
        assert!(test_file_path.exists(), "WAL file should exist");
        let records_from_file1 =
            read_records_from_file(&test_file_path).expect("Read failed stage 1");
        assert_eq!(records_from_file1.len(), 1);
        assert_eq!(records_from_file1[0], record1);

        fs::remove_file(&test_file_path).expect("Remove the first phase WAL before the next check");

        let record2 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(701) };
        // Add second record, buffer size becomes 1. Since 1 >= 1, it flushes.
        assert!(writer.add_record(&record2.clone()).is_ok());
        assert!(
            writer.buffer.is_empty(),
            "Buffer should be empty after adding second record with max_buffer_size=1"
        );
        let records_from_file2 =
            read_records_from_file(&test_file_path).expect("Read failed stage 2");
        assert_eq!(records_from_file2.len(), 1, "File should contain only the second record");
        assert_eq!(records_from_file2[0], record2);
    }

    #[test]
    fn test_periodic_flush_interval_zero_flushes_every_record() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        // interval_ms = 0 means elapsed time will always be >= 0.
        let config = WalWriterConfig { max_buffer_size: 100, flush_interval_ms: Some(0) };
        let mut writer = WalWriter::new(test_file_path.clone(), config);
        deterministic_clock(&mut writer);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(800) };
        assert!(writer.add_record(&record1).is_ok());
        assert!(
            writer.buffer.is_empty(),
            "Buffer should be empty after adding one record with interval_ms=0"
        );
        assert!(test_file_path.exists(), "WAL file should exist");
        let records_from_file1 =
            read_records_from_file(&test_file_path).expect("Read failed stage 1");
        assert_eq!(records_from_file1.len(), 1);
        assert_eq!(records_from_file1[0], record1);

        fs::remove_file(&test_file_path).expect("Remove the first phase WAL before the next check");

        let record2 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(801) };
        assert!(writer.add_record(&record2).is_ok());
        assert!(
            writer.buffer.is_empty(),
            "Buffer should be empty after adding second record with interval_ms=0"
        );
        let records_from_file2 =
            read_records_from_file(&test_file_path).expect("Read failed stage 2");
        assert_eq!(records_from_file2.len(), 1);
        assert_eq!(records_from_file2[0], record2);
    }

    #[test]
    fn test_periodic_flush_frequent_records() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        let flush_interval_ms = 200;
        let config =
            WalWriterConfig { max_buffer_size: 100, flush_interval_ms: Some(flush_interval_ms) };
        let mut writer = WalWriter::new(test_file_path.clone(), config);
        deterministic_clock(&mut writer);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(900) };
        let record2 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(901) };
        let record3 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(902) };

        // Add records quickly
        assert!(writer.add_record(&record1.clone()).is_ok()); // last_flush_time updated at init
        advance_clock(&mut writer, flush_interval_ms / 3);
        assert!(writer.add_record(&record2.clone()).is_ok()); // Should not flush yet
        advance_clock(&mut writer, flush_interval_ms - 1 - flush_interval_ms / 3);
        assert!(writer.add_record(&record3.clone()).is_ok()); // Should not flush yet

        assert_eq!(writer.buffer.len(), 3, "Buffer should have 3 records before periodic flush");

        // The boundary is inclusive: an arrival at interval - 1 stays buffered; at interval it flushes.
        advance_clock(&mut writer, 1);
        assert!(!test_file_path.exists());

        // Add another record to trigger the check
        let record4 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(903) };
        let last_flush_time_before_add = writer.last_flush_time;
        assert!(writer.add_record(&record4.clone()).is_ok());
        // This add_record should have triggered a flush of record1, record2, record3, and record4.

        assert!(
            writer.buffer.is_empty(),
            "Buffer should be empty after periodic flush including record4"
        );
        assert!(
            writer.last_flush_time > last_flush_time_before_add,
            "last_flush_time should update"
        );

        let records_from_file = read_records_from_file(&test_file_path).expect("Read failed");
        assert_eq!(records_from_file.len(), 4, "File should contain all 4 records");
        assert_eq!(records_from_file[0], record1);
        assert_eq!(records_from_file[1], record2);
        assert_eq!(records_from_file[2], record3);
        assert_eq!(records_from_file[3], record4);
    }

    #[test]
    fn test_periodic_flush_infrequent_records() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        let flush_interval_ms = 100;
        let config =
            WalWriterConfig { max_buffer_size: 100, flush_interval_ms: Some(flush_interval_ms) };
        let mut writer = WalWriter::new(test_file_path.clone(), config);
        deterministic_clock(&mut writer);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let initial_last_flush_time = writer.last_flush_time;

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(1000) };
        assert!(writer.add_record(&record1.clone()).is_ok());
        assert_eq!(writer.buffer.len(), 1);
        // No flush yet, so last_flush_time should be from init
        assert_eq!(writer.last_flush_time, initial_last_flush_time);

        advance_clock(&mut writer, flush_interval_ms + 50);

        let record2 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(1001) };
        // This add_record will add record2 to buffer, then trigger flush of [record1, record2].
        assert!(writer.add_record(&record2.clone()).is_ok());
        assert!(
            writer.buffer.is_empty(),
            "Buffer should be empty after periodic flush of record1 and record2"
        );
        assert!(
            writer.last_flush_time > initial_last_flush_time,
            "last_flush_time should have updated after flushing record1 and record2"
        );

        let records_from_file1 =
            read_records_from_file(&test_file_path).expect("Read failed stage 1");
        assert_eq!(records_from_file1.len(), 2, "File should contain record1 and record2");
        assert_eq!(records_from_file1[0], record1);
        assert_eq!(records_from_file1[1], record2);

        fs::remove_file(&test_file_path).expect("Remove the first phase WAL before the next check");

        let last_flush_time_after_r1_r2_flush = writer.last_flush_time;
        advance_clock(&mut writer, flush_interval_ms + 50);

        let record3 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(1002) };
        // This add_record will add record3 to buffer, then trigger flush of [record3].
        assert!(writer.add_record(&record3.clone()).is_ok());
        assert!(writer.buffer.is_empty(), "Buffer should be empty after periodic flush of record3");
        assert!(
            writer.last_flush_time > last_flush_time_after_r1_r2_flush,
            "last_flush_time should have updated after flushing record3"
        );

        let records_from_file2 =
            read_records_from_file(&test_file_path).expect("Read failed stage 2");
        assert_eq!(records_from_file2.len(), 1, "File should contain only record3");
        assert_eq!(records_from_file2[0], record3);
    }

    #[test]
    fn test_periodic_interaction_commit_before_periodic() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        let flush_interval_ms = 200;
        // High max_buffer_size to ensure it's not the trigger
        let config =
            WalWriterConfig { max_buffer_size: 100, flush_interval_ms: Some(flush_interval_ms) };
        let mut writer = WalWriter::new(test_file_path.clone(), config);
        deterministic_clock(&mut writer);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(1100) };
        assert!(writer.add_record(&record1).is_ok());
        let time_after_record1 = writer.now();
        writer.last_flush_time = Some(time_after_record1); // Simulate this was the last flush time

        // Wait for a duration less than the interval, then commit
        advance_clock(&mut writer, flush_interval_ms / 2);

        let LogRecord::BeginTransaction { lsn: prev_lsn_for_commit, .. } = record1 else {
            panic!("Expected BeginTransaction record for record1")
        };
        let record_commit = LogRecord::CommitTransaction {
            lsn: next_lsn(),
            tx_id: TransactionId(1100),
            prev_lsn: prev_lsn_for_commit,
        };
        assert!(writer.add_record(&record_commit).is_ok(), "Commit flush failed");
        // Commit should have flushed record1 and record_commit
        assert!(writer.buffer.is_empty(), "Buffer should be empty after commit flush");
        assert!(test_file_path.exists(), "WAL file should exist after commit flush");
        assert!(
            writer.last_flush_time.is_some()
                && writer.last_flush_time.unwrap() > time_after_record1,
            "last_flush_time should update after commit flush"
        );

        let written_records = read_records_from_file(&test_file_path).expect("Read failed");
        assert_eq!(written_records.len(), 2);
        assert_eq!(written_records[0], record1);
        assert_eq!(written_records[1], record_commit);

        let last_flush_after_commit = writer.last_flush_time.unwrap();

        // The original deadline has elapsed, but commit moved the deadline.
        advance_clock(&mut writer, flush_interval_ms / 2);
        let buffered = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(1102) };
        writer.add_record(&buffered).unwrap();
        assert_eq!(writer.buffer.len(), 1);
        assert_eq!(writer.last_flush_time, Some(last_flush_after_commit));
        assert_eq!(read_records_from_file(&test_file_path).unwrap().len(), 2);

        // Exactly one interval after the commit, the next arrival flushes both.
        advance_clock(&mut writer, flush_interval_ms / 2);
        let record_after_wait =
            LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(1101) };

        // Adding record_after_wait. Since last_flush_time was updated by the commit,
        // and we've waited longer than flush_interval_ms, a periodic flush *will* occur here for record_after_wait.
        assert!(writer.add_record(&record_after_wait.clone()).is_ok());
        assert!(
            writer.buffer.is_empty(),
            "Buffer should be empty after periodic flush of record_after_wait"
        );
        assert!(
            writer.last_flush_time.unwrap() > last_flush_after_commit,
            "last_flush_time should have changed due to periodic flush"
        );

        // Verify record_after_wait was flushed
        let records_after_wait_flush =
            read_records_from_file(&test_file_path).expect("Read failed after wait");
        // The file initially had record1 and record_commit. Append both new arrivals.
        assert_eq!(
            records_after_wait_flush.len(),
            4,
            "File should contain the committed records and both new arrivals"
        );
        assert_eq!(records_after_wait_flush[2], buffered);
        assert_eq!(records_after_wait_flush[3], record_after_wait);
    }

    #[test]
    fn test_periodic_interaction_commit_after_periodic() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        let flush_interval_ms = 100;
        let config =
            WalWriterConfig { max_buffer_size: 100, flush_interval_ms: Some(flush_interval_ms) };
        let mut writer = WalWriter::new(test_file_path.clone(), config);
        deterministic_clock(&mut writer);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(1200) };
        assert!(writer.add_record(&record1).is_ok());
        let time_after_record1_add = writer.last_flush_time.unwrap_or_else(Instant::now);

        // Wait for periodic flush to be due
        advance_clock(&mut writer, flush_interval_ms + 50);

        // A commit takes priority even if periodic flushing is due; both records flush together.
        let LogRecord::BeginTransaction { lsn: prev_lsn_for_commit2, .. } = record1 else {
            panic!("Expected BeginTransaction record for record1")
        };
        let record_commit = LogRecord::CommitTransaction {
            lsn: next_lsn(),
            tx_id: TransactionId(1200),
            prev_lsn: prev_lsn_for_commit2,
        };
        assert!(writer.add_record(&record_commit).is_ok(), "Add record commit failed");

        // One commit-triggered flush includes both records.
        assert!(writer.buffer.is_empty(), "Buffer should be empty");
        assert!(test_file_path.exists(), "WAL file should exist");
        assert!(
            writer.last_flush_time.is_some()
                && writer.last_flush_time.unwrap() > time_after_record1_add,
            "last_flush_time should update"
        );

        let flushed_records = read_records_from_file(&test_file_path).expect("Read failed");
        assert_eq!(
            flushed_records.len(),
            2,
            "Should have flushed record1 and record_commit together"
        );
        assert_eq!(flushed_records[0], record1);
        assert_eq!(flushed_records[1], record_commit);
    }

    #[test]
    fn test_last_flush_time_updated_on_size_based_flush() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        let config = WalWriterConfig { max_buffer_size: 2, flush_interval_ms: Some(100_000) }; // Long interval
        let mut writer = WalWriter::new(test_file_path.clone(), config);
        deterministic_clock(&mut writer);
        let initial_last_flush_time = writer.last_flush_time;
        assert!(initial_last_flush_time.is_some());

        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        writer
            .add_record(&LogRecord::BeginTransaction {
                lsn: next_lsn(),
                tx_id: TransactionId(1300),
            })
            .unwrap();
        assert_eq!(
            writer.last_flush_time, initial_last_flush_time,
            "last_flush_time should not change before flush condition met"
        );

        advance_clock(&mut writer, 1);
        writer
            .add_record(&LogRecord::BeginTransaction {
                lsn: next_lsn(),
                tx_id: TransactionId(1301),
            })
            .unwrap(); // Triggers size-based flush
        assert!(
            writer.last_flush_time > initial_last_flush_time,
            "last_flush_time should update after size-based flush"
        );
        assert!(writer.buffer.is_empty());
    }

    #[test]
    fn test_last_flush_time_updated_on_commit_based_flush() {
        let dir = tempfile::tempdir().unwrap();
        let test_file_path = dir.path().join("writer.wal");
        let config = WalWriterConfig { max_buffer_size: 100, flush_interval_ms: Some(100_000) }; // Long interval
        let mut writer = WalWriter::new(test_file_path.clone(), config);
        deterministic_clock(&mut writer);
        let initial_last_flush_time = writer.last_flush_time;
        assert!(initial_last_flush_time.is_some());

        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        let record1 = LogRecord::BeginTransaction { lsn: next_lsn(), tx_id: TransactionId(1400) };
        writer.add_record(&record1).unwrap();
        assert_eq!(
            writer.last_flush_time, initial_last_flush_time,
            "last_flush_time should not change for non-commit record"
        );

        let LogRecord::BeginTransaction { lsn: prev_lsn_for_commit3, .. } = record1 else {
            panic!("Expected BeginTransaction record for record1")
        };
        let record_commit = LogRecord::CommitTransaction {
            lsn: next_lsn(),
            tx_id: TransactionId(1400),
            prev_lsn: prev_lsn_for_commit3,
        };
        advance_clock(&mut writer, 1);
        writer.add_record(&record_commit).unwrap(); // Triggers commit-based flush
        assert!(
            writer.last_flush_time > initial_last_flush_time,
            "last_flush_time should update after commit-based flush"
        );
        assert!(writer.buffer.is_empty());
    }

    #[test]
    fn issue_129_torn_flush_at_every_byte_offset_recovers_cleanly() {
        use crate::core::common::types::ids::{PageId, SlotId};
        use crate::core::wal::WalReader;

        let build_batch = |start_lsn: u64, tx_id: u64| -> Vec<LogRecord> {
            vec![
                LogRecord::BeginTransaction { lsn: start_lsn, tx_id: TransactionId(tx_id) },
                LogRecord::InsertRecord {
                    lsn: start_lsn + 1,
                    tx_id: TransactionId(tx_id),
                    prev_lsn: start_lsn,
                    page_id: PageId(7),
                    slot_id: SlotId(1),
                    record_data: vec![0xAA; 2],
                },
                LogRecord::InsertRecord {
                    lsn: start_lsn + 2,
                    tx_id: TransactionId(tx_id),
                    prev_lsn: start_lsn + 1,
                    page_id: PageId(7),
                    slot_id: SlotId(2),
                    record_data: vec![0xBB; 2],
                },
            ]
        };

        // Measure the exact encoded byte length of the 3-record multi-record buffer.
        let sample_batch = build_batch(10, 2);
        let batch_byte_len: usize = sample_batch
            .iter()
            .map(|rec| {
                4 + crate::core::common::bincode_compat::serialize_to_vec(rec).unwrap().len()
            })
            .sum();
        assert!(batch_byte_len > 30, "multi-record batch should span many bytes");

        // Test both starting from an existing WAL (with a prior committed tx) and from a brand-new file.
        for with_prior_commit in [false, true] {
            // Stop the flush at every byte offset 0..=batch_byte_len (including 0..batch_byte_len
            // short writes AND sync_all failure after all bytes reached the file).
            for cutoff in 0..=batch_byte_len {
                let dir = tempfile::tempdir().unwrap();
                let wal_path = dir.path().join("torn_flush.wal");
                let config = WalWriterConfig { max_buffer_size: 100, flush_interval_ms: None };
                let mut writer = WalWriter::new(wal_path.clone(), config);

                let mut expected_before = Vec::new();
                if with_prior_commit {
                    let begin0 = LogRecord::BeginTransaction { lsn: 1, tx_id: TransactionId(1) };
                    let commit0 = LogRecord::CommitTransaction {
                        lsn: 2,
                        tx_id: TransactionId(1),
                        prev_lsn: 1,
                    };
                    writer.add_record(&begin0).unwrap();
                    writer.add_record(&commit0).unwrap();
                    expected_before.push(begin0);
                    expected_before.push(commit0);
                }

                let batch = build_batch(10, 2);
                for rec in &batch {
                    writer.add_record(rec).unwrap();
                }

                let err = writer
                    .flush_with_io(
                        |file, bytes| {
                            assert_eq!(bytes.len(), batch_byte_len);
                            if cutoff < bytes.len() {
                                file.write_all(&bytes[..cutoff])?;
                                Err(IoError::new(
                                    IoErrorKind::WriteZero,
                                    format!("injected short write at byte {cutoff}"),
                                ))
                            } else {
                                file.write_all(bytes)
                            }
                        },
                        |file| {
                            if cutoff == batch_byte_len {
                                Err(IoError::other("injected sync failure after full write"))
                            } else {
                                file.sync_all()
                            }
                        },
                        |file, len| {
                            file.set_len(len)?;
                            file.sync_all()
                        },
                    )
                    .expect_err("injected flush fault must fail");
                assert!(
                    err.kind() == IoErrorKind::WriteZero || err.kind() == IoErrorKind::Other,
                    "unexpected error kind at cutoff {cutoff}: {err:?}"
                );

                // Immediately after the failed flush, WalReader must cleanly read all prior
                // committed records with no torn tail or InvalidRecordLength error.
                let after_fault = WalReader::with_defaults(&wal_path)
                    .read_all_records()
                    .unwrap_or_else(|e| {
                        panic!(
                            "WAL unreadable right after torn flush (prior={with_prior_commit}, cutoff={cutoff}): {e}"
                        )
                    });
                assert_eq!(after_fault, expected_before);

                // Commit the batch through the normal add_record/flush path, plus a second
                // transaction on key boundary offsets so every byte offset is verified while
                // keeping fsync overhead well below CI slow-test timeouts.
                let commit2 =
                    LogRecord::CommitTransaction { lsn: 13, tx_id: TransactionId(2), prev_lsn: 12 };
                writer.add_record(&commit2).unwrap();

                let mut expected_all = expected_before;
                expected_all.extend(batch);
                expected_all.push(commit2);

                if matches!(cutoff, 0 | 2 | 4 | 9) || cutoff == batch_byte_len {
                    let begin3 = LogRecord::BeginTransaction { lsn: 14, tx_id: TransactionId(3) };
                    let commit3 = LogRecord::CommitTransaction {
                        lsn: 15,
                        tx_id: TransactionId(3),
                        prev_lsn: 14,
                    };
                    writer.add_record(&begin3).unwrap();
                    writer.add_record(&commit3).unwrap();
                    expected_all.push(begin3);
                    expected_all.push(commit3);
                }

                let recovered = WalReader::with_defaults(&wal_path)
                    .read_all_records()
                    .unwrap_or_else(|e| {
                        panic!(
                            "WAL unreadable after subsequent commit (prior={with_prior_commit}, cutoff={cutoff}): {e}"
                        )
                    });
                assert_eq!(
                    recovered, expected_all,
                    "recovered records mismatch (prior={with_prior_commit}, cutoff={cutoff})"
                );
            }
        }
    }

    #[test]
    fn issue_129_failed_rollback_blocks_append_until_truncation_succeeds() {
        use crate::core::wal::WalReader;

        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("deferred_truncate.wal");
        let config = WalWriterConfig { max_buffer_size: 100, flush_interval_ms: None };
        let mut writer = WalWriter::new(wal_path.clone(), config);

        let begin1 = LogRecord::BeginTransaction { lsn: 1, tx_id: TransactionId(1) };
        let commit1 = LogRecord::CommitTransaction { lsn: 2, tx_id: TransactionId(1), prev_lsn: 1 };
        writer.add_record(&begin1).unwrap();
        writer.add_record(&commit1).unwrap();

        let begin2 = LogRecord::BeginTransaction { lsn: 3, tx_id: TransactionId(2) };
        writer.add_record(&begin2).unwrap();

        // Tear after 2 bytes AND fail the immediate rollback truncation.
        assert!(writer
            .flush_with_io(
                |file, bytes| {
                    file.write_all(&bytes[..2])?;
                    Err(IoError::new(IoErrorKind::WriteZero, "torn 2-byte prefix"))
                },
                |file| file.sync_all(),
                |_file, _len| Err(IoError::other("rollback truncate failed")),
            )
            .is_err());

        // While truncation keeps failing, the writer must refuse to write behind the torn tail.
        let mut write_attempted = false;
        assert!(writer
            .flush_with_io(
                |_file, _bytes| {
                    write_attempted = true;
                    Ok(())
                },
                |file| file.sync_all(),
                |_file, _len| Err(IoError::other("rollback truncate still failing")),
            )
            .is_err());
        assert!(!write_attempted, "writer must never append behind an un-truncated torn tail");

        // Once the filesystem recovers, the next commit truncates the torn bytes first,
        // appends cleanly, and WalReader reads the complete log back.
        let commit2 = LogRecord::CommitTransaction { lsn: 4, tx_id: TransactionId(2), prev_lsn: 3 };
        writer.add_record(&commit2).unwrap();

        let recovered = WalReader::with_defaults(&wal_path).read_all_records().unwrap();
        assert_eq!(recovered, vec![begin1, commit1, begin2, commit2]);
    }

    #[test]
    fn issue_129_pending_rollback_never_zero_extends_externally_truncated_wal() {
        use crate::core::wal::WalReader;

        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("external_reset.wal");
        let config = WalWriterConfig { max_buffer_size: 100, flush_interval_ms: None };
        let mut writer = WalWriter::new(wal_path.clone(), config);

        let begin1 = LogRecord::BeginTransaction { lsn: 1, tx_id: TransactionId(1) };
        let commit1 = LogRecord::CommitTransaction { lsn: 2, tx_id: TransactionId(1), prev_lsn: 1 };
        writer.add_record(&begin1).unwrap();
        writer.add_record(&commit1).unwrap();

        let begin2 = LogRecord::BeginTransaction { lsn: 3, tx_id: TransactionId(2) };
        writer.add_record(&begin2).unwrap();

        // Tear after 2 bytes AND fail immediate rollback -> pending_truncate_len = Some(prior_len > 0).
        assert!(writer
            .flush_with_io(
                |file, bytes| {
                    file.write_all(&bytes[..2])?;
                    Err(IoError::new(IoErrorKind::WriteZero, "torn 2-byte prefix"))
                },
                |file| file.sync_all(),
                |_file, _len| Err(IoError::other("rollback truncate failed")),
            )
            .is_err());

        // Simulate external checkpoint/reset truncating the WAL to 0 bytes before the next flush.
        std::fs::OpenOptions::new().write(true).truncate(true).open(&wal_path).unwrap();
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), 0);

        // Next flush must NOT zero-extend back up to pending_truncate_len (which would inject
        // 0-length frames and break WalReader with InvalidRecordLength { length: 0 }).
        let commit2 = LogRecord::CommitTransaction { lsn: 4, tx_id: TransactionId(2), prev_lsn: 3 };
        writer.add_record(&commit2).unwrap();

        let recovered = WalReader::with_defaults(&wal_path).read_all_records().unwrap();
        assert_eq!(recovered, vec![begin2, commit2]);
    }

    #[test]
    fn issue_129_empty_buffer_flush_completes_pending_rollback() {
        use crate::core::wal::WalReader;

        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("empty_buffer_rollback.wal");
        let config = WalWriterConfig { max_buffer_size: 100, flush_interval_ms: None };
        let mut writer = WalWriter::new(wal_path.clone(), config);

        let begin1 = LogRecord::BeginTransaction { lsn: 1, tx_id: TransactionId(1) };
        let commit1 = LogRecord::CommitTransaction { lsn: 2, tx_id: TransactionId(1), prev_lsn: 1 };
        writer.add_record(&begin1).unwrap();
        writer.add_record(&commit1).unwrap();
        let durable_len = std::fs::metadata(&wal_path).unwrap().len();

        let begin2 = LogRecord::BeginTransaction { lsn: 3, tx_id: TransactionId(2) };
        writer.add_record(&begin2).unwrap();
        assert!(writer
            .flush_with_io(
                |file, bytes| {
                    file.write_all(&bytes[..2])?;
                    Err(IoError::new(IoErrorKind::WriteZero, "torn 2-byte prefix"))
                },
                |file| file.sync_all(),
                |_file, _len| Err(IoError::other("rollback truncate failed")),
            )
            .is_err());
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), durable_len + 2);

        // Even if the buffer is cleared, a subsequent flush must still repair the torn tail.
        writer.buffer.clear();
        writer.flush().unwrap();
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), durable_len);
        assert!(writer.pending_truncate_len.is_none());

        let recovered = WalReader::with_defaults(&wal_path).read_all_records().unwrap();
        assert_eq!(recovered, vec![begin1, commit1]);
    }
}
