// Original imports from simple_file.rs that might be needed by test helpers or types:
use std::collections::{HashMap, HashSet};
use std::fs::{read, remove_file, write, File, File as StdFile, OpenOptions}; // Removed rename for now as it's not used after test changes
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use tempfile::tempdir; // Added import for tempdir

// Specific imports for types used in tests, from their canonical paths
use crate::core::common::traits::{DataDeserializer, DataSerializer};
use crate::core::common::types::TransactionId;
use crate::core::common::OxidbError;
use crate::core::storage::engine::traits::{GcHorizon, KeyValueStore, RowEvent};
use crate::core::storage::engine::wal::{WalEntry, WalWriter};
use crate::core::transaction::Transaction;
use tempfile::{Builder, NamedTempFile};

// Import the struct being tested
use crate::core::storage::engine::implementations::file_storage::SimpleFileKvStore;

// Helper to create a main DB file with specific key-value data
fn create_db_file_with_kv_data(path: &Path, data: &[(Vec<u8>, Vec<u8>)]) -> Result<(), OxidbError> {
    // Changed
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(OxidbError::Io)?;
    let mut writer = BufWriter::new(file);
    for (key, value) in data {
        <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(key, &mut writer)?;
        <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(value, &mut writer)?;
    }
    writer.flush().map_err(OxidbError::Io)?;
    writer.get_ref().sync_all().map_err(OxidbError::Io)?;
    Ok(())
}

// Helper function to derive WAL path from DB path
fn derive_wal_path(db_path: &Path) -> PathBuf {
    let mut wal_path = db_path.to_path_buf();
    let original_extension = wal_path.extension().map(|s| s.to_os_string());
    if let Some(ext) = original_extension {
        let mut new_ext = ext;
        new_ext.push(".wal");
        wal_path.set_extension(new_ext);
    } else {
        wal_path.set_extension("wal");
    }
    wal_path
}

// Helper to read all entries from a WAL file
fn read_all_wal_entries(wal_path: &Path) -> Result<Vec<WalEntry>, OxidbError> {
    // Changed
    let file = StdFile::open(wal_path).map_err(OxidbError::Io)?;
    let mut reader = BufReader::new(file);
    let mut entries = Vec::new();
    loop {
        match <WalEntry as DataDeserializer<WalEntry>>::deserialize(&mut reader) {
            Ok(entry) => entries.push(entry),
            Err(OxidbError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                // Changed
                break;
            }
            Err(e) => {
                // e is OxidbError
                return Err(e);
            }
        }
    }
    Ok(entries)
}

#[test]
fn test_new_store_empty_and_reload() {
    let temp_file = NamedTempFile::new().unwrap();
    let path = temp_file.path();
    {
        let store = SimpleFileKvStore::new(path).unwrap();
        assert!(store.get_cache_for_test().is_empty());
    }
    let reloaded_store = SimpleFileKvStore::new(path).unwrap();
    assert!(reloaded_store.get_cache_for_test().is_empty());
}

#[test]
fn test_load_from_empty_file() {
    let temp_file = NamedTempFile::new().unwrap();
    File::create(temp_file.path()).unwrap();
    let store = SimpleFileKvStore::new(temp_file.path()).unwrap();
    assert!(store.get_cache_for_test().is_empty());
}

#[test]
fn test_put_and_get() {
    let temp_file = NamedTempFile::new().unwrap();
    let mut store = SimpleFileKvStore::new(temp_file.path()).unwrap();
    let dummy_transaction = Transaction::new(TransactionId(0));
    let _snapshot_id = 0;
    let _committed_ids: HashSet<u64> = HashSet::new();
    let key1 = b"key1".to_vec();
    let value1 = b"value1".to_vec();
    let dummy_lsn = 0; // Dummy LSN for tests
    store.put(key1.clone(), value1.clone(), &dummy_transaction, dummy_lsn).unwrap();
    // assert_eq!(store.get(&key1, _snapshot_id, &_committed_ids).unwrap(), Some(value1.clone()));

    let key2 = b"key2".to_vec();
    let value2 = b"value2_long".to_vec();
    store.put(key2.clone(), value2.clone(), &dummy_transaction, dummy_lsn).unwrap();
    // assert_eq!(store.get(&key2, _snapshot_id, &_committed_ids).unwrap(), Some(value2.clone()));
    // assert_eq!(store.get(&key1, _snapshot_id, &_committed_ids).unwrap(), Some(value1.clone()));
}

#[test]
fn test_put_update() {
    let temp_file = NamedTempFile::new().unwrap();
    let mut store = SimpleFileKvStore::new(temp_file.path()).unwrap();
    let dummy_transaction = Transaction::new(TransactionId(0));
    let _snapshot_id = 0;
    let _committed_ids: HashSet<u64> = HashSet::new();
    let key1 = b"key1".to_vec();
    let value1 = b"value1".to_vec();
    let value1_updated = b"value1_updated".to_vec();
    let dummy_lsn = 0;

    store.put(key1.clone(), value1.clone(), &dummy_transaction, dummy_lsn).unwrap();
    // assert_eq!(store.get(&key1, _snapshot_id, &_committed_ids).unwrap(), Some(value1.clone()));

    store.put(key1.clone(), value1_updated.clone(), &dummy_transaction, dummy_lsn).unwrap();
    // assert_eq!(store.get(&key1, _snapshot_id, &_committed_ids).unwrap(), Some(value1_updated.clone()));
}

#[test]
fn test_get_non_existent() {
    let temp_file = NamedTempFile::new().unwrap();
    let store = SimpleFileKvStore::new(temp_file.path()).unwrap();
    let snapshot_id = 0;
    let committed_ids: HashSet<u64> = HashSet::new();
    assert_eq!(
        store.get(&b"non_existent_key".to_vec(), snapshot_id, &committed_ids).unwrap(),
        None
    );
}

#[test]
fn test_delete() {
    let temp_file = NamedTempFile::new().unwrap();
    let mut store = SimpleFileKvStore::new(temp_file.path()).unwrap();
    let dummy_transaction = Transaction::new(TransactionId(0));
    let snapshot_id = 0;
    let committed_ids: HashSet<u64> = HashSet::new();

    let key1 = b"key1".to_vec();
    let value1 = b"value1".to_vec();
    let dummy_lsn = 0;
    store.put(key1.clone(), value1.clone(), &dummy_transaction, dummy_lsn).unwrap();
    let mut delete_committed_ids = HashSet::new();
    delete_committed_ids.insert(0); // tx0 is deleting and is committed
    assert!(store.delete(&key1, &dummy_transaction, dummy_lsn, &delete_committed_ids).unwrap());
    assert_eq!(store.get(&key1, snapshot_id, &committed_ids).unwrap(), None);
    assert!(!store.contains_key(&key1, snapshot_id, &committed_ids).unwrap());
}

#[test]
fn test_delete_non_existent() {
    let temp_file = NamedTempFile::new().unwrap();
    let mut store = SimpleFileKvStore::new(temp_file.path()).unwrap();
    let dummy_transaction = Transaction::new(TransactionId(0));
    let dummy_lsn = 0;
    let mut delete_committed_ids = HashSet::new();
    delete_committed_ids.insert(0); // tx0 is deleting and is committed
    assert!(!store
        .delete(&b"non_existent_key".to_vec(), &dummy_transaction, dummy_lsn, &delete_committed_ids)
        .unwrap());
}

#[test]
fn test_contains_key() {
    let temp_file = NamedTempFile::new().unwrap();
    let mut store = SimpleFileKvStore::new(temp_file.path()).unwrap();
    let dummy_transaction = Transaction::new(TransactionId(0));
    let snapshot_id = 0;
    let committed_ids: HashSet<u64> = [TransactionId(0).0].iter().cloned().collect();

    let key1 = b"key1".to_vec();
    let dummy_lsn = 0;
    store.put(key1.clone(), b"value1".to_vec(), &dummy_transaction, dummy_lsn).unwrap();

    assert!(!store
        .contains_key(&b"non_existent_key".to_vec(), snapshot_id, &committed_ids)
        .unwrap());
}

#[test]
fn test_persistence() {
    let temp_file = NamedTempFile::new().unwrap();
    let path = temp_file.path().to_path_buf();
    let dummy_transaction = Transaction::new(TransactionId(0));

    let key1 = b"persist_key".to_vec();
    let value1 = b"persist_value".to_vec();
    let dummy_lsn = 0;
    {
        let mut store = SimpleFileKvStore::new(&path).unwrap();
        store.put(key1.clone(), value1.clone(), &dummy_transaction, dummy_lsn).unwrap();
    }
    let reloaded_store = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(reloaded_store.get_cache_for_test().len(), 1);
}

#[test]
fn test_save_to_disk_atomic_success() {
    let db_file = NamedTempFile::new().unwrap();
    let db_path = db_file.path().to_path_buf();
    let temp_db_path = db_path.with_extension("tmp");

    let mut store = SimpleFileKvStore::new(&db_path).unwrap();
    let dummy_transaction = Transaction::new(TransactionId(0));

    let key1 = b"key1".to_vec();
    let value1 = b"value1".to_vec();
    let dummy_lsn = 0;
    store.put(key1.clone(), value1.clone(), &dummy_transaction, dummy_lsn).unwrap();
    store.persist().unwrap();

    let reloaded_store = SimpleFileKvStore::new(&db_path).unwrap();
    assert_eq!(reloaded_store.get_cache_for_test().len(), 1);
    assert!(!temp_db_path.exists(), "Temporary file should not exist after successful save.");
}

#[test]
fn test_load_from_disk_prefers_valid_temp_file() {
    let main_db_file = NamedTempFile::new().unwrap();
    let main_db_path = main_db_file.path().to_path_buf();
    let temp_db_path = main_db_path.with_extension("tmp");

    let initial_data = vec![(b"key1".to_vec(), b"value_initial".to_vec())];
    create_db_file_with_kv_data(&main_db_path, &initial_data).unwrap();

    let temp_data =
        vec![(b"key1".to_vec(), b"value_new".to_vec()), (b"key2".to_vec(), b"value2".to_vec())];
    create_db_file_with_kv_data(&temp_db_path, &temp_data).unwrap();

    let store = SimpleFileKvStore::new(&main_db_path).unwrap();
    assert_eq!(store.get_cache_for_test().len(), 2, "Cache should contain 2 items from temp file");

    let main_file_content_check_store = SimpleFileKvStore::new(&main_db_path).unwrap();
    assert_eq!(main_file_content_check_store.get_cache_for_test().len(), 2);

    assert!(!temp_db_path.exists(), "Temporary file should be removed after successful recovery.");
}

#[test]
fn test_load_from_disk_handles_corrupted_temp_file_and_uses_main_file() {
    let main_db_file = NamedTempFile::new().unwrap();
    let main_db_path = main_db_file.path().to_path_buf();
    let temp_db_path = main_db_path.with_extension("tmp");

    let main_data = vec![(b"key_main".to_vec(), b"value_main".to_vec())];
    create_db_file_with_kv_data(&main_db_path, &main_data).unwrap();
    write(&temp_db_path, b"this is corrupted data").unwrap();

    let store = SimpleFileKvStore::new(&main_db_path).unwrap();
    assert_eq!(store.get_cache_for_test().len(), 1, "Cache should contain 1 item from main file");
    assert!(!temp_db_path.exists(), "Corrupted temporary file should be deleted.");

    let file_content = read(&main_db_path).unwrap();
    let mut expected_content = Vec::new();
    let mut writer = BufWriter::new(&mut expected_content);
    for (k, v) in &main_data {
        <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(k, &mut writer).unwrap();
        <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(v, &mut writer).unwrap();
    }
    writer.flush().unwrap();
    drop(writer);
    assert_eq!(file_content, expected_content, "Main file content should not have changed.");
}

#[test]
fn test_load_from_disk_handles_temp_file_and_no_main_file() {
    let main_db_file_handle = Builder::new().prefix("test_main_db").tempfile().unwrap();
    let main_db_path = main_db_file_handle.path().to_path_buf();
    let temp_db_path = main_db_path.with_extension("tmp");

    main_db_file_handle.close().unwrap();
    if main_db_path.exists() {
        remove_file(&main_db_path).unwrap();
    }
    assert!(!main_db_path.exists());

    let temp_data = vec![(b"key_temp".to_vec(), b"value_temp".to_vec())];
    create_db_file_with_kv_data(&temp_db_path, &temp_data).unwrap();
    assert!(temp_db_path.exists());

    let store = SimpleFileKvStore::new(&main_db_path).unwrap();
    assert_eq!(store.get_cache_for_test().len(), 1, "Cache should contain 1 item from temp file");
    assert!(main_db_path.exists(), "Main DB file should have been created from temp file.");
    assert!(!temp_db_path.exists(), "Temporary file should be deleted after successful recovery.");

    let _reloaded_store = SimpleFileKvStore::new(&main_db_path).unwrap();
}

#[test]
fn test_load_from_disk_handles_corrupted_temp_file_and_no_main_file() {
    let main_db_file_handle = Builder::new().prefix("test_main_db_corrupt_tmp").tempfile().unwrap();
    let main_db_path = main_db_file_handle.path().to_path_buf();
    let temp_db_path = main_db_path.with_extension("tmp");

    main_db_file_handle.close().unwrap();
    if main_db_path.exists() {
        remove_file(&main_db_path).unwrap();
    }
    assert!(!main_db_path.exists());

    write(&temp_db_path, b"corrupted data").unwrap();
    assert!(temp_db_path.exists());

    let store = SimpleFileKvStore::new(&main_db_path).unwrap();
    assert!(store.get_cache_for_test().is_empty(), "Cache should be empty");
    assert!(!temp_db_path.exists(), "Corrupted temporary file should be deleted.");
    assert!(!main_db_path.exists(), "Main DB file should still not exist.");
}

#[test]
fn test_state_after_simulated_failed_save_preserves_original() {
    let db_file = NamedTempFile::new().unwrap();
    let db_path = db_file.path().to_path_buf();
    let temp_db_path = db_path.with_extension("tmp");

    let key_orig = b"key_orig".to_vec();
    let value_orig = b"value_orig".to_vec();
    let dummy_lsn = 0;
    {
        let mut store = SimpleFileKvStore::new(&db_path).unwrap();
        let dummy_transaction = Transaction::new(TransactionId(0));
        store.put(key_orig.clone(), value_orig.clone(), &dummy_transaction, dummy_lsn).unwrap();
    }

    write(&temp_db_path, b"some other data, simulating a crashed previous save attempt").unwrap();

    let key_new = b"key_new".to_vec();
    let value_new = b"value_new".to_vec();
    {
        let mut store = SimpleFileKvStore::new(&db_path).unwrap();
        let dummy_transaction = Transaction::new(TransactionId(0));
        store.put(key_new.clone(), value_new.clone(), &dummy_transaction, dummy_lsn).unwrap();
    }

    let store = SimpleFileKvStore::new(&db_path).unwrap();
    assert_eq!(store.get_cache_for_test().len(), 2);
    assert!(!temp_db_path.exists(), "Temp file should not exist after a successful save.");
}

#[test]
fn test_load_from_malformed_file_key_eof() {
    let temp_file = NamedTempFile::new().unwrap();
    let path = temp_file.path();
    let key_len_bytes = (5u64).to_be_bytes();
    let mut file_content = key_len_bytes.to_vec();
    file_content.extend_from_slice(b"abc");
    std::fs::write(path, file_content).unwrap();

    let result = SimpleFileKvStore::new(path);
    assert!(result.is_err());
    match result.unwrap_err() {
        OxidbError::Storage(msg) => {
            assert!(msg.contains("Failed to deserialize key"));
            assert!(
                msg.contains("failed to fill whole buffer")
                    || msg.contains("Io(Error { kind: UnexpectedEof")
            );
        }
        e => panic!("Unexpected error type for malformed key (EOF): {:?}", e),
    }
}

#[test]
fn test_load_from_malformed_file_value_eof() {
    let temp_file = NamedTempFile::new().unwrap();
    let path = temp_file.path();

    let mut file_content = Vec::new();
    let key = b"mykey".to_vec();
    <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(&key, &mut file_content).unwrap();
    let value_len_bytes = (10u64).to_be_bytes();
    file_content.extend_from_slice(&value_len_bytes);
    file_content.extend_from_slice(b"short");
    std::fs::write(path, file_content).unwrap();

    let result = SimpleFileKvStore::new(path);
    assert!(result.is_err());
    match result.unwrap_err() {
        OxidbError::Storage(msg) => {
            assert!(msg.contains("Failed to deserialize value for key"));
            assert!(
                msg.contains("failed to fill whole buffer")
                    || msg.contains("Io(Error { kind: UnexpectedEof")
            );
        }
        e => panic!("Unexpected error type for malformed value (EOF): {:?}", e),
    }
}

#[test]
fn test_put_writes_to_wal_and_cache() {
    let db_file = NamedTempFile::new().unwrap();
    let db_path = db_file.path();
    let wal_path = derive_wal_path(db_path);
    let dummy_transaction = Transaction::new(TransactionId(0));
    let dummy_lsn = 0;

    let mut store = SimpleFileKvStore::new(db_path).unwrap();
    let key = b"wal_key1".to_vec();
    let value = b"wal_value1".to_vec();
    store.put(key.clone(), value.clone(), &dummy_transaction, dummy_lsn).unwrap();

    assert_eq!(
        store
            .get_cache_entry_for_test(&key)
            .and_then(|v| v.last().and_then(|vv| vv.value().cloned())),
        Some(value.clone())
    );
    assert!(wal_path.exists());

    let entries = read_all_wal_entries(&wal_path).unwrap();
    assert_eq!(entries.len(), 1);
    match &entries[0] {
        WalEntry::Put { lsn, transaction_id, key: k, value: v } => {
            // Added lsn
            assert_eq!(*lsn, dummy_lsn); // Check LSN
            assert_eq!(*transaction_id, 0);
            assert_eq!(k, &key);
            assert_eq!(v, &value);
        }
        _ => panic!("Expected Put entry"),
    }
}

#[test]
fn test_delete_writes_to_wal_and_cache() {
    let db_file = NamedTempFile::new().unwrap();
    let db_path = db_file.path();
    let wal_path = derive_wal_path(db_path);
    let tx_put = Transaction::new(TransactionId(0));
    let tx_delete = Transaction::new(TransactionId(1));
    let dummy_lsn_put = 0;
    let dummy_lsn_delete = 1;

    let mut store = SimpleFileKvStore::new(db_path).unwrap();
    let key = b"wal_del_key".to_vec();
    let value = b"wal_del_value".to_vec();

    store.put(key.clone(), value.clone(), &tx_put, dummy_lsn_put).unwrap();
    let mut delete_committed_ids = HashSet::new();
    delete_committed_ids.insert(tx_put.id.0); // tx_put (0) is committed
    delete_committed_ids.insert(tx_delete.id.0); // tx_delete (1) is the one deleting and considered committed for this op
    store.delete(&key, &tx_delete, dummy_lsn_delete, &delete_committed_ids).unwrap();

    let versions = store.get_cache_entry_for_test(&key).unwrap();
    assert_eq!(
        versions,
        &[RowEvent::put(tx_put.id.0, value.clone()), RowEvent::delete(tx_delete.id.0)]
    );

    assert!(wal_path.exists());

    let entries = read_all_wal_entries(&wal_path).unwrap();
    assert_eq!(entries.len(), 2);
    match &entries[0] {
        WalEntry::Put { lsn, transaction_id, key: k, value: v } => {
            // Added lsn
            assert_eq!(*lsn, dummy_lsn_put);
            assert_eq!(*transaction_id, tx_put.id.0); // Compare with u64
            assert_eq!(k, &key);
            assert_eq!(v, &value);
        }
        _ => panic!("Expected Put entry as first entry"),
    }
    match &entries[1] {
        WalEntry::Delete { lsn, transaction_id, key: k } => {
            // Added lsn
            assert_eq!(*lsn, dummy_lsn_delete);
            assert_eq!(*transaction_id, tx_delete.id.0); // Compare with u64
            assert_eq!(k, &key);
        }
        _ => panic!("Expected Delete entry as second entry"),
    }
}

#[test]
fn test_load_from_disk_no_wal() {
    let db_file = NamedTempFile::new().unwrap();
    let db_path = db_file.path();
    let wal_path = derive_wal_path(db_path);

    let key = b"main_data_key".to_vec();
    let value = b"main_data_value".to_vec();
    let dummy_transaction = Transaction::new(TransactionId(0));
    let dummy_lsn = 0;

    {
        let mut store = SimpleFileKvStore::new(db_path).unwrap();
        store.put(key.clone(), value.clone(), &dummy_transaction, dummy_lsn).unwrap();
        store.persist().unwrap();
    }

    assert!(!wal_path.exists(), "WAL file should not exist after save_to_disk");

    let store = SimpleFileKvStore::new(db_path).unwrap();
    assert_eq!(
        store
            .get_cache_entry_for_test(&key)
            .and_then(|v| v.last().and_then(|vv| vv.value().cloned())),
        Some(value)
    );
}

#[test]
fn test_load_from_disk_with_wal_replay() {
    let db_file = NamedTempFile::new().unwrap();
    let db_path = db_file.path();
    let wal_path = derive_wal_path(db_path);

    let key0 = b"key0".to_vec();
    let val0_main = b"val0_main".to_vec();
    create_db_file_with_kv_data(db_path, &[(key0.clone(), val0_main.clone())]).unwrap();

    let wal_writer = WalWriter::new(db_path);
    let mut lsn_counter: u64 = 0;

    let mut next_lsn = || {
        let current = lsn_counter;
        lsn_counter += 1;
        current
    };

    wal_writer
        .log_entry(&WalEntry::Put {
            lsn: next_lsn(),
            transaction_id: 1,
            key: b"key1".to_vec(),
            value: b"val1".to_vec(),
        })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::Delete { lsn: next_lsn(), transaction_id: 1, key: key0.clone() })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::TransactionCommit { lsn: next_lsn(), transaction_id: 1 })
        .unwrap();

    wal_writer
        .log_entry(&WalEntry::Put {
            lsn: next_lsn(),
            transaction_id: 2,
            key: b"key2".to_vec(),
            value: b"val2".to_vec(),
        })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::TransactionRollback { lsn: next_lsn(), transaction_id: 2 })
        .unwrap();

    wal_writer
        .log_entry(&WalEntry::Put {
            lsn: next_lsn(),
            transaction_id: 3,
            key: b"key3".to_vec(),
            value: b"val3".to_vec(),
        })
        .unwrap();

    wal_writer
        .log_entry(&WalEntry::Put {
            lsn: next_lsn(),
            transaction_id: 4,
            key: b"key4".to_vec(),
            value: b"val4".to_vec(),
        })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::TransactionCommit { lsn: next_lsn(), transaction_id: 4 })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::TransactionRollback { lsn: next_lsn(), transaction_id: 4 })
        .unwrap();

    wal_writer
        .log_entry(&WalEntry::Put {
            lsn: next_lsn(),
            transaction_id: 5,
            key: b"key5".to_vec(),
            value: b"val5".to_vec(),
        })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::TransactionRollback { lsn: next_lsn(), transaction_id: 5 })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::TransactionCommit { lsn: next_lsn(), transaction_id: 5 })
        .unwrap();
    drop(wal_writer);

    let store = SimpleFileKvStore::new(db_path).unwrap();

    let cache_key0_versions = store.get_cache_entry_for_test(&key0).unwrap();
    // The checkpoint value and visible delete remain ordered row events.
    assert_eq!(cache_key0_versions, &[RowEvent::put(0, val0_main), RowEvent::delete(1)]);

    let cache_key1_versions = store.get_cache_entry_for_test(&b"key1".to_vec()).unwrap();
    assert_eq!(cache_key1_versions.len(), 1);
    assert_eq!(cache_key1_versions[0], RowEvent::put(1, b"val1".to_vec()));

    assert!(store.get_cache_entry_for_test(&b"key2".to_vec()).is_none());
    assert!(store.get_cache_entry_for_test(&b"key3".to_vec()).is_none());
    assert!(store.get_cache_entry_for_test(&b"key4".to_vec()).is_none());
    assert!(store.get_cache_entry_for_test(&b"key5".to_vec()).is_none());

    assert!(wal_path.exists(), "WAL file should still exist after load_from_disk");
}

#[test]
fn test_wal_recovery_after_simulated_crash() {
    let db_file = NamedTempFile::new().unwrap();
    let db_path = db_file.path();
    let wal_path = derive_wal_path(db_path);

    let key_a = b"keyA_crash".to_vec();
    let val_a = b"valA_crash".to_vec();
    let key_b = b"keyB_crash".to_vec();
    let val_b = b"valB_crash".to_vec();
    let dummy_lsn = 0;

    {
        let mut store = SimpleFileKvStore::new(db_path).unwrap();
        store
            .put(key_a.clone(), val_a.clone(), &Transaction::new(TransactionId(100)), dummy_lsn)
            .unwrap();
        store
            .put(key_b.clone(), val_b.clone(), &Transaction::new(TransactionId(100)), dummy_lsn)
            .unwrap();
        std::mem::forget(store);
    }
    assert!(wal_path.exists());

    let store_after_crash = SimpleFileKvStore::new(db_path).unwrap();
    assert!(store_after_crash.get_cache_entry_for_test(&key_a).is_none());
    assert!(store_after_crash.get_cache_entry_for_test(&key_b).is_none());
}

#[test]
fn test_wal_recovery_commit_then_rollback_same_tx() {
    let db_file = NamedTempFile::new().unwrap();
    let db_path = db_file.path();
    let wal_writer = WalWriter::new(db_path);
    let mut lsn_counter: u64 = 0;
    let mut next_lsn = || {
        let current = lsn_counter;
        lsn_counter += 1;
        current
    };

    wal_writer
        .log_entry(&WalEntry::Put {
            lsn: next_lsn(),
            transaction_id: 1,
            key: b"key_cr".to_vec(),
            value: b"val_cr".to_vec(),
        })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::TransactionCommit { lsn: next_lsn(), transaction_id: 1 })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::TransactionRollback { lsn: next_lsn(), transaction_id: 1 })
        .unwrap();
    drop(wal_writer);

    let store = SimpleFileKvStore::new(db_path).unwrap();
    assert!(store.get_cache_entry_for_test(&b"key_cr".to_vec()).is_none());
}

#[test]
fn test_wal_recovery_multiple_interleaved_transactions() {
    let db_file = NamedTempFile::new().unwrap();
    let db_path = db_file.path();
    let wal_writer = WalWriter::new(db_path);
    let mut lsn_counter: u64 = 0;
    let mut next_lsn = || {
        let current = lsn_counter;
        lsn_counter += 1;
        current
    };

    wal_writer
        .log_entry(&WalEntry::Put {
            lsn: next_lsn(),
            transaction_id: 10,
            key: b"key10_1".to_vec(),
            value: b"val10_1".to_vec(),
        })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::Put {
            lsn: next_lsn(),
            transaction_id: 20,
            key: b"key20_1".to_vec(),
            value: b"val20_1".to_vec(),
        })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::Put {
            lsn: next_lsn(),
            transaction_id: 10,
            key: b"key10_2".to_vec(),
            value: b"val10_2".to_vec(),
        })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::TransactionCommit { lsn: next_lsn(), transaction_id: 10 })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::Put {
            lsn: next_lsn(),
            transaction_id: 30,
            key: b"key30_1".to_vec(),
            value: b"val30_1".to_vec(),
        })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::TransactionRollback { lsn: next_lsn(), transaction_id: 30 })
        .unwrap();
    wal_writer
        .log_entry(&WalEntry::Delete {
            lsn: next_lsn(),
            transaction_id: 20,
            key: b"some_other_key".to_vec(),
        })
        .unwrap();
    drop(wal_writer);

    let store = SimpleFileKvStore::new(db_path).unwrap();

    let get_latest_value =
        |cache: &HashMap<Vec<u8>, Vec<RowEvent<Vec<u8>>>>, key: &Vec<u8>| -> Option<Vec<u8>> {
            cache.get(key).and_then(|versions| versions.last().and_then(|v| v.value().cloned()))
        };
    assert_eq!(
        get_latest_value(store.get_cache_for_test(), &b"key10_1".to_vec()),
        Some(b"val10_1".to_vec())
    );
    assert_eq!(
        get_latest_value(store.get_cache_for_test(), &b"key10_2".to_vec()),
        Some(b"val10_2".to_vec())
    );
    assert_eq!(get_latest_value(store.get_cache_for_test(), &b"key20_1".to_vec()), None);
    assert_eq!(get_latest_value(store.get_cache_for_test(), &b"some_other_key".to_vec()), None);
    assert_eq!(get_latest_value(store.get_cache_for_test(), &b"key30_1".to_vec()), None);
}

#[test]
fn wal_replay_keeps_later_autocommit_put_and_delete_in_append_order() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("append.db");
    let writer = WalWriter::new(&path);
    let keep = b"keep".to_vec();
    let deleted = b"deleted".to_vec();

    // Physical order, not the transaction IDs or legacy LSNs, determines which update is newest.
    for (lsn, tx, key, value) in [
        (10, 0, &keep, b"seed".as_slice()),
        (11, 1, &keep, b"explicit".as_slice()),
        (11, 1, &deleted, b"explicit".as_slice()),
    ] {
        writer
            .log_entry(&WalEntry::Put {
                lsn,
                transaction_id: tx,
                key: key.clone(),
                value: value.to_vec(),
            })
            .unwrap();
    }
    writer.log_entry(&WalEntry::TransactionCommit { lsn: 12, transaction_id: 1 }).unwrap();
    writer
        .log_entry(&WalEntry::Put {
            lsn: 0,
            transaction_id: 0,
            key: keep.clone(),
            value: b"later-auto".to_vec(),
        })
        .unwrap();
    writer
        .log_entry(&WalEntry::Delete { lsn: 0, transaction_id: 0, key: deleted.clone() })
        .unwrap();

    let store = SimpleFileKvStore::new(&path).unwrap();
    let committed = HashSet::from([1]);
    assert_eq!(store.get(&keep, 0, &committed).unwrap(), Some(b"later-auto".to_vec()));
    assert_eq!(store.get(&deleted, 0, &committed).unwrap(), None);
}

#[test]
fn wal_replay_does_not_accept_a_truncated_commit_decision() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("partial.db");
    let writer = WalWriter::new(&path);
    let key = b"existing".to_vec();
    for (lsn, tx, value) in [(10, 0, b"safe".as_slice()), (11, 1, b"not-committed".as_slice())] {
        writer
            .log_entry(&WalEntry::Put {
                lsn,
                transaction_id: tx,
                key: key.clone(),
                value: value.to_vec(),
            })
            .unwrap();
    }

    let mut commit = Vec::new();
    WalEntry::serialize(&WalEntry::TransactionCommit { lsn: 12, transaction_id: 1 }, &mut commit)
        .unwrap();
    let mut file = OpenOptions::new().append(true).open(derive_wal_path(&path)).unwrap();
    file.write_all(&commit[..commit.len() - 1]).unwrap();
    drop(file);

    let store = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(store.get(&key, 0, &HashSet::from([1])).unwrap(), Some(b"safe".to_vec()));
}

#[test]
fn test_wal_truncation_after_save_to_disk() {
    let db_file = NamedTempFile::new().unwrap();
    let db_path = db_file.path();
    let wal_path = derive_wal_path(db_path);
    let dummy_transaction = Transaction::new(TransactionId(0));
    let dummy_lsn = 0;

    {
        let mut store = SimpleFileKvStore::new(db_path).unwrap();
        store
            .put(b"trunc_key".to_vec(), b"trunc_val".to_vec(), &dummy_transaction, dummy_lsn)
            .unwrap();
        assert!(wal_path.exists());
        store.persist().unwrap();
    }

    // The WAL file should be truncated (or removed) by the persist operation.
    let _store = SimpleFileKvStore::new(db_path).unwrap(); // Re-open to ensure no WAL replay errors from a leftover WAL
    assert!(!wal_path.exists(), "WAL file should NOT exist after persist and re-opening store.");

    // Verify data is still present by opening again
    let store_after_persist = SimpleFileKvStore::new(db_path).unwrap();
    assert_eq!(
        store_after_persist
            .get_cache_entry_for_test(&b"trunc_key".to_vec())
            .and_then(|v| v.last().and_then(|vv| vv.value().cloned())),
        Some(b"trunc_val".to_vec())
    );
}

#[test]
fn test_wal_replay_stops_on_corruption() {
    let db_file = NamedTempFile::new().unwrap();
    let db_path = db_file.path();
    let wal_path = derive_wal_path(db_path);

    let key_good = b"key_good".to_vec();
    let value_good = b"value_good".to_vec();
    let key_bad = b"key_bad".to_vec();
    let value_bad = b"value_bad".to_vec();

    {
        let wal_file_handle =
            OpenOptions::new().write(true).create(true).truncate(true).open(&wal_path).unwrap();
        let mut writer = BufWriter::new(wal_file_handle);
        let mut lsn_counter: u64 = 0;
        let mut next_lsn = || {
            let current = lsn_counter;
            lsn_counter += 1;
            current
        };

        <WalEntry as DataSerializer<WalEntry>>::serialize(
            &WalEntry::Put {
                lsn: next_lsn(),
                transaction_id: 0,
                key: key_good.clone(),
                value: value_good.clone(),
            },
            &mut writer,
        )
        .unwrap();
        <WalEntry as DataSerializer<WalEntry>>::serialize(
            &WalEntry::TransactionCommit { lsn: next_lsn(), transaction_id: 0 },
            &mut writer,
        )
        .unwrap();
        writer.flush().unwrap();

        writer.write_all(&[0xDE, 0xAD, 0xBE, 0xEF]).unwrap(); // Corrupted entry
        writer.flush().unwrap();

        <WalEntry as DataSerializer<WalEntry>>::serialize(
            &WalEntry::Put {
                lsn: next_lsn(),
                transaction_id: 1,
                key: key_bad.clone(),
                value: value_bad.clone(),
            },
            &mut writer,
        )
        .unwrap();
        <WalEntry as DataSerializer<WalEntry>>::serialize(
            &WalEntry::TransactionCommit { lsn: next_lsn(), transaction_id: 1 },
            &mut writer,
        )
        .unwrap();
        writer.flush().unwrap();
    }

    let store = SimpleFileKvStore::new(db_path).unwrap();

    let get_latest_value =
        |cache: &HashMap<Vec<u8>, Vec<RowEvent<Vec<u8>>>>, key: &Vec<u8>| -> Option<Vec<u8>> {
            cache.get(key).and_then(|versions| versions.last().and_then(|v| v.value().cloned()))
        };
    assert_eq!(get_latest_value(store.get_cache_for_test(), &key_good), Some(value_good.clone()));
    assert!(store.get_cache_entry_for_test(&key_bad).is_none());
}

#[test]
fn test_drop_persists_data() {
    let temp_file = NamedTempFile::new().unwrap();
    let path = temp_file.path().to_path_buf();
    let key1 = b"drop_key".to_vec();
    let value1 = b"drop_value".to_vec();
    let dummy_transaction = Transaction::new(TransactionId(0)); // This should already be TransactionId(0)
    let dummy_lsn = 0;

    {
        let mut store = SimpleFileKvStore::new(&path).unwrap();
        store.put(key1.clone(), value1.clone(), &dummy_transaction, dummy_lsn).unwrap();
    }

    let reloaded_store = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(
        reloaded_store
            .get_cache_entry_for_test(&key1)
            .and_then(|v| v.last().and_then(|vv| vv.value().cloned())),
        Some(value1)
    );
    assert_eq!(reloaded_store.get_cache_for_test().len(), 1);

    let wal_path = derive_wal_path(&path);
    assert!(!wal_path.exists(), "WAL file should not exist after successful drop/save.");
}

/*
#[test]
fn test_put_atomicity_wal_failure() {
    let temp_dir = tempfile::tempdir().unwrap();
    let db_path = temp_dir.path().join("test_put_atomicity.db");
    let wal_path = derive_wal_path(&db_path);

    std::fs::create_dir_all(&wal_path).unwrap();
    assert!(wal_path.is_dir());

    let mut store = SimpleFileKvStore::new(&db_path).unwrap();

    let key = b"atomic_put_key".to_vec();
    let value = b"atomic_put_value".to_vec();
    // Line 788 is likely here or in a similar test function.
    // The previous fix for this file (Turn 6 of last session) changed many Transaction::new(0)
    // It's possible this specific one was missed or the line numbers shifted.
    // Assuming the error points to a Transaction::new(0) that needs fixing.
    let dummy_transaction = Transaction::new(TransactionId(0));
    let dummy_lsn = 0;

    let result = store.put(key.clone(), value.clone(), &dummy_transaction, dummy_lsn);

    assert!(result.is_err());
    match result.unwrap_err() {
        OxidbError::Io(_) => {}
        other_err => panic!("Expected OxidbError::Io, got {:?}", other_err),
    }
    assert!(store.get_cache_entry_for_test(&key).is_none());
    let _ = std::fs::remove_dir_all(&wal_path);
}
*/

#[test]
fn test_delete_atomicity_wal_failure() {
    let temp_dir = tempfile::tempdir().unwrap();
    let db_path = temp_dir.path().join("test_delete_atomicity.db");
    let wal_path = derive_wal_path(&db_path);
    let dummy_transaction = Transaction::new(TransactionId(0)); // Already correct

    let key = b"atomic_del_key".to_vec();
    let value = b"atomic_del_value".to_vec();
    let dummy_lsn = 0;

    {
        let mut store = SimpleFileKvStore::new(&db_path).unwrap();
        store.put(key.clone(), value.clone(), &dummy_transaction, dummy_lsn).unwrap();
        store.persist().unwrap();
    }

    assert!(!wal_path.exists());
    {
        let mut store = SimpleFileKvStore::new(&db_path).unwrap();
        // A directory at the WAL path makes the append fail, for root as well.
        std::fs::create_dir(&wal_path).unwrap();
        assert!(store.get_cache_entry_for_test(&key).is_some());

        let mut delete_committed_ids = HashSet::new();
        delete_committed_ids.insert(dummy_transaction.id.0); // tx0 is deleting
        let result = store.delete(&key, &dummy_transaction, dummy_lsn, &delete_committed_ids);
        assert!(result.is_err());
        match result.unwrap_err() {
            OxidbError::Io(_) => {}
            other_err => panic!("Expected OxidbError::Io, got {:?}", other_err),
        }
        assert!(store.get_cache_entry_for_test(&key).is_some());
        assert_eq!(
            store
                .get_cache_entry_for_test(&key)
                .and_then(|v| v.last().and_then(|vv| vv.value().cloned())),
            Some(value.clone())
        );
    }
}

#[test]
fn test_scan_operation() -> Result<(), OxidbError> {
    let temp_dir = tempdir().unwrap(); // Corrected: use tempdir for proper directory management
    let db_path = temp_dir.path().join("scan_test.db");
    let mut store = SimpleFileKvStore::new(&db_path)?;

    // Using tx0 for operations that should be visible to a simple scan
    // (simulating auto-committed or committed data).
    let tx0 = Transaction::new(TransactionId(0));
    let lsn_base = 0; // Base LSN for this test sequence

    let key1 = b"key1_scan".to_vec();
    let val1_v1 = b"val1_v1_scan".to_vec();
    let val1_v2 = b"val1_v2_scan".to_vec();

    let key2 = b"key2_scan".to_vec();
    let val2 = b"val2_scan".to_vec();

    let key3 = b"key3_scan".to_vec();
    let val3 = b"val3_scan".to_vec();

    let key4_uncommitted_or_specific_tx = b"key4_other_tx_scan".to_vec();
    let val4_uncommitted_or_specific_tx = b"val4_other_tx_scan".to_vec();
    let tx_other = Transaction::new(TransactionId(99)); // A different transaction ID

    // Test 1: Scan empty store
    let results_empty = store.scan()?;
    assert!(results_empty.is_empty(), "Scan on empty store should return no results");

    // Insert some data with tx0 (considered committed for basic scan)
    store.put(key1.clone(), val1_v1.clone(), &tx0, lsn_base)?;
    store.put(key2.clone(), val2.clone(), &tx0, lsn_base + 1)?;
    store.put(key3.clone(), val3.clone(), &tx0, lsn_base + 2)?;

    // Test 2: Scan with initial data
    let mut results1 = store.scan()?;
    results1.sort_by(|a, b| a.0.cmp(&b.0));

    assert_eq!(results1.len(), 3);
    assert_eq!(results1[0], (key1.clone(), val1_v1.clone()));
    assert_eq!(results1[1], (key2.clone(), val2.clone()));
    assert_eq!(results1[2], (key3.clone(), val3.clone()));

    // Update key1 with tx0 (new version, old one by tx0 implicitly expired by this new put)
    store.put(key1.clone(), val1_v2.clone(), &tx0, lsn_base + 3)?;

    // Delete key3 with tx0
    let mut delete_committed_ids_scan = HashSet::new();
    delete_committed_ids_scan.insert(tx0.id.0); // tx0 is deleting and is committed
                                                // Add other tx_ids that were part of setup if any, tx0 covers puts for key1, key2, key3.
    store.delete(&key3, &tx0, lsn_base + 4, &delete_committed_ids_scan)?;

    // Insert key4 with a different transaction ID (tx_other)
    // The current simple_file_store.scan() takes latest non-expired, regardless of tx_id,
    // as it mimics a snapshot_id=0 non-transactional read.
    store.put(
        key4_uncommitted_or_specific_tx.clone(),
        val4_uncommitted_or_specific_tx.clone(),
        &tx_other,
        lsn_base + 5,
    )?;

    // Test 3: Scan after updates and deletes
    let mut results2 = store.scan()?;
    results2.sort_by(|a, b| a.0.cmp(&b.0));

    let mut expected_results2 = vec![
        (key1.clone(), val1_v2.clone()), // key1 updated to v2
        (key2.clone(), val2.clone()),    // key2 should remain
        (key4_uncommitted_or_specific_tx.clone(), val4_uncommitted_or_specific_tx.clone()), // key4 from tx_other visible
    ];
    expected_results2.sort_by(|a, b| a.0.cmp(&b.0));

    assert_eq!(results2.len(), 3, "Scan results: {:?}", results2);
    assert_eq!(
        results2, expected_results2,
        "Scan results did not match expected results after modifications."
    );

    // Ensure key3 is not present
    assert!(!results2.iter().any(|(k, _)| k == &key3), "key3 should be deleted");

    // Test 4: Raw scan includes a pending version, but the main file must
    // never publish it. Existing committed rows survive WAL-only recovery.
    let wal_path = derive_wal_path(&db_path);
    let wal_before = read(&wal_path)?;
    assert!(matches!(store.persist(), Err(OxidbError::Transaction(_))));
    assert_eq!(read(&wal_path)?, wal_before);
    drop(store);
    assert_eq!(read(&wal_path)?, wal_before);

    let store_reloaded = SimpleFileKvStore::new(&db_path)?;
    let mut results_reloaded = store_reloaded.scan()?;
    results_reloaded.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected_reloaded_results =
        vec![(key1.clone(), val1_v2.clone()), (key2.clone(), val2.clone())];
    expected_reloaded_results.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(results_reloaded, expected_reloaded_results, "Reloaded scan results mismatch.");

    // Test 5: Scan a store with one item
    let temp_dir_single = tempdir().unwrap(); // Corrected: use tempdir
    let db_path_single = temp_dir_single.path().join("single_item_scan.db");
    let mut store_single = SimpleFileKvStore::new(&db_path_single)?;
    store_single.put(key1.clone(), val1_v1.clone(), &tx0, lsn_base + 6)?;
    let mut results_single = store_single.scan()?;
    results_single.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(results_single.len(), 1);
    assert_eq!(results_single[0], (key1.clone(), val1_v1.clone()));

    Ok(())
}

#[test]
#[allow(clippy::panic)] // Unexpected WAL kinds or row results must fail this test.
fn test_physical_wal_lsn_integration() {
    let temp_dir = tempfile::tempdir().unwrap();
    let db_path = temp_dir.path().join("lsn_test.db");
    let mut conn = crate::api::Connection::open(&db_path).unwrap();

    for sql in [
        "CREATE TABLE test_lsn (id INTEGER PRIMARY KEY, name TEXT)",
        "INSERT INTO test_lsn (id, name) VALUES (1, 'Alice')",
        "INSERT INTO test_lsn (id, name) VALUES (2, 'Bob')",
        "UPDATE test_lsn SET name = 'Alicia' WHERE id = 1",
        "DELETE FROM test_lsn WHERE id = 2",
        "BEGIN",
        "INSERT INTO test_lsn (id, name) VALUES (3, 'Charlie')",
        "UPDATE test_lsn SET name = 'AliceNewName' WHERE id = 1",
        "COMMIT",
    ] {
        conn.execute(sql).unwrap();
    }

    let physical_wal_path = derive_wal_path(&db_path);
    let entries = read_all_wal_entries(&physical_wal_path).unwrap();
    // Seven original data operations, followed by their new durable decision.
    assert_eq!(entries.len(), 8);
    let keys: [&[u8]; 7] = [
        b"schema:test_lsn",
        b"test_lsn_pk_id_1",
        b"test_lsn_pk_id_2",
        b"test_lsn_pk_id_1",
        b"test_lsn_pk_id_2",
        b"test_lsn_pk_id_3",
        b"test_lsn_pk_id_1",
    ];
    let mut explicit = None;
    let mut previous_lsn = 0;
    for (i, entry) in entries[..7].iter().enumerate() {
        let (key, id, lsn) = match entry {
            WalEntry::Put { key, transaction_id, lsn, .. } if i != 4 => {
                (key, *transaction_id, *lsn)
            }
            WalEntry::Delete { key, transaction_id, lsn, .. } if i == 4 => {
                (key, *transaction_id, *lsn)
            }
            _ => panic!("unexpected data operation at {i}: {entry:?}"),
        };
        assert_eq!(key.as_slice(), keys[i]);
        if i < 5 {
            assert_eq!(id, 0);
        } else {
            assert_ne!(id, 0);
            assert_eq!(*explicit.get_or_insert(id), id);
            assert!(lsn > previous_lsn);
        }
        previous_lsn = lsn;
    }
    match entries.last().unwrap() {
        WalEntry::TransactionCommit { transaction_id, lsn } => {
            assert_eq!(Some(*transaction_id), explicit);
            assert!(*lsn > previous_lsn);
        }
        other => panic!("missing physical durability decision: {other:?}"),
    }
    use crate::api::QueryResult;
    use crate::api::Value;
    let QueryResult::Data(ds) = conn.query("SELECT id, name FROM test_lsn").unwrap() else {
        panic!("expected data");
    };
    assert_eq!(ds.rows.len(), 2);
    assert!(ds
        .rows
        .iter()
        .any(|r| r.values == [Value::Integer(1), Value::Text("AliceNewName".into())]));
    assert!(ds.rows.iter().any(|r| r.values == [Value::Integer(3), Value::Text("Charlie".into())]));
}
#[test]
fn deletes_do_not_resurrect_superseded_transaction_versions() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("delete-versions.db");
    let key = b"row".to_vec();
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    let tx0 = Transaction::new(TransactionId(0));
    let tx1 = Transaction::new(TransactionId(1));
    let tx2 = Transaction::new(TransactionId(2));
    let tx3 = Transaction::new(TransactionId(3));
    store.put(key.clone(), b"seed".to_vec(), &tx0, 1).unwrap();
    store.put(key.clone(), b"updated".to_vec(), &tx1, 2).unwrap();
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 3, transaction_id: 1 }).unwrap();
    let committed = HashSet::from([1]);
    assert_eq!(store.get(&key, 0, &committed).unwrap(), Some(b"updated".to_vec()));

    // An uncommitted deletion must hide the entire logical row from its own
    // reader, not reveal an older committed version.
    assert!(store.delete(&key, &tx2, 4, &committed).unwrap());
    assert_eq!(store.get(&key, 2, &committed).unwrap(), None);
    assert!(store.scan_visible(2, &committed).unwrap().is_empty());
    assert_eq!(store.get(&key, 0, &committed).unwrap(), Some(b"updated".to_vec()));
    let wal_before = std::fs::metadata(derive_wal_path(&path)).unwrap().len();
    assert!(matches!(
        store.delete(&key, &tx3, 5, &committed),
        Err(OxidbError::LockConflict { .. })
    ));
    assert_eq!(std::fs::metadata(derive_wal_path(&path)).unwrap().len(), wal_before);
    assert_eq!(store.get(&key, 2, &committed).unwrap(), None);
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 5, transaction_id: 2 }).unwrap();
    assert_eq!(store.get(&key, 0, &committed).unwrap(), Some(b"updated".to_vec()));
    assert_eq!(
        store.scan_visible(0, &committed).unwrap(),
        vec![(key.clone(), b"updated".to_vec())]
    );

    // The abort removed the expired markers. A later deletion must
    // delete the visible row and persist that state across GC and reopen.
    assert!(store.delete(&key, &tx3, 6, &committed).unwrap());
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 7, transaction_id: 3 }).unwrap();
    let committed = HashSet::from([1, 3]);
    assert_eq!(store.get(&key, 0, &committed).unwrap(), None);
    assert!(store.scan_visible(0, &committed).unwrap().is_empty());
    assert!(!store.delete(&key, &tx0, 8, &committed).unwrap());
    let crash_path = dir.path().join("delete-versions-crash.db");
    // WAL entries have synced before returning. A separate snapshot avoids
    // opening a second writer on the original file and bypasses clean Drop.
    std::fs::copy(derive_wal_path(&path), derive_wal_path(&crash_path)).unwrap();
    let recovered = SimpleFileKvStore::new(&crash_path).unwrap();
    assert_eq!(recovered.get(&key, 0, &committed).unwrap(), None);
    assert!(recovered.scan_visible(0, &committed).unwrap().is_empty());
    store.gc(GcHorizon::Quiescent, &committed).unwrap();
    assert_eq!(store.get(&key, 0, &committed).unwrap(), None);
    drop(store);
    let reopened = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(reopened.get(&key, 0, &committed).unwrap(), None);
}

#[test]
fn rollback_marker_failure_does_not_change_visible_versions() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("rollback-marker.db");
    let key = b"row".to_vec();
    let inserted = b"new-row".to_vec();
    let tx0 = Transaction::new(TransactionId(0));
    let tx1 = Transaction::new(TransactionId(1));
    let tx2 = Transaction::new(TransactionId(2));
    let committed = HashSet::new();
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    store.put(key.clone(), b"seed".to_vec(), &tx0, 1).unwrap();
    store.put(inserted.clone(), b"new-value".to_vec(), &tx1, 2).unwrap();
    assert!(matches!(
        store.delete(&inserted, &tx2, 3, &committed),
        Err(OxidbError::LockConflict { .. })
    ));
    assert!(store.delete(&key, &tx1, 3, &committed).unwrap());
    assert_eq!(store.get(&key, 1, &committed).unwrap(), None);
    assert_eq!(store.get(&inserted, 1, &committed).unwrap(), Some(b"new-value".to_vec()));

    let wal = derive_wal_path(&path);
    let saved_wal = dir.path().join("saved.wal");
    store.close_wal_handle_for_test();
    std::fs::rename(&wal, &saved_wal).unwrap();
    std::fs::create_dir(&wal).unwrap();
    let rollback = WalEntry::TransactionRollback { lsn: 4, transaction_id: 1 };
    assert!(store.log_wal_entry(&rollback).is_err());
    assert_eq!(store.get(&key, 1, &committed).unwrap(), None);
    assert_eq!(store.get(&inserted, 1, &committed).unwrap(), Some(b"new-value".to_vec()));
    std::fs::remove_dir(&wal).unwrap();
    std::fs::rename(&saved_wal, &wal).unwrap();

    // A failed append cannot establish whether a decision reached the WAL.
    // Do not accept a second decision or truncate the recovery evidence.
    let wal_before = read(&wal).unwrap();
    assert!(store.log_wal_entry(&rollback).is_err());
    assert!(store.persist().is_err());
    drop(store);
    assert_eq!(read(&wal).unwrap(), wal_before);

    let reopened = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(reopened.get(&key, 0, &committed).unwrap(), Some(b"seed".to_vec()));
    assert_eq!(reopened.get(&inserted, 0, &committed).unwrap(), None);
}
#[test]
fn committed_row_survives_uncommitted_delete_and_clean_close() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("pending-delete.db");
    let key = b"row".to_vec();
    let committed = HashSet::from([1]);
    let tx0 = Transaction::new(TransactionId(0));
    let tx1 = Transaction::new(TransactionId(1));
    let tx2 = Transaction::new(TransactionId(2));
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    store.put(key.clone(), b"seed".to_vec(), &tx0, 1).unwrap();
    store.persist().unwrap();
    let main_before = read(&path).unwrap();
    store.put(key.clone(), b"updated".to_vec(), &tx1, 2).unwrap();
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 3, transaction_id: 1 }).unwrap();
    assert!(store.delete(&key, &tx2, 4, &committed).unwrap());
    assert_eq!(store.get(&key, 0, &committed).unwrap(), Some(b"updated".to_vec()));
    let crash_path = dir.path().join("crash.db");
    std::fs::copy(&path, &crash_path).unwrap();
    std::fs::copy(derive_wal_path(&path), derive_wal_path(&crash_path)).unwrap();
    let recovered = SimpleFileKvStore::new(&crash_path).unwrap();
    assert_eq!(recovered.get(&key, 0, &committed).unwrap(), Some(b"updated".to_vec()));
    drop(recovered);
    let wal_before = read(derive_wal_path(&path)).unwrap();
    assert!(matches!(store.persist(), Err(OxidbError::Transaction(_))));
    assert_eq!(read(&path).unwrap(), main_before);
    assert!(!path.with_extension("tmp").exists());
    drop(store);
    assert_eq!(read(derive_wal_path(&path)).unwrap(), wal_before);
    assert_eq!(read(&path).unwrap(), main_before);
    assert!(!path.with_extension("tmp").exists());
    let reopened = SimpleFileKvStore::new(&path).unwrap();
    let actual = reopened.get(&key, 0, &committed).unwrap();
    println!("clean-close row = {:?}", actual.as_deref().map(String::from_utf8_lossy));
    assert_eq!(actual, Some(b"updated".to_vec()));
    reopened.persist().unwrap();
    drop(reopened);
    assert!(!derive_wal_path(&path).exists());
    let checkpointed = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(checkpointed.get(&key, 0, &HashSet::new()).unwrap(), Some(b"updated".to_vec()));
}

#[test]
fn committed_id_cannot_be_reused_or_reversed_after_checkpoint() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("commit-retirement.db");
    let key = b"row".to_vec();
    let tx = Transaction::new(TransactionId(1));
    let committed = HashSet::from([1]);
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    store.put(key.clone(), b"original".to_vec(), &tx, 1).unwrap();
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 2, transaction_id: 1 }).unwrap();
    let wal_path = derive_wal_path(&path);
    let wal_before = read(&wal_path).unwrap();
    assert!(matches!(
        store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 3, transaction_id: 1 }),
        Err(OxidbError::Transaction(_))
    ));
    assert!(matches!(
        store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 3, transaction_id: 1 }),
        Err(OxidbError::Transaction(_))
    ));
    assert_eq!(read(&wal_path).unwrap(), wal_before);
    let crash_path = dir.path().join("committed-before-checkpoint.db");
    std::fs::copy(&wal_path, derive_wal_path(&crash_path)).unwrap();
    let mut recovered = SimpleFileKvStore::new(&crash_path).unwrap();
    assert!(matches!(
        recovered.put(key.clone(), b"reused".to_vec(), &tx, 3),
        Err(OxidbError::Transaction(_))
    ));
    assert_eq!(recovered.get(&key, 0, &committed).unwrap(), Some(b"original".to_vec()));
    assert_eq!(read(derive_wal_path(&crash_path)).unwrap(), wal_before);
    drop(recovered);
    store.persist().unwrap();
    let checkpoint = read(&path).unwrap();
    assert!(matches!(
        store.put(key.clone(), b"reused".to_vec(), &tx, 3),
        Err(OxidbError::Transaction(_))
    ));
    assert!(matches!(store.delete(&key, &tx, 4, &committed), Err(OxidbError::Transaction(_))));
    assert!(matches!(
        store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 5, transaction_id: 1 }),
        Err(OxidbError::Transaction(_))
    ));
    assert_eq!(store.get(&key, 0, &committed).unwrap(), Some(b"original".to_vec()));
    assert!(!derive_wal_path(&path).exists());
    assert_eq!(read(&path).unwrap(), checkpoint);
}

#[test]
fn terminal_and_abandoned_wal_ids_remain_retired_on_recovery() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("retired.db");
    let key = b"row".to_vec();
    let tx1 = Transaction::new(TransactionId(1));
    let tx2 = Transaction::new(TransactionId(2));
    let committed = HashSet::new();
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    store.put(key.clone(), b"rolled-back".to_vec(), &tx1, 1).unwrap();
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 2, transaction_id: 1 }).unwrap();
    let wal = derive_wal_path(&path);
    let before = read(&wal).unwrap();
    assert!(matches!(
        store.put(key.clone(), b"reused".to_vec(), &tx1, 3),
        Err(OxidbError::Transaction(_))
    ));
    assert!(matches!(
        store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 4, transaction_id: 1 }),
        Err(OxidbError::Transaction(_))
    ));
    assert_eq!(read(&wal).unwrap(), before);
    store.put(key.clone(), b"abandoned".to_vec(), &tx2, 5).unwrap();
    drop(store);
    let mut reopened = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(reopened.get(&key, 0, &committed).unwrap(), None);
    let before = read(&wal).unwrap();
    for tx in [tx1, tx2] {
        assert!(matches!(
            reopened.put(key.clone(), b"reused".to_vec(), &tx, 6),
            Err(OxidbError::Transaction(_))
        ));
        assert!(matches!(
            reopened
                .log_wal_entry(&WalEntry::TransactionCommit { lsn: 7, transaction_id: tx.id.0 }),
            Err(OxidbError::Transaction(_))
        ));
    }
    assert_eq!(read(&wal).unwrap(), before);
    reopened.put(key.clone(), b"fresh".to_vec(), &Transaction::new(TransactionId(3)), 8).unwrap();
    reopened.log_wal_entry(&WalEntry::TransactionCommit { lsn: 9, transaction_id: 3 }).unwrap();
    drop(reopened);
    let recovered = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(recovered.get(&key, 0, &HashSet::new()).unwrap(), Some(b"fresh".to_vec()));
}

#[test]
fn invalid_wal_tail_preserves_readable_prefix_without_acknowledging_writes() {
    for tail in [b"\xff".as_slice(), &[0x03, 0x05, 0x11][..]] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tail.db");
        let key = b"seed".to_vec();
        let writer = WalWriter::new(&path);
        writer
            .log_entry(&WalEntry::Put {
                lsn: 1,
                transaction_id: 0,
                key: key.clone(),
                value: b"safe".to_vec(),
            })
            .unwrap();
        let wal_path = derive_wal_path(&path);
        let mut wal = OpenOptions::new().append(true).open(&wal_path).unwrap();
        wal.write_all(tail).unwrap();
        wal.sync_all().unwrap();
        drop(wal);
        let before = read(&wal_path).unwrap();
        let mut store = SimpleFileKvStore::new(&path).unwrap();
        assert_eq!(store.get(&key, 0, &HashSet::new()).unwrap(), Some(b"safe".to_vec()));
        assert!(store
            .put(b"new".to_vec(), b"lost".to_vec(), &Transaction::new(TransactionId(0)), 2)
            .is_err());
        assert!(store.persist().is_err());
        drop(store);
        assert_eq!(read(&wal_path).unwrap(), before);
        assert!(!path.exists());
        assert!(!path.with_extension("tmp").exists());
    }
}

#[test]
fn failed_wal_unlink_reports_checkpoint_failure_and_poisons_writer() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("unlink.db");
    let key = b"row".to_vec();
    let tx0 = Transaction::new(TransactionId(0));
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    store.put(key.clone(), b"safe".to_vec(), &tx0, 1).unwrap();
    let wal_path = derive_wal_path(&path);
    let saved = dir.path().join("retained.wal");
    std::fs::rename(&wal_path, &saved).unwrap();
    std::fs::create_dir(&wal_path).unwrap();
    assert!(store.persist().is_err());
    assert!(store.put(key.clone(), b"not-written".to_vec(), &tx0, 2).is_err());
    assert!(store.persist().is_err());
    drop(store);
    std::fs::remove_dir(&wal_path).unwrap();
    std::fs::rename(&saved, &wal_path).unwrap();
    let recovered = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(recovered.get(&key, 0, &HashSet::new()).unwrap(), Some(b"safe".to_vec()));
}

#[test]
fn tx_zero_delete_is_a_barrier_in_live_and_replayed_history() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("tx0-barrier.db");
    let key = b"row".to_vec();
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    let tx0 = Transaction::new(TransactionId(0));
    let tx1 = Transaction::new(TransactionId(1));
    let old = HashSet::new();
    let committed = HashSet::from([1]);
    store.put(key.clone(), b"seed".to_vec(), &tx0, 1).unwrap();
    store.put(key.clone(), b"updated".to_vec(), &tx1, 2).unwrap();
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 3, transaction_id: 1 }).unwrap();
    assert_eq!(store.get(&key, 2, &old).unwrap(), Some(b"seed".to_vec()));
    assert!(store.delete(&key, &tx0, 4, &committed).unwrap());
    assert_eq!(store.get(&key, 2, &old).unwrap(), None);
    let crash_path = dir.path().join("tx0-barrier-crash.db");
    std::fs::copy(derive_wal_path(&path), derive_wal_path(&crash_path)).unwrap();
    let recovered = SimpleFileKvStore::new(&crash_path).unwrap();
    assert_eq!(recovered.get(&key, 2, &old).unwrap(), None);
}

fn exercise_tx_zero_barrier<S: KeyValueStore<Vec<u8>, Vec<u8>>>(store: &mut S) {
    let key = b"barrier".to_vec();
    let tx = |id| Transaction::new(TransactionId(id));
    let empty = HashSet::new();
    let committed = HashSet::from([1]);
    let nonprefix = HashSet::from([3]);
    store.put(key.clone(), b"seed".to_vec(), &tx(0), 1).unwrap();
    store.put(key.clone(), b"explicit".to_vec(), &tx(1), 2).unwrap();
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 3, transaction_id: 1 }).unwrap();
    assert_eq!(store.get(&key, 2, &empty).unwrap(), Some(b"seed".to_vec()));
    store.put(key.clone(), vec![], &tx(0), 4).unwrap();
    for view in [&empty, &committed, &nonprefix] {
        assert_eq!(store.get(&key, 2, view).unwrap(), Some(vec![]));
        assert!(store.contains_key(&key, 2, view).unwrap());
        assert_eq!(store.scan_visible(2, view).unwrap(), vec![(key.clone(), vec![])]);
    }

    // An authoritative current-state absence still has old visible history.
    assert!(store.delete(&key, &tx(3), 5, &committed).unwrap());
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 6, transaction_id: 3 }).unwrap();
    assert_eq!(store.get(&key, 2, &empty).unwrap(), Some(vec![]));
    assert!(!store.delete(&key, &tx(0), 7, &empty).unwrap());
    for view in [&empty, &committed, &nonprefix] {
        assert_eq!(store.get(&key, 2, view).unwrap(), None);
        assert!(!store.contains_key(&key, 2, view).unwrap());
        assert!(store.scan_visible(2, view).unwrap().is_empty());
    }

    // Both a pending creator and a pending expiration block autocommit, even
    // when the caller falsely includes the pending ID in its committed set.
    store.put(key.clone(), b"pending".to_vec(), &tx(4), 8).unwrap();
    let falsely_committed = HashSet::from([1, 3, 4]);
    assert!(matches!(
        store.put(key.clone(), b"bad".to_vec(), &tx(0), 9),
        Err(OxidbError::LockConflict { .. })
    ));
    assert!(matches!(
        store.delete(&key, &tx(0), 9, &falsely_committed),
        Err(OxidbError::LockConflict { .. })
    ));
    assert_eq!(store.get(&key, 4, &empty).unwrap(), Some(b"pending".to_vec()));
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 9, transaction_id: 4 }).unwrap();
    assert_eq!(store.get(&key, 0, &empty).unwrap(), None);
    store.put(key.clone(), b"new".to_vec(), &tx(0), 10).unwrap();
    assert!(store.delete(&key, &tx(5), 11, &empty).unwrap());
    let falsely_committed = HashSet::from([5]);
    assert!(matches!(
        store.put(key.clone(), b"bad".to_vec(), &tx(0), 12),
        Err(OxidbError::LockConflict { .. })
    ));
    assert!(matches!(
        store.delete(&key, &tx(0), 12, &falsely_committed),
        Err(OxidbError::LockConflict { .. })
    ));
    assert_eq!(store.get(&key, 0, &empty).unwrap(), Some(b"new".to_vec()));
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 12, transaction_id: 5 }).unwrap();
    assert!(store.delete(&key, &tx(0), 13, &empty).unwrap());
    assert_eq!(store.get(&key, 0, &empty).unwrap(), None);
    store.put(key.clone(), b"reinsert".to_vec(), &tx(0), 14).unwrap();
    store.put(key.clone(), b"pending update".to_vec(), &tx(6), 15).unwrap();
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 16, transaction_id: 6 }).unwrap();
    assert_eq!(store.get(&key, 2, &empty).unwrap(), Some(b"reinsert".to_vec()));
}

#[test]
fn tx_zero_barrier_preserves_nonprefix_views_pending_conflicts_and_reinsert() {
    use crate::core::storage::engine::implementations::in_memory::InMemoryKvStore;
    let mut memory = InMemoryKvStore::new();
    exercise_tx_zero_barrier(&mut memory);
    let dir = tempdir().unwrap();
    let path = dir.path().join("mixed.db");
    let key = b"barrier".to_vec();
    let mut file = SimpleFileKvStore::new(&path).unwrap();
    exercise_tx_zero_barrier(&mut file);
    let crash_path = dir.path().join("mixed-crash.db");
    std::fs::copy(derive_wal_path(&path), derive_wal_path(&crash_path)).unwrap();
    let recovered = SimpleFileKvStore::new(&crash_path).unwrap();
    assert_eq!(file.get_cache_entry_for_test(&key).unwrap().len(), 1);
    assert_eq!(recovered.get_cache_entry_for_test(&key).unwrap().len(), 1);
    for view in [HashSet::new(), HashSet::from([3]), HashSet::from([1, 3])] {
        assert_eq!(recovered.get(&key, 2, &view).unwrap(), Some(b"reinsert".to_vec()));
    }
    drop(file);
    let checkpointed = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(checkpointed.get(&key, 0, &HashSet::new()).unwrap(), Some(b"reinsert".to_vec()));
}

#[test]
fn tx_zero_barrier_conflict_and_wal_failure_leave_history_unchanged() {
    let dir = tempdir().unwrap();
    let key = b"row".to_vec();
    let tx0 = Transaction::new(TransactionId(0));
    let tx1 = Transaction::new(TransactionId(1));
    let committed = HashSet::from([1]);
    let empty = HashSet::new();
    for delete_first in [false, true] {
        let name = if delete_first { "delete" } else { "put" };
        let path = dir.path().join(format!("{name}.db"));
        let mut file = SimpleFileKvStore::new(&path).unwrap();
        file.put(key.clone(), b"seed".to_vec(), &tx0, 1).unwrap();
        file.put(key.clone(), b"pending".to_vec(), &tx1, 2).unwrap();
        let wal = derive_wal_path(&path);
        let before = read(&wal).unwrap();
        let history = file.get_cache_entry_for_test(&key).unwrap().clone();
        assert!(matches!(
            file.put(key.clone(), vec![], &tx0, 3),
            Err(OxidbError::LockConflict { .. })
        ));
        assert!(matches!(
            file.delete(&key, &tx0, 3, &committed),
            Err(OxidbError::LockConflict { .. })
        ));
        assert_eq!(read(&wal).unwrap(), before);
        assert_eq!(file.get_cache_entry_for_test(&key).unwrap(), &history);
        file.log_wal_entry(&WalEntry::TransactionCommit { lsn: 3, transaction_id: 1 }).unwrap();
        let persisted = read(&wal).unwrap();
        let saved = dir.path().join(format!("{name}-saved.wal"));
        file.close_wal_handle_for_test();
        std::fs::rename(&wal, &saved).unwrap();
        std::fs::create_dir(&wal).unwrap();
        // Each mutation must independently reach the injected I/O failure
        // while the store is still healthy; it may not publish the barrier.
        let result = if delete_first {
            file.delete(&key, &tx0, 4, &committed).map(|_| ())
        } else {
            file.put(key.clone(), vec![], &tx0, 4)
        };
        assert!(matches!(result, Err(OxidbError::Io(_))));
        assert_eq!(file.get_cache_entry_for_test(&key).unwrap(), &history);
        assert_eq!(file.get(&key, 0, &committed).unwrap(), Some(b"pending".to_vec()));
        assert_eq!(file.get(&key, 2, &empty).unwrap(), Some(b"seed".to_vec()));
        std::fs::remove_dir(&wal).unwrap();
        std::fs::rename(&saved, &wal).unwrap();
        assert_eq!(read(&wal).unwrap(), persisted);
        drop(file);
        assert_eq!(read(&wal).unwrap(), persisted);
        let recovered = SimpleFileKvStore::new(&path).unwrap();
        assert_eq!(recovered.get(&key, 0, &committed).unwrap(), Some(b"pending".to_vec()));
        assert_eq!(recovered.get(&key, 2, &empty).unwrap(), Some(b"seed".to_vec()));
    }
}

#[test]
fn tx_zero_barrier_remains_disallowed_in_leased_store() {
    use crate::core::storage::engine::lease::WriterLease;
    let dir = tempdir().unwrap();
    let path = dir.path().join("leased.db");
    let marker = NamedTempFile::new().unwrap();
    let lease = WriterLease::acquire(marker.reopen().unwrap()).unwrap();
    std::fs::write(derive_wal_path(&path), b"").unwrap();
    let key = b"row".to_vec();
    let mut file = SimpleFileKvStore::open_wal_only(&path, lease).unwrap();
    let tx0 = Transaction::new(TransactionId(0));
    assert!(file.put(key.clone(), vec![], &tx0, 1).is_err());
    assert!(file.delete(&key, &tx0, 1, &HashSet::new()).is_err());
    assert!(file.get_cache_for_test().is_empty());
    assert!(read(derive_wal_path(&path)).unwrap().is_empty());
}

#[test]
fn tx_zero_barriers_reclaim_all_retained_payloads_before_checkpoint() {
    use crate::core::storage::engine::implementations::in_memory::InMemoryKvStore;
    let dir = tempdir().unwrap();
    let path = dir.path().join("retained.db");
    let key = b"hot".to_vec();
    let tx0 = Transaction::new(TransactionId(0));
    let mut file = SimpleFileKvStore::new(&path).unwrap();
    let mut memory = InMemoryKvStore::new();
    file.put(key.clone(), vec![0; 4096], &tx0, 0).unwrap();
    memory.put(key.clone(), vec![0; 4096], &tx0, 0).unwrap();
    let file_capacity = file.get_cache_entry_for_test(&key).unwrap().capacity();
    let memory_capacity = memory.data.get(&key).unwrap().capacity();
    for i in 1..128 {
        let value = vec![i; 4096];
        file.put(key.clone(), value.clone(), &tx0, u64::from(i)).unwrap();
        memory.put(key.clone(), value, &tx0, u64::from(i)).unwrap();
    }
    let file_versions = file.get_cache_entry_for_test(&key).unwrap();
    let memory_versions = memory.data.get(&key).unwrap();
    assert_eq!(
        (
            file_versions.len(),
            file_versions.iter().filter_map(RowEvent::value).map(Vec::len).sum::<usize>()
        ),
        (1, 4096)
    );
    assert_eq!(
        (
            memory_versions.len(),
            memory_versions.iter().filter_map(RowEvent::value).map(Vec::len).sum::<usize>()
        ),
        (1, 4096)
    );
    let metadata_bytes = |versions: &Vec<
        crate::core::storage::engine::traits::RowEvent<Vec<u8>>,
    >| { versions.capacity() * std::mem::size_of_val(&versions[0]) };
    // Repeated replacement reuses the small row-version vector. There is no
    // proportional version metadata retention, or shrink/reallocation churn.
    assert_eq!(file_versions.capacity(), file_capacity);
    assert_eq!(memory_versions.capacity(), memory_capacity);
    println!("RETAINED,file,{},{},{}", file_versions.len(), 4096, metadata_bytes(file_versions));
    println!(
        "RETAINED,memory,{},{},{}",
        memory_versions.len(),
        4096,
        metadata_bytes(memory_versions)
    );
    let crash_path = dir.path().join("retained-crash.db");
    std::fs::copy(derive_wal_path(&path), derive_wal_path(&crash_path)).unwrap();
    let recovered = SimpleFileKvStore::new(&crash_path).unwrap();
    assert_eq!(recovered.get_cache_entry_for_test(&key).unwrap().len(), 1);
    assert!(file.delete(&key, &tx0, 128, &HashSet::new()).unwrap());
    assert!(memory.delete(&key, &tx0, 128, &HashSet::new()).unwrap());
    assert!(file.get_cache_entry_for_test(&key).is_none());
    assert!(!memory.data.contains_key(&key));
}

#[test]
fn quiescent_gc_reclaims_committed_hot_key_history_and_preserves_wal() {
    for updates in [1_u64, 100, 1000] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("hot-key.db");
        let key = b"row".to_vec();
        let payload = |id: u64| {
            let mut bytes = vec![37; 65536];
            bytes[..8].copy_from_slice(&id.to_le_bytes());
            bytes
        };
        let tx = |id| Transaction::new(TransactionId(id));
        let mut store = SimpleFileKvStore::new(&path).unwrap();
        let mut committed = HashSet::new();
        store.put(key.clone(), payload(0), &tx(0), 1).unwrap();
        let started = std::time::Instant::now();
        for id in 1..=updates {
            store.put(key.clone(), payload(id), &tx(id), 2 * id).unwrap();
            store
                .log_wal_entry(&WalEntry::TransactionCommit { lsn: 2 * id + 1, transaction_id: id })
                .unwrap();
            committed.insert(id);
        }
        let commit_ns = started.elapsed().as_nanos();
        let before = store.get_cache_entry_for_test(&key).unwrap();
        assert_eq!(before.len(), updates as usize + 1);
        let old = HashSet::from([1]);
        let nonprefix = HashSet::from([updates]);
        store.gc(GcHorizon::ReadersMayBeActive, &committed).unwrap();
        assert_eq!(store.get(&key, updates + 1, &old).unwrap(), Some(payload(1)));
        assert_eq!(store.get(&key, updates + 1, &nonprefix).unwrap(), Some(payload(updates)));
        assert_eq!(store.get_cache_entry_for_test(&key).unwrap().len(), updates as usize + 1);
        let wal = derive_wal_path(&path);
        let wal_before = std::fs::metadata(&wal).unwrap().len();
        let decisions_before = store.decision_capacity_for_test();
        let started = std::time::Instant::now();
        store.gc(GcHorizon::Quiescent, &committed).unwrap();
        let gc_ns = started.elapsed().as_nanos();
        let versions = store.get_cache_entry_for_test(&key).unwrap();
        let retained =
            versions.iter().filter_map(RowEvent::value).map(Vec::capacity).sum::<usize>();
        let vector_bytes = versions.capacity() * std::mem::size_of::<RowEvent<Vec<u8>>>();
        assert_eq!(versions.len(), 1);
        assert_eq!(retained, 65536);
        assert_eq!(store.decision_capacity_for_test(), decisions_before);
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), wal_before);
        assert_eq!(store.get(&key, 0, &committed).unwrap(), Some(payload(updates)));
        println!("HOT_KEY,{updates},{},{retained},{vector_bytes},{},{},{},{},{wal_before},{commit_ns},{gc_ns}",versions.len(),decisions_before.0,decisions_before.1,decisions_before.2,decisions_before.3);
        let crash = dir.path().join("hot-key-crash.db");
        std::fs::copy(&wal, derive_wal_path(&crash)).unwrap();
        let mut recovered = SimpleFileKvStore::new(&crash).unwrap();
        assert_eq!(recovered.get(&key, 0, &committed).unwrap(), Some(payload(updates)));
        recovered.gc(GcHorizon::Quiescent, &committed).unwrap();
        assert_eq!(recovered.get_cache_entry_for_test(&key).unwrap().len(), 1);
        drop(store);
        let reopened = SimpleFileKvStore::new(&path).unwrap();
        assert_eq!(reopened.get(&key, 0, &HashSet::new()).unwrap(), Some(payload(updates)));
        assert_eq!(reopened.recovered_transactions().1, 1);
    }
}

#[test]
fn quiescent_gc_preserves_pending_and_nonprefix_views_until_eligible() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("interleaving.db");
    let key = b"row".to_vec();
    let tx = |id| Transaction::new(TransactionId(id));
    let empty = HashSet::new();
    let only7 = HashSet::from([7]);
    let only100 = HashSet::from([100]);
    let complete = HashSet::from([7, 100]);
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    store.put(key.clone(), b"seed".to_vec(), &tx(0), 1).unwrap();
    store.put(key.clone(), b"pending".to_vec(), &tx(100), 2).unwrap();
    store.put(key.clone(), b"other".to_vec(), &tx(7), 3).unwrap();
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 4, transaction_id: 7 }).unwrap();
    store.put(key.clone(), b"replacement".to_vec(), &tx(100), 5).unwrap();
    // Nonmonotonic IDs preserve append order and earlier same-creator events
    // until a terminal decision permits safe reclamation.
    assert_eq!(
        store.get_cache_entry_for_test(&key).unwrap()[1],
        RowEvent::put(100, b"pending".to_vec())
    );
    assert_eq!(
        store.get_cache_entry_for_test(&key).unwrap().last().unwrap(),
        &RowEvent::put(100, b"replacement".to_vec())
    );
    store.gc(GcHorizon::Quiescent, &complete).unwrap();
    assert_eq!(store.get_cache_entry_for_test(&key).unwrap().len(), 4);
    assert_eq!(store.get(&key, 0, &only7).unwrap(), Some(b"other".to_vec()));
    assert_eq!(store.get(&key, 100, &only7).unwrap(), Some(b"replacement".to_vec()));
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 6, transaction_id: 100 }).unwrap();
    store.gc(GcHorizon::ReadersMayBeActive, &complete).unwrap();
    assert_eq!(store.get(&key, 0, &empty).unwrap(), Some(b"seed".to_vec()));
    assert_eq!(store.get(&key, 0, &only7).unwrap(), Some(b"other".to_vec()));
    assert_eq!(store.get(&key, 0, &only100).unwrap(), Some(b"replacement".to_vec()));
    assert_eq!(store.get_cache_entry_for_test(&key).unwrap().len(), 3);
    // A supplied commit set with a hole cannot discard other terminal rows.
    store.gc(GcHorizon::Quiescent, &only100).unwrap();
    assert_eq!(store.get_cache_entry_for_test(&key).unwrap().len(), 3);
    store.gc(GcHorizon::Quiescent, &complete).unwrap();
    assert_eq!(store.get_cache_entry_for_test(&key).unwrap().len(), 1);
    assert_eq!(store.get(&key, 0, &complete).unwrap(), Some(b"replacement".to_vec()));

    // A pending expiration still needs the current row on rollback.
    assert!(store.delete(&key, &tx(3), 7, &complete).unwrap());
    store.gc(GcHorizon::Quiescent, &HashSet::from([3, 7, 100])).unwrap();
    assert_eq!(store.get_cache_entry_for_test(&key).unwrap().len(), 2);
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 8, transaction_id: 3 }).unwrap();
    assert_eq!(store.get(&key, 0, &complete).unwrap(), Some(b"replacement".to_vec()));
    store.put(key.clone(), b"aborted".to_vec(), &tx(4), 9).unwrap();
    store.gc(GcHorizon::Quiescent, &HashSet::from([4, 7, 100])).unwrap();
    assert_eq!(store.get_cache_entry_for_test(&key).unwrap().len(), 2);
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 10, transaction_id: 4 }).unwrap();
    assert_eq!(store.get(&key, 0, &complete).unwrap(), Some(b"replacement".to_vec()));
    assert!(store.delete(&key, &tx(5), 11, &complete).unwrap());
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 12, transaction_id: 5 }).unwrap();
    let current = HashSet::from([5, 7, 100]);
    store.gc(GcHorizon::Quiescent, &current).unwrap();
    assert!(store.get_cache_entry_for_test(&key).is_none());
    assert_eq!(store.get(&key, 0, &current).unwrap(), None);
    store.put(key.clone(), b"reinsert".to_vec(), &tx(6), 13).unwrap();
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 14, transaction_id: 6 }).unwrap();
    let current = HashSet::from([5, 6, 7, 100]);
    store.gc(GcHorizon::Quiescent, &current).unwrap();
    assert_eq!(store.get(&key, 0, &current).unwrap(), Some(b"reinsert".to_vec()));
    let crash = dir.path().join("interleaving-crash.db");
    std::fs::copy(derive_wal_path(&path), derive_wal_path(&crash)).unwrap();
    let mut recovered = SimpleFileKvStore::new(&crash).unwrap();
    assert_eq!(recovered.get(&key, 0, &current).unwrap(), Some(b"reinsert".to_vec()));
    recovered.gc(GcHorizon::Quiescent, &current).unwrap();
    assert_eq!(recovered.get_cache_entry_for_test(&key).unwrap().len(), 1);
    assert_eq!(recovered.recovered_transactions().1, 101);
    recovered.put(key.clone(), b"barrier".to_vec(), &tx(0), 15).unwrap();
    assert_eq!(recovered.get(&key, 0, &empty).unwrap(), Some(b"barrier".to_vec()));
    recovered.delete(&key, &tx(0), 16, &current).unwrap();
    assert!(recovered.get_cache_entry_for_test(&key).is_none());
}

#[test]
fn wal_event_order_covers_boundaries_recovery_and_failed_append() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("highest.db");
    let key = b"row".to_vec();
    let tx = |id| Transaction::new(TransactionId(id));
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    store.put(key.clone(), vec![1], &tx(0), 1).unwrap();
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 2, transaction_id: 100 }).unwrap();
    assert_eq!(store.recovered_transactions().1, 101);
    assert!(store.delete(&key, &tx(200), 3, &HashSet::from([100])).unwrap());
    assert_eq!(
        store.get_cache_entry_for_test(&key).unwrap().last().unwrap(),
        &RowEvent::delete(200)
    );
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 4, transaction_id: 200 }).unwrap();
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 5, transaction_id: 300 }).unwrap();
    assert_eq!(store.recovered_transactions().1, 301);
    store.put(key.clone(), vec![2], &tx(u64::MAX), 6).unwrap();
    store.put(key.clone(), vec![3], &tx(2), 7).unwrap();
    store.put(key.clone(), vec![4], &tx(u64::MAX), 8).unwrap();
    assert_eq!(store.get_cache_entry_for_test(&key).unwrap()[1], RowEvent::put(u64::MAX, vec![2]));
    assert_eq!(store.get(&key, u64::MAX, &HashSet::from([100])).unwrap(), Some(vec![4]));
    let crash = dir.path().join("highest-crash.db");
    std::fs::copy(derive_wal_path(&path), derive_wal_path(&crash)).unwrap();
    let recovered = SimpleFileKvStore::new(&crash).unwrap();
    assert_eq!(recovered.recovered_transactions().1, u64::MAX);
    assert_eq!(recovered.get(&key, 0, &HashSet::from([100])).unwrap(), Some(vec![1]));
    store
        .log_wal_entry(&WalEntry::TransactionRollback { lsn: 9, transaction_id: u64::MAX })
        .unwrap();
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 10, transaction_id: 2 }).unwrap();
    assert_eq!(store.recovered_transactions().1, u64::MAX);

    // A failed append must not publish an event or retire its transaction;
    // the writer remains poisoned until actual recovery.
    let path2 = dir.path().join("failed.db");
    let mut failed = SimpleFileKvStore::new(&path2).unwrap();
    failed.put(key.clone(), vec![1], &tx(0), 1).unwrap();
    let wal = derive_wal_path(&path2);
    let saved = dir.path().join("saved-highest.wal");
    failed.close_wal_handle_for_test();
    std::fs::rename(&wal, &saved).unwrap();
    std::fs::create_dir(&wal).unwrap();
    assert!(failed.put(key.clone(), vec![2], &tx(900), 2).is_err());
    assert_eq!(failed.get_cache_entry_for_test(&key).unwrap(), &[RowEvent::put(0, vec![1])]);
    std::fs::remove_dir(&wal).unwrap();
    std::fs::rename(&saved, &wal).unwrap();
    drop(failed);
    let recovered = SimpleFileKvStore::new(&path2).unwrap();
    assert_eq!(recovered.recovered_transactions().1, 1);
    assert_eq!(recovered.get(&key, 0, &HashSet::new()).unwrap(), Some(vec![1]));
}

#[test]
fn periodic_quiescent_gc_bounds_live_hot_key_versions() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("periodic.db");
    let key = b"row".to_vec();
    let tx = |id| Transaction::new(TransactionId(id));
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    let payload = |id: u64| {
        let mut data = vec![37; 65536];
        data[..8].copy_from_slice(&id.to_le_bytes());
        data
    };
    store.put(key.clone(), payload(0), &tx(0), 1).unwrap();
    let mut committed = HashSet::new();
    for id in 1..=100 {
        store.put(key.clone(), payload(id), &tx(id), 2 * id).unwrap();
        store
            .log_wal_entry(&WalEntry::TransactionCommit { lsn: 2 * id + 1, transaction_id: id })
            .unwrap();
        committed.insert(id);
        if id % 10 == 0 {
            let versions = store.get_cache_entry_for_test(&key).unwrap();
            assert_eq!(versions.len(), 11);
            let mut old = committed.clone();
            old.remove(&id);
            store.gc(GcHorizon::ReadersMayBeActive, &committed).unwrap();
            assert_eq!(store.get(&key, 0, &old).unwrap(), Some(payload(id - 1)));
            store.gc(GcHorizon::Quiescent, &committed).unwrap();
            let versions = store.get_cache_entry_for_test(&key).unwrap();
            assert_eq!(versions.len(), 1);
            assert_eq!(
                versions.iter().filter_map(RowEvent::value).map(Vec::capacity).sum::<usize>(),
                65536
            );
            assert_eq!(store.get(&key, 0, &committed).unwrap(), Some(payload(id)));
        }
    }
}

#[test]
fn pending_decisions_follow_only_successfully_synced_wal_entries() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("pending.db");
    let key = b"missing".to_vec();
    let ids = HashSet::new();
    let tx = |id| Transaction::new(TransactionId(id));
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    for id in 1..=4 {
        assert_eq!(store.pending_decisions_for_test(), (0, 0));
        assert!(!store.delete(&key, &tx(id), id * 2, &ids).unwrap());
        assert_eq!(store.pending_decisions_for_test(), (1, 0));
        store
            .log_wal_entry(&WalEntry::TransactionCommit { lsn: id * 2 + 1, transaction_id: id })
            .unwrap();
    }
    assert_eq!(store.pending_decisions_for_test(), (0, 0));
    assert!(store.get_cache_for_test().is_empty());
    assert!(!store.delete(&key, &tx(5), 10, &ids).unwrap());
    assert!(!store.delete(&key, &tx(6), 11, &ids).unwrap());
    assert!(!store.delete(&key, &tx(6), 12, &ids).unwrap());
    let (count, capacity) = store.pending_decisions_for_test();
    assert_eq!(count, 2);
    assert!(capacity >= 1);
    // Removing the inline ID must not lose the remaining spill ID.
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 13, transaction_id: 5 }).unwrap();
    assert_eq!(store.pending_decisions_for_test(), (1, capacity));
    assert!(!store.delete(&key, &tx(7), 14, &ids).unwrap());
    assert_eq!(store.pending_decisions_for_test(), (2, capacity));
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 15, transaction_id: 7 }).unwrap();
    store.fail_next_wal_sync_for_test();
    assert!(matches!(
        store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 16, transaction_id: 6 }),
        Err(OxidbError::Io(_))
    ));
    assert_eq!(store.pending_decisions_for_test(), (1, capacity));
    assert!(store.persist().is_err());
    let wal = derive_wal_path(&path);
    let prefix = read(&wal).unwrap();
    drop(store);
    assert_eq!(read(&wal).unwrap(), prefix);
    let recovered = SimpleFileKvStore::new(&path).unwrap();
    // The synthetic failure occurred after a full flush; replay, not the
    // poisoned live handle, decides that this complete marker is present.
    assert_eq!(recovered.pending_decisions_for_test(), (0, 0));
    assert!(recovered.recovered_transactions().0.contains(&6));
    assert_eq!(recovered.recovered_transactions().1, 8);
    recovered.persist().unwrap();
}

#[test]
fn failed_data_sync_does_not_publish_pending_state() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("failed-data.db");
    let key = b"missing".to_vec();
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    store.fail_next_wal_sync_for_test();
    assert!(matches!(
        store.delete(&key, &Transaction::new(TransactionId(7)), 1, &HashSet::new()),
        Err(OxidbError::Io(_))
    ));
    assert_eq!(store.pending_decisions_for_test(), (0, 0));
    assert!(store.get_cache_for_test().is_empty());
    assert!(store.persist().is_err());
    let wal = derive_wal_path(&path);
    let before = read(&wal).unwrap();
    drop(store);
    assert_eq!(read(&wal).unwrap(), before);
    let recovered = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(recovered.recovered_transactions(), (vec![], 8));
    assert_eq!(recovered.pending_decisions_for_test(), (0, 0));
    recovered.persist().unwrap();
}

#[test]
fn leased_no_history_delete_never_checkpoints_its_authoritative_log() {
    use crate::core::storage::engine::lease::WriterLease;
    let dir = tempdir().unwrap();
    let path = dir.path().join("leased-pending.db");
    let marker = NamedTempFile::new().unwrap();
    let lease = || WriterLease::acquire(marker.reopen().unwrap()).unwrap();
    let wal = derive_wal_path(&path);
    write(&wal, b"").unwrap();
    let key = b"missing".to_vec();
    let mut store = SimpleFileKvStore::open_wal_only(&path, lease()).unwrap();
    let empty = HashSet::new();
    assert!(!store.delete(&key, &Transaction::new(TransactionId(7)), 1, &empty).unwrap());
    let prefix = read(&wal).unwrap();
    assert!(matches!(store.persist(), Err(OxidbError::Transaction(_))));
    assert!(matches!(store.checkpoint(), Err(OxidbError::Transaction(_))));
    assert_eq!(read(&wal).unwrap(), prefix);
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 2, transaction_id: 7 }).unwrap();
    let settled = read(&wal).unwrap();
    assert!(settled.len() > prefix.len());
    store.persist().unwrap();
    store.checkpoint().unwrap();
    drop(store);
    assert_eq!(read(&wal).unwrap(), settled);
    assert!(!path.exists());
    let reopened = SimpleFileKvStore::open_wal_only(&path, lease()).unwrap();
    assert_eq!(reopened.recovered_transactions(), (vec![], 8));
    assert_eq!(reopened.pending_decisions_for_test(), (0, 0));
}

#[test]
fn owned_put_preserves_buffers_and_exact_wal_across_profile_boundaries() {
    use crate::core::storage::engine::lease::WriterLease;
    use std::fmt::Write as _;
    // Independently generated with Python struct (<BQQ, >Q byte lengths)
    // and zlib.crc32; six records, then an optional legacy tx0 barrier.
    const PREFIX: &str = concat!(
        "01010000000000000001000000000000000000000000000003006bff00000000000000030080762e7c9d21",
        "01020000000000000001000000000000000000000000000003006bff000000000000000410223399e4f176e1",
        "010300000000000000010000000000000000000000000000000000000000000000e6c7b404",
        "030400000000000000010000000000000020e6ee82",
        "01050000000000000002000000000000000000000000000003006bff0000000000000001442d00b84d",
        "0406000000000000000200000000000000ebb853ab",
    );
    const BARRIER: &str =
        "01070000000000000000000000000000000000000000000003006bff0000000000000001558e75f3d5";
    for leased in [false, true] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("owned.db");
        let marker = NamedTempFile::new().unwrap();
        let open = || {
            if leased {
                SimpleFileKvStore::open_wal_only(
                    &path,
                    WriterLease::acquire(marker.reopen().unwrap()).unwrap(),
                )
                .unwrap()
            } else {
                SimpleFileKvStore::new(&path).unwrap()
            }
        };
        let wal = derive_wal_path(&path);
        write(&wal, b"").unwrap();
        let tx = |id| Transaction::new(TransactionId(id));
        let mut store = open();
        let key = vec![0, 0x6b, 0xff];
        let mut first_key = Vec::with_capacity(64);
        first_key.extend_from_slice(&key);
        let mut first_value = Vec::with_capacity(64);
        first_value.extend([0, 0x80, 0x76]);
        let key_pointer = first_key.as_ptr();
        let value_pointer = first_value.as_ptr();
        store.put(first_key, first_value, &tx(1), 1).unwrap();
        let (cached_key, history) = store.get_cache_for_test().get_key_value(&key).unwrap();
        assert_eq!(cached_key.as_ptr(), key_pointer);
        assert_eq!(history[0].value().unwrap().as_ptr(), value_pointer);
        // An occupied key retains its original allocation and preserves both
        // same-creator events; only the latest is visible to that reader.
        let mut next = Vec::with_capacity(64);
        next.extend([0x10, 0x22, 0x33, 0x99]);
        let next_pointer = next.as_ptr();
        store.put(key.clone(), next, &tx(1), 2).unwrap();
        let (cached_key, history) = store.get_cache_for_test().get_key_value(&key).unwrap();
        assert_eq!(cached_key.as_ptr(), key_pointer);
        assert_eq!(history[0].value().unwrap().as_ptr(), value_pointer);
        assert_eq!(history[1].value().unwrap().as_ptr(), next_pointer);
        let empty = HashSet::new();
        assert_eq!(store.get(&key, 1, &empty).unwrap(), Some(vec![0x10, 0x22, 0x33, 0x99]));
        assert!(!store.contains_key(&key, 0, &empty).unwrap());
        let before = read(&wal).unwrap();
        assert!(matches!(
            store.put(key.clone(), vec![1], &tx(0), 3),
            Err(OxidbError::LockConflict { .. })
        ));
        assert_eq!(read(&wal).unwrap(), before);
        store.put(Vec::new(), Vec::new(), &tx(1), 3).unwrap();
        assert_eq!(store.get(&Vec::new(), 1, &empty).unwrap(), Some(Vec::new()));
        store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 4, transaction_id: 1 }).unwrap();
        let before = read(&wal).unwrap();
        assert!(matches!(
            store.put(key.clone(), vec![1], &tx(1), 5),
            Err(OxidbError::Transaction(_))
        ));
        if leased {
            assert!(matches!(
                store.put(key.clone(), vec![1], &tx(2), 4),
                Err(OxidbError::Transaction(_))
            ));
            assert!(matches!(
                store.put(key.clone(), vec![1], &tx(0), 5),
                Err(OxidbError::Transaction(_))
            ));
        }
        assert_eq!(read(&wal).unwrap(), before);
        store.put(key.clone(), vec![0x44], &tx(2), 5).unwrap();
        store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 6, transaction_id: 2 }).unwrap();
        let committed = HashSet::from([1]);
        assert_eq!(store.get(&key, 0, &committed).unwrap(), Some(vec![0x10, 0x22, 0x33, 0x99]));
        let expected = if leased {
            PREFIX.to_owned()
        } else {
            store.put(key.clone(), vec![0x55], &tx(0), 7).unwrap();
            assert_eq!(store.get_cache_entry_for_test(&key).unwrap().len(), 1);
            format!("{PREFIX}{BARRIER}")
        };
        let mut hex = String::new();
        for byte in read(&wal).unwrap() {
            write!(&mut hex, "{byte:02x}").unwrap();
        }
        assert_eq!(hex, expected);
        let expected_value = if leased { vec![0x10, 0x22, 0x33, 0x99] } else { vec![0x55] };
        let crash_path = dir.path().join("crash.db");
        std::fs::copy(&wal, derive_wal_path(&crash_path)).unwrap();
        let recovered = SimpleFileKvStore::new(&crash_path).unwrap();
        assert_eq!(recovered.get(&key, 0, &committed).unwrap(), Some(expected_value.clone()));
        assert_eq!(recovered.get(&Vec::new(), 0, &committed).unwrap(), Some(Vec::new()));
        drop(recovered);
        drop(store);
        let reopened = open();
        assert_eq!(reopened.get(&key, 0, &committed).unwrap(), Some(expected_value));
        assert_eq!(reopened.get(&Vec::new(), 0, &committed).unwrap(), Some(Vec::new()));
    }
}

#[test]
fn owned_put_failed_sync_publishes_neither_vacant_nor_occupied_buffers() {
    use crate::core::storage::engine::lease::WriterLease;
    for leased in [false, true] {
        for occupied in [false, true] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("owned-failure.db");
            let marker = NamedTempFile::new().unwrap();
            let open = || {
                if leased {
                    SimpleFileKvStore::open_wal_only(
                        &path,
                        WriterLease::acquire(marker.reopen().unwrap()).unwrap(),
                    )
                    .unwrap()
                } else {
                    SimpleFileKvStore::new(&path).unwrap()
                }
            };
            let wal = derive_wal_path(&path);
            write(&wal, b"").unwrap();
            let mut store = open();
            let key = b"seed".to_vec();
            let target = if occupied { key.clone() } else { b"vacant".to_vec() };
            let tx = |id| Transaction::new(TransactionId(id));
            store.put(key.clone(), vec![1], &tx(1), 1).unwrap();
            store
                .log_wal_entry(&WalEntry::TransactionCommit { lsn: 2, transaction_id: 1 })
                .unwrap();
            let before = store.get_cache_for_test().clone();
            let stored = store.get_cache_for_test().get_key_value(&key).unwrap();
            let pointers = (stored.0.as_ptr(), stored.1[0].value().unwrap().as_ptr());
            let old_wal = read(&wal).unwrap();
            store.fail_next_wal_sync_for_test();
            assert!(matches!(
                store.put(target.clone(), vec![2; 65536], &tx(2), 3),
                Err(OxidbError::Io(_))
            ));
            assert_eq!(store.get_cache_for_test(), &before);
            let stored = store.get_cache_for_test().get_key_value(&key).unwrap();
            assert_eq!((stored.0.as_ptr(), stored.1[0].value().unwrap().as_ptr()), pointers);
            assert_eq!(store.pending_decisions_for_test(), (0, 0));
            assert!(store.put(key.clone(), vec![3], &tx(3), 4).is_err());
            assert!(store.persist().is_err());
            let uncertain = read(&wal).unwrap();
            assert!(uncertain.starts_with(&old_wal) && uncertain.len() > old_wal.len());
            drop(store);
            assert_eq!(read(&wal).unwrap(), uncertain);
            let recovered = open();
            let committed = HashSet::from([1]);
            assert_eq!(recovered.get(&key, 0, &committed).unwrap(), Some(vec![1]));
            if !occupied {
                assert!(!recovered.contains_key(&target, 0, &committed).unwrap());
            }
            assert_eq!(recovered.recovered_transactions().1, 3);
        }
    }
}
