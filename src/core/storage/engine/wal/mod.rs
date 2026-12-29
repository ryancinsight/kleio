use crate::core::common::traits::{DataDeserializer, DataSerializer};
use crate::core::common::types::Lsn; // Added Lsn
use crate::core::common::OxidbError;
use consus_compression::{Checksum, Crc32};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf}; // Corrected path for traits
use std::sync::Mutex;

/// Operation type identifier for a 'Put' (insert/update) operation in the WAL.
const PUT_OPERATION: u8 = 0x01;
/// Operation type identifier for a 'Delete' operation in the WAL.
const DELETE_OPERATION: u8 = 0x02;
/// Operation type identifier for a transaction commit operation in the WAL.
const TRANSACTION_COMMIT_OPERATION: u8 = 0x03;
/// Operation type identifier for a transaction rollback operation in the WAL.
const TRANSACTION_ROLLBACK_OPERATION: u8 = 0x04;

/// Longest key or value that a record may declare.
pub(crate) const MAX_FIELD_BYTES: usize = 1_000_000_000;

/// Represents an entry in the Write-Ahead Log (WAL).
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum WalEntry {
    /// Represents a 'Put' operation with a key and a value.
    Put { lsn: Lsn, transaction_id: u64, key: Vec<u8>, value: Vec<u8> },
    /// Represents a 'Delete' operation with a key.
    Delete { lsn: Lsn, transaction_id: u64, key: Vec<u8> },
    /// Marks the commit of a transaction.
    TransactionCommit { lsn: Lsn, transaction_id: u64 },
    /// Marks the rollback of a transaction.
    TransactionRollback { lsn: Lsn, transaction_id: u64 },
}

impl DataSerializer<Self> for WalEntry {
    /// Serializes a `WalEntry` into a byte stream.
    /// The format is:
    /// - Operation type (1 byte)
    /// - LSN (8 bytes)
    /// - Transaction ID (8 bytes, for Put, Delete, Commit, Rollback)
    /// - Key (length-prefixed Vec<u8>, for Put, Delete)
    /// - Value (length-prefixed Vec<u8>, only for Put operation)
    /// - CRC32 checksum (4 bytes) of all preceding data in this entry.
    fn serialize<W: Write>(value: &Self, writer: &mut W) -> Result<(), OxidbError> {
        writer.write_all(&value.encode()?)?;
        Ok(())
    }
}

impl WalEntry {
    const fn encoded_len(&self) -> usize {
        match self {
            WalEntry::Put { key, value, .. } => 37 + key.len() + value.len(),
            WalEntry::Delete { key, .. } => 29 + key.len(),
            WalEntry::TransactionCommit { .. } | WalEntry::TransactionRollback { .. } => 21,
        }
    }

    // Build the complete checksummed frame once. Serialization and physical
    // append share the bytes without a second record-sized buffer.
    fn encode(&self) -> Result<Vec<u8>, OxidbError> {
        let mut buffer = Vec::with_capacity(self.encoded_len());
        match self {
            Self::Put { lsn, transaction_id, key, value } => {
                buffer.push(PUT_OPERATION);
                buffer.extend_from_slice(&lsn.to_le_bytes());
                buffer.extend_from_slice(&transaction_id.to_le_bytes());
                <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(key, &mut buffer)?;
                <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(value, &mut buffer)?;
            }
            Self::Delete { lsn, transaction_id, key } => {
                buffer.push(DELETE_OPERATION);
                buffer.extend_from_slice(&lsn.to_le_bytes());
                buffer.extend_from_slice(&transaction_id.to_le_bytes());
                <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(key, &mut buffer)?;
            }
            Self::TransactionCommit { lsn, transaction_id } => {
                buffer.push(TRANSACTION_COMMIT_OPERATION);
                buffer.extend_from_slice(&lsn.to_le_bytes());
                buffer.extend_from_slice(&transaction_id.to_le_bytes());
            }
            Self::TransactionRollback { lsn, transaction_id } => {
                buffer.push(TRANSACTION_ROLLBACK_OPERATION);
                buffer.extend_from_slice(&lsn.to_le_bytes());
                buffer.extend_from_slice(&transaction_id.to_le_bytes());
            }
        }

        // Legacy WAL stores the IEEE (not Castagnoli) CRC in little-endian order.
        let checksum = Crc32::compute_slice(&buffer);

        buffer.extend_from_slice(&checksum.to_le_bytes());
        debug_assert_eq!(buffer.len(), self.encoded_len());
        Ok(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn crc32_empty_input() {
        assert_eq!(Crc32::compute_slice(&[]), 0);
    }

    #[test]
    fn crc32_known_values() {
        assert_eq!(Crc32::compute_slice(b"123456789"), 0xCBF4_3926);
        assert_eq!(
            Crc32::compute_slice(b"The quick brown fox jumps over the lazy dog"),
            0x414F_A339
        );
    }

    #[test]
    fn crc32_incremental_hashing() {
        let mut crc = Crc32::new();
        for chunk in [b"Hello".as_slice(), b", ", b"World!"] {
            crc.update(chunk);
        }
        assert_eq!(crc.finalize(), Crc32::compute_slice(b"Hello, World!"));
    }

    #[test]
    fn crc32_verify_expected_checksum() {
        let checksum = Crc32::compute_slice(b"Test data");
        assert_eq!(Crc32::compute_slice(b"Test data"), checksum);
        assert_ne!(Crc32::compute_slice(b"Test data"), checksum.wrapping_add(1));
    }

    #[test]
    fn crc32_matches_independent_bitwise_reference() {
        // Test-only bit-at-a-time oracle, not the production lookup table.
        fn reference(data: &[u8]) -> u32 {
            let mut crc = u32::MAX;
            for &byte in data {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            !crc
        }

        let mut data = [0; 1024];
        let seed = tyche_core::Seed::new(123456789u64);
        for (idx, byte) in data.iter_mut().enumerate() {
            let word = tyche_core::Counter::<
                tyche_core::UserDomain<0x5741_4C30>,
                tyche_core::SplitMix64,
            >::word(seed, 0, idx as u64);
            *byte = (word >> 56) as u8;
        }
        for end in 0..=data.len() {
            let input = &data[..end];
            let expected = reference(input);
            assert_eq!(Crc32::compute_slice(input), expected);
            let mut crc = Crc32::new();
            for chunk in input.chunks(17) {
                crc.update(chunk);
            }
            assert_eq!(crc.finalize(), expected);
        }
    }

    #[test]
    fn holds_complete_record_handles_empty_and_corrupted_op_tag() {
        assert!(!WalEntry::holds_complete_record(&[]));
        assert!(!WalEntry::holds_complete_record(&[PUT_OPERATION]));
        let entries = [
            WalEntry::Put { lsn: 5, transaction_id: 2, key: b"k".to_vec(), value: b"val".to_vec() },
            WalEntry::Delete { lsn: 6, transaction_id: 2, key: b"k".to_vec() },
            WalEntry::TransactionCommit { lsn: 7, transaction_id: 2 },
            WalEntry::TransactionRollback { lsn: 8, transaction_id: 3 },
        ];
        for entry in entries {
            let mut raw = Vec::new();
            WalEntry::serialize(&entry, &mut raw).unwrap();
            let mut flipped_op = raw.clone();
            flipped_op[0] = if raw[0] == PUT_OPERATION { DELETE_OPERATION } else { PUT_OPERATION };
            assert!(WalEntry::holds_complete_record(&flipped_op));
            let mut prefixed = vec![0xaa, 0xbb, 0xcc];
            prefixed.extend_from_slice(&raw);
            assert!(WalEntry::holds_complete_record(&prefixed));
            assert!(!WalEntry::holds_complete_record(&raw[..raw.len() - 1]));
        }

        // Large adversarial tail filled with valid op tags and huge lengths must not allocate or match.
        let mut adversarial = vec![0u8; 64 * 1024];
        for chunk in adversarial.chunks_exact_mut(32) {
            chunk[0] = PUT_OPERATION;
            chunk[17..25].copy_from_slice(&50_000u64.to_be_bytes());
        }
        assert!(!WalEntry::holds_complete_record(&adversarial));

        // Corrupt 900 MB length prefix on a tiny buffer returns UnexpectedEof without huge allocation.
        let mut corrupt_len = vec![PUT_OPERATION];
        corrupt_len.extend_from_slice(&1u64.to_le_bytes());
        corrupt_len.extend_from_slice(&2u64.to_le_bytes());
        corrupt_len.extend_from_slice(&900_000_000u64.to_be_bytes());
        corrupt_len.extend_from_slice(b"short");
        assert!(matches!(
            WalEntry::deserialize(&mut Cursor::new(corrupt_len)),
            Err(OxidbError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn legacy_wal_bytes_and_checksum_rejection() {
        // Independently generated with Python struct (<BQQ, >Q byte lengths)
        // and zlib.crc32. Include all four record types and non-ASCII payloads.
        let cases: [(WalEntry, &[u8]); 4] = [
            (
                WalEntry::Put {
                    lsn: 0x0102_0304_0506_0708,
                    transaction_id: 0x1112_1314_1516_1718,
                    key: vec![0x6b, 0x00, 0xff],
                    value: vec![0x80, 0x76],
                },
                &[
                    0x01, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x18, 0x17, 0x16, 0x15,
                    0x14, 0x13, 0x12, 0x11, 0, 0, 0, 0, 0, 0, 0, 3, 0x6b, 0, 0xff, 0, 0, 0, 0, 0,
                    0, 0, 2, 0x80, 0x76, 0x81, 0x82, 0x10, 0xb6,
                ],
            ),
            (
                WalEntry::Delete { lsn: 5, transaction_id: 6, key: vec![] },
                &[
                    2, 5, 0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                    0x4e, 0xba, 0x1b, 0xc2,
                ],
            ),
            (
                WalEntry::TransactionCommit { lsn: 7, transaction_id: 8 },
                &[3, 7, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0xf9, 0x49, 0x69, 0xb4],
            ),
            (
                WalEntry::TransactionRollback { lsn: 9, transaction_id: 10 },
                &[4, 9, 0, 0, 0, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0, 0, 0, 0x64, 0xc4, 0x5c, 0xf6],
            ),
        ];
        for (entry, expected) in cases {
            let mut actual = Vec::new();
            WalEntry::serialize(&entry, &mut actual).unwrap();
            assert_eq!(actual, expected);
            assert_eq!(WalEntry::deserialize(&mut Cursor::new(expected)).unwrap(), entry);

            let mut corrupt_positions = vec![1, 9, expected.len() - 1];
            if matches!(&entry, WalEntry::Put { .. }) {
                corrupt_positions.extend([25, 37]); // First key and final value bytes.
            }
            for index in corrupt_positions {
                let mut corrupt = expected.to_vec();
                corrupt[index] ^= 1;
                assert!(matches!(
                    WalEntry::deserialize(&mut Cursor::new(corrupt)),
                    Err(OxidbError::Deserialization(message))
                        if message == "WAL entry checksum mismatch"
                ));
            }

            for length in 0..expected.len() {
                assert!(matches!(
                    WalEntry::deserialize(&mut Cursor::new(&expected[..length])),
                    Err(OxidbError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof
                ));
            }
        }
    }

    #[test]
    fn fragmented_and_interrupted_reader_preserves_record_boundary() {
        struct Fragmented<R> {
            inner: R,
            interrupt: bool,
        }

        impl<R: Read> Read for Fragmented<R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.interrupt = !self.interrupt;
                if self.interrupt {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                let length = buf.len().min(3);
                self.inner.read(&mut buf[..length])
            }
        }

        let entries = [
            WalEntry::Put {
                lsn: 1,
                transaction_id: 2,
                key: b"key".to_vec(),
                value: vec![0xff; 64],
            },
            WalEntry::Delete { lsn: 3, transaction_id: 2, key: b"key".to_vec() },
            WalEntry::TransactionCommit { lsn: 4, transaction_id: 2 },
            WalEntry::TransactionRollback { lsn: 5, transaction_id: 3 },
        ];
        let mut bytes = Vec::new();
        for entry in &entries {
            WalEntry::serialize(entry, &mut bytes).unwrap();
        }
        let mut reader = Fragmented { inner: Cursor::new(bytes), interrupt: false };
        for entry in entries {
            assert_eq!(WalEntry::deserialize(&mut reader).unwrap(), entry);
        }
        assert!(matches!(
            WalEntry::deserialize(&mut reader),
            Err(OxidbError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn oversized_payload_remains_rejected_before_reading_body() {
        let mut bytes = vec![PUT_OPERATION];
        bytes.extend_from_slice(&1u64.to_le_bytes());
        bytes.extend_from_slice(&2u64.to_le_bytes());
        bytes.extend_from_slice(&1_000_000_001u64.to_be_bytes());
        let mut cursor = Cursor::new(bytes);
        assert!(matches!(
            WalEntry::deserialize(&mut cursor),
            Err(OxidbError::Deserialization(message))
                if message.contains("exceeds maximum allowed size")
        ));
        assert_eq!(cursor.position(), 25);
    }

    #[test]
    fn underlying_io_error_is_preserved() {
        struct FailAfterTag(bool);

        impl Read for FailAfterTag {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "test reader"));
                }
                self.0 = true;
                buf[0] = PUT_OPERATION;
                Ok(1)
            }
        }

        assert!(matches!(
            WalEntry::deserialize(&mut FailAfterTag(false)),
            Err(OxidbError::Io(error))
                if error.kind() == io::ErrorKind::PermissionDenied
                    && error.to_string() == "test reader"
        ));
    }

    #[test]
    fn reader_specific_read_exact_is_preserved() {
        struct ExactOnly<R>(R);

        impl<R: Read> Read for ExactOnly<R> {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::Unsupported))
            }

            fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
                self.0.read_exact(buf)
            }
        }

        let entry = WalEntry::Put {
            lsn: 1,
            transaction_id: 2,
            key: b"k".to_vec(),
            value: b"value".to_vec(),
        };
        let mut bytes = Vec::new();
        WalEntry::serialize(&entry, &mut bytes).unwrap();
        let mut reader = ExactOnly(Cursor::new(bytes));
        assert_eq!(WalEntry::deserialize(&mut reader).unwrap(), entry);
    }

    #[test]
    fn invalid_operation_type_does_not_consume_header_or_trailer() {
        for (tag, expected) in [
            (0, "Read a zero byte where WAL operation type was expected. Possible file corruption or premature EOF."),
            (0xFF, "Unknown WAL operation type: 255"),
        ] {
            let mut reader = Cursor::new([tag, 3, 2, 1, 0]);
            assert!(matches!(
                WalEntry::deserialize(&mut reader),
                Err(OxidbError::Deserialization(message)) if message == expected
            ));
            assert_eq!(reader.position(), 1);
        }
    }

    #[test]
    fn test_wal_entry_serialize_deserialize() {
        let put_entry = WalEntry::Put {
            lsn: 0,
            transaction_id: 1,
            key: b"test_key".to_vec(),
            value: b"test_value".to_vec(),
        };
        let delete_entry =
            WalEntry::Delete { lsn: 1, transaction_id: 2, key: b"test_key_delete".to_vec() };
        let commit_entry = WalEntry::TransactionCommit { lsn: 2, transaction_id: 3 };
        let rollback_entry = WalEntry::TransactionRollback { lsn: 3, transaction_id: 4 };

        let entries = vec![put_entry, delete_entry, commit_entry, rollback_entry];

        for original_entry in entries {
            let mut buffer = Vec::new();
            WalEntry::serialize(&original_entry, &mut buffer)
                .expect("Serialization of WAL entry failed in test");

            let mut reader = Cursor::new(&buffer);
            let deserialized_entry = WalEntry::deserialize(&mut reader)
                .expect("Deserialization of WAL entry failed in test");
            assert_eq!(&original_entry, &deserialized_entry);
        }
    }

    #[test]
    fn test_wal_entry_sequential_deserialization() {
        let entry1 = WalEntry::Put {
            lsn: 100,
            transaction_id: 10,
            key: b"key1".to_vec(),
            value: b"value1".to_vec(),
        };
        let entry2 = WalEntry::Delete { lsn: 101, transaction_id: 11, key: b"key1".to_vec() };
        let entry3 = WalEntry::TransactionCommit { lsn: 102, transaction_id: 11 };
        let entry4 = WalEntry::Put {
            lsn: 103,
            transaction_id: 12,
            key: b"key2".to_vec(),
            value: b"value2_longer".to_vec(),
        };
        let entry5 = WalEntry::TransactionRollback { lsn: 104, transaction_id: 12 };

        let mut buffer = Vec::new();
        WalEntry::serialize(&entry1, &mut buffer).expect("Serialize entry1 failed");
        WalEntry::serialize(&entry2, &mut buffer).expect("Serialize entry2 failed");
        WalEntry::serialize(&entry3, &mut buffer).expect("Serialize entry3 failed");
        WalEntry::serialize(&entry4, &mut buffer).expect("Serialize entry4 failed");
        WalEntry::serialize(&entry5, &mut buffer).expect("Serialize entry5 failed");

        let mut cursor = Cursor::new(&buffer);

        assert_eq!(WalEntry::deserialize(&mut cursor).expect("Deserialize entry1 failed"), entry1);
        assert_eq!(WalEntry::deserialize(&mut cursor).expect("Deserialize entry2 failed"), entry2);
        assert_eq!(WalEntry::deserialize(&mut cursor).expect("Deserialize entry3 failed"), entry3);
        assert_eq!(WalEntry::deserialize(&mut cursor).expect("Deserialize entry4 failed"), entry4);
        assert_eq!(WalEntry::deserialize(&mut cursor).expect("Deserialize entry5 failed"), entry5);

        // Try to deserialize again, expecting EOF
        match WalEntry::deserialize(&mut cursor) {
            Err(OxidbError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                // This is the expected outcome
            }
            Ok(entry) => panic!("Expected EOF error, but got an entry: {:?}", entry),
            Err(e) => panic!("Expected EOF error, but got a different error: {:?}", e),
        }
    }
    #[test]
    fn test_wal_writer_keeps_handle_open_and_syncs_decisions_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("batch.db");
        let writer = WalWriter::new(&db_path);

        for i in 0..1_000_u64 {
            writer
                .log_entry(&WalEntry::Put {
                    lsn: i + 1,
                    transaction_id: 42,
                    key: format!("k{i}").into_bytes(),
                    value: format!("v{i}").into_bytes(),
                })
                .expect("put");
        }
        writer
            .log_entry(&WalEntry::TransactionCommit { lsn: 1_001, transaction_id: 42 })
            .expect("commit");
        assert_eq!(writer.io_counts_for_test(), (1, 1));

        writer.close_handle();
        writer
            .log_entry(&WalEntry::Put {
                lsn: 1_002,
                transaction_id: 0,
                key: b"auto1".to_vec(),
                value: b"val1".to_vec(),
            })
            .expect("tx0 put");
        writer
            .log_entry(&WalEntry::Delete { lsn: 1_003, transaction_id: 0, key: b"auto1".to_vec() })
            .expect("tx0 delete");
        assert_eq!(writer.io_counts_for_test(), (2, 3));
    }
}

#[derive(Debug)]
pub struct WalWriter {
    wal_file_path: PathBuf,
    handle: Mutex<Option<std::fs::File>>,
    #[cfg(test)]
    fail_next_sync: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    open_count: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    sync_count: std::sync::atomic::AtomicU64,
}

impl WalWriter {
    /// Creates a new `WalWriter`.
    /// The WAL file path is derived from the main database file path
    /// by appending ".wal" to its extension (e.g., "data.db" -> "data.db.wal")
    /// or by setting the extension to "wal" if the DB file has no extension.
    pub fn new(db_file_path: &Path) -> Self {
        Self {
            wal_file_path: Self::path_for(db_file_path),
            handle: Mutex::new(None),
            #[cfg(test)]
            fail_next_sync: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            open_count: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            sync_count: std::sync::atomic::AtomicU64::new(0),
        }
    }

    // All physical reads, writes and retirement use the same OS-native path.
    pub(crate) fn path_for(database: &Path) -> PathBuf {
        let mut extension = database.extension().unwrap_or_default().to_owned();
        if database.extension().is_some() {
            extension.push(".");
        }
        extension.push("wal");
        database.with_extension(extension)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.wal_file_path
    }

    /// Close the cached append handle so truncation, checkpoint rotation, or unlink
    /// operates without a stale open descriptor.
    pub(crate) fn close_handle(&self) {
        let mut guard = self.handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
    }

    #[cfg(test)]
    pub(crate) fn io_counts_for_test(&self) -> (u64, u64) {
        (
            self.open_count.load(std::sync::atomic::Ordering::Relaxed),
            self.sync_count.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    pub(crate) fn fail_next_sync_for_test(&self) {
        self.fail_next_sync.store(true, std::sync::atomic::Ordering::Release);
    }

    const fn requires_sync(entry: &WalEntry) -> bool {
        matches!(
            entry,
            WalEntry::TransactionCommit { .. }
                | WalEntry::TransactionRollback { .. }
                | WalEntry::Put { transaction_id: 0, .. }
                | WalEntry::Delete { transaction_id: 0, .. }
        )
    }

    /// Logs a `WalEntry` to the WAL file using a retained append handle.
    ///
    /// Deciding records (transaction 0 autocommit, commit, and rollback) are synced
    /// immediately; data records belonging to a nonzero transaction rely on the
    /// subsequent commit or rollback record's `sync_all`.
    pub fn log_entry(&self, entry: &WalEntry) -> Result<(), OxidbError> {
        let encoded = entry.encode()?;

        let mut guard = self
            .handle
            .lock()
            .map_err(|_| OxidbError::Storage("WAL writer lock poisoned".into()))?;
        if guard.is_none() {
            let file_result =
                OpenOptions::new().create(true).append(true).open(&self.wal_file_path);
            let file = file_result.map_err(OxidbError::Io)?;
            #[cfg(test)]
            self.open_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            *guard = Some(file);
        }

        let Some(file) = guard.as_mut() else {
            return Err(OxidbError::Storage("WAL writer handle missing after open".into()));
        };
        if let Err(err) = file.write_all(&encoded) {
            *guard = None;
            return Err(OxidbError::Io(err));
        }

        #[cfg(test)]
        if self.fail_next_sync.swap(false, std::sync::atomic::Ordering::AcqRel) {
            *guard = None;
            return Err(OxidbError::Io(io::Error::other(
                "synthetic sync failure after complete WAL flush",
            )));
        }

        if Self::requires_sync(entry) {
            if let Err(err) = file.sync_all() {
                *guard = None;
                return Err(OxidbError::Io(err));
            }
            #[cfg(test)]
            self.sync_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        Ok(())
    }
}

impl WalEntry {
    /// The parts of the key and the value in `bytes`, if they can be the unfinished start
    /// of the next record, whose LSN is at least `lsn` and whose transaction ID is at least
    /// `transaction`.
    pub(crate) fn unfinished_fields(
        bytes: &[u8],
        lsn: u64,
        transaction: u64,
    ) -> Option<[&[u8]; 2]> {
        const CHECKSUM_BYTES: usize = 4;
        let number = |at: usize| Some(u64::from_le_bytes(*bytes.get(at..)?.first_chunk()?));
        let count = match *bytes.first()? {
            PUT_OPERATION => 2,
            DELETE_OPERATION => 1,
            TRANSACTION_COMMIT_OPERATION | TRANSACTION_ROLLBACK_OPERATION => 0,
            _ => return None,
        };
        if number(1).is_some_and(|found| found < lsn || found == u64::MAX)
            || number(9).is_some_and(|found| found < transaction)
        {
            return None;
        }
        let mut rest = bytes.get(17..).unwrap_or_default();
        let mut fields = [&[][..]; 2];
        for field in &mut fields[..count] {
            // A length is big-endian, so its first bytes bound it from below.
            let mut length = [0; 8];
            let present = rest.len().min(length.len());
            length[..present].copy_from_slice(&rest[..present]);
            let length = usize::try_from(u64::from_be_bytes(length)).ok()?;
            if length > MAX_FIELD_BYTES {
                return None;
            }
            rest = &rest[present..];
            (*field, rest) = rest.split_at(length.min(rest.len()));
        }
        (rest.len() < CHECKSUM_BYTES).then_some(fields)
    }

    /// Zero-allocation check whether `[operation, rest..]` starts with a valid,
    /// checksum-verified WAL record whose fields fit within `rest`.
    fn is_complete_record_slice(operation: u8, rest: &[u8]) -> bool {
        fn skip_len_prefixed(slice: &[u8], offset: usize) -> Option<usize> {
            let len_end = offset.checked_add(8)?;
            let len_bytes: [u8; 8] = slice.get(offset..len_end)?.try_into().ok()?;
            let field_len = usize::try_from(u64::from_be_bytes(len_bytes)).ok()?;
            if field_len > MAX_FIELD_BYTES {
                return None;
            }
            let body_end = len_end.checked_add(field_len)?;
            (body_end <= slice.len()).then_some(body_end)
        }

        if rest.len() < 16 + 4 {
            return false;
        }
        let body_end = match operation {
            PUT_OPERATION => {
                let Some(after_key) = skip_len_prefixed(rest, 16) else { return false };
                let Some(after_val) = skip_len_prefixed(rest, after_key) else { return false };
                after_val
            }
            DELETE_OPERATION => {
                let Some(after_key) = skip_len_prefixed(rest, 16) else { return false };
                after_key
            }
            TRANSACTION_COMMIT_OPERATION | TRANSACTION_ROLLBACK_OPERATION => 16,
            _ => return false,
        };
        let Some(checksum_end) = body_end.checked_add(4) else {
            return false;
        };
        let Some(checksum_slice) = rest.get(body_end..checksum_end) else {
            return false;
        };
        let Ok(checksum_bytes) = <[u8; 4]>::try_from(checksum_slice) else {
            return false;
        };
        let mut crc = Crc32::new();
        crc.update(&[operation]);
        crc.update(&rest[..body_end]);
        crc.finalize() == u32::from_le_bytes(checksum_bytes)
    }

    /// Whether `bytes`, which do not start with a complete record, still hold one: after
    /// the first byte, or from the start once the operation type is corrected.
    pub(crate) fn holds_complete_record(bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        const OPERATIONS: std::ops::RangeInclusive<u8> =
            PUT_OPERATION..=TRANSACTION_ROLLBACK_OPERATION;
        (1..bytes.len())
            .any(|start| Self::is_complete_record_slice(bytes[start], &bytes[start + 1..]))
            || OPERATIONS
                .into_iter()
                .any(|operation| Self::is_complete_record_slice(operation, &bytes[1..]))
    }
}

/// Hash the bytes actually consumed, preserving the wrapped reader's read_exact
/// behavior. The trailing expected checksum is read directly from the inner reader.
struct ChecksumReader<'a, R> {
    inner: &'a mut R,
    crc: Crc32,
}

impl<R: Read> Read for ChecksumReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        self.crc.update(&buf[..count]);
        Ok(count)
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_exact(buf)?;
        self.crc.update(buf);
        Ok(())
    }
}

impl DataDeserializer<Self> for WalEntry {
    /// Deserializes a single `WalEntry` from a reader.
    ///
    /// This method reads bytes incrementally to parse one WAL entry. The process is:
    /// 1. Read the operation type (1 byte).
    ///    - If EOF occurs here, it's treated as an unexpected end of stream, returning
    ///      `OxidbError::Io` with `ErrorKind::UnexpectedEof`. This indicates a potentially
    ///      truncated WAL file if an entry was expected.
    /// 2. Based on the operation type, read the key and (if applicable) value.
    ///    These are deserialized as length-prefixed `Vec<u8>`.
    ///    - EOF during these reads will also result in `OxidbError::Io`.
    /// 3. Read the 4-byte CRC32 checksum.
    ///    - EOF here results in `OxidbError::Io`.
    /// 4. Finalize the running CRC of the serialized entry, excluding the checksum trailer.
    /// 5. Compare the computed checksum with the checksum read from the stream.
    ///    - A mismatch results in `OxidbError::Deserialization`.
    ///
    /// Returns:
    /// - `Ok(WalEntry)` if deserialization is successful.
    /// - `Err(OxidbError::Io)` for any I/O issues, including unexpected EOF.
    /// - `Err(OxidbError::Deserialization)` for checksum mismatches or unknown operation types.
    fn deserialize<R: Read>(reader: &mut R) -> Result<Self, OxidbError> {
        Self::deserialize_bounded(reader, MAX_FIELD_BYTES)
    }
}

impl WalEntry {
    /// Shared physical parser; bounded readers may choose a smaller payload
    /// allocation limit without changing the wire format or CRC calculation.
    pub(crate) fn deserialize_bounded<R: Read>(
        reader: &mut R,
        max_field_bytes: usize,
    ) -> Result<Self, OxidbError> {
        use crate::core::common::serialization::deserialize_bounded_bytes;
        let mut reader = ChecksumReader { inner: reader, crc: Crc32::new() };
        let mut operation_type_buffer = [0u8; 1];
        match reader.read_exact(&mut operation_type_buffer) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                // Return the original EOF error so callers can handle it appropriately
                return Err(OxidbError::Io(e));
            }
            Err(e) => return Err(OxidbError::Io(e)),
        }
        let operation_type = operation_type_buffer[0];

        let entry = match operation_type {
            PUT_OPERATION => {
                let mut lsn_bytes = [0u8; 8];
                reader.read_exact(&mut lsn_bytes).map_err(|e| map_eof_error(e, "LSN for PUT"))?;
                let lsn = u64::from_le_bytes(lsn_bytes);

                let mut tx_id_bytes = [0u8; 8];
                reader
                    .read_exact(&mut tx_id_bytes)
                    .map_err(|e| map_eof_error(e, "transaction ID for PUT"))?;
                let transaction_id = u64::from_le_bytes(tx_id_bytes);

                let key = deserialize_bounded_bytes(&mut reader, max_field_bytes)
                    .map_err(|e| map_deserialization_eof(e, "key for PUT operation"))?;

                let value = deserialize_bounded_bytes(&mut reader, max_field_bytes)
                    .map_err(|e| map_deserialization_eof(e, "value for PUT operation"))?;

                Self::Put { lsn, transaction_id, key, value }
            }
            DELETE_OPERATION => {
                let mut lsn_bytes = [0u8; 8];
                reader
                    .read_exact(&mut lsn_bytes)
                    .map_err(|e| map_eof_error(e, "LSN for DELETE"))?;
                let lsn = u64::from_le_bytes(lsn_bytes);

                let mut tx_id_bytes = [0u8; 8];
                reader
                    .read_exact(&mut tx_id_bytes)
                    .map_err(|e| map_eof_error(e, "transaction ID for DELETE"))?;
                let transaction_id = u64::from_le_bytes(tx_id_bytes);

                let key = deserialize_bounded_bytes(&mut reader, max_field_bytes)
                    .map_err(|e| map_deserialization_eof(e, "key for DELETE operation"))?;

                Self::Delete { lsn, transaction_id, key }
            }
            TRANSACTION_COMMIT_OPERATION => {
                let mut lsn_bytes = [0u8; 8];
                reader
                    .read_exact(&mut lsn_bytes)
                    .map_err(|e| map_eof_error(e, "LSN for COMMIT"))?;
                let lsn = u64::from_le_bytes(lsn_bytes);

                let mut tx_id_bytes = [0u8; 8];
                reader
                    .read_exact(&mut tx_id_bytes)
                    .map_err(|e| map_eof_error(e, "transaction ID for COMMIT"))?;
                let transaction_id = u64::from_le_bytes(tx_id_bytes);
                Self::TransactionCommit { lsn, transaction_id }
            }
            TRANSACTION_ROLLBACK_OPERATION => {
                let mut lsn_bytes = [0u8; 8];
                reader
                    .read_exact(&mut lsn_bytes)
                    .map_err(|e| map_eof_error(e, "LSN for ROLLBACK"))?;
                let lsn = u64::from_le_bytes(lsn_bytes);

                let mut tx_id_bytes = [0u8; 8];
                reader
                    .read_exact(&mut tx_id_bytes)
                    .map_err(|e| map_eof_error(e, "transaction ID for ROLLBACK"))?;
                let transaction_id = u64::from_le_bytes(tx_id_bytes);
                Self::TransactionRollback { lsn, transaction_id }
            }
            0x00 => {
                // Specifically check for 0x00
                return Err(OxidbError::Deserialization(
                    "Read a zero byte where WAL operation type was expected. Possible file corruption or premature EOF.".to_string()
                ));
            }
            _ => {
                return Err(OxidbError::Deserialization(format!(
                    "Unknown WAL operation type: {operation_type}"
                )));
            }
        };

        let mut checksum_bytes = [0u8; 4];
        reader.inner.read_exact(&mut checksum_bytes).map_err(|e| map_eof_error(e, "checksum"))?;
        let expected_checksum = u32::from_le_bytes(checksum_bytes);

        let calculated_checksum = reader.crc.finalize();

        if expected_checksum != calculated_checksum {
            return Err(OxidbError::Deserialization("WAL entry checksum mismatch".to_string()));
            // Changed
        }

        Ok(entry)
    }
}

/// Helper function to map EOF errors encountered during WAL deserialization
/// to a more context-specific error message.
const fn map_eof_error(e: std::io::Error, _context: &str) -> OxidbError {
    // Always return the original IO error to maintain consistent error handling
    OxidbError::Io(e)
}

/// Helper function to specifically handle EOF errors that might occur during
/// the deserialization of length-prefixed data (like keys or values) within a WAL entry.
/// It distinguishes general I/O errors from those indicating a truncated entry part.
const fn map_deserialization_eof(e: OxidbError, _context: &str) -> OxidbError {
    // Always return the original error to maintain consistent error handling
    e
}
