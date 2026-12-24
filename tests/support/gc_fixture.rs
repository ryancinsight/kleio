//! Identical synthetic real-store fixture for separately measured timing and
//! attempted allocation comparisons. Setup and WAL replay are not timed.
use kleio::core::common::traits::DataSerializer;
use kleio::core::common::types::TransactionId;
use kleio::core::storage::engine::{
    implementations::{InMemoryKvStore, SimpleFileKvStore},
    traits::KeyValueStore,
    wal::WalEntry,
};
use kleio::core::transaction::Transaction;
use std::{collections::HashSet, io::Write, path::Path};

pub const ROWS: usize = 512;
pub const VALUE_BYTES: usize = 4096;
pub fn key(id: usize) -> Vec<u8> {
    id.to_le_bytes().to_vec()
}
pub fn committed_ids(distinct: bool) -> HashSet<u64> {
    if distinct {
        (1..=ROWS as u64 / 2).collect()
    } else {
        HashSet::from([1])
    }
}

pub fn memory(distinct: bool) -> InMemoryKvStore {
    let mut store = InMemoryKvStore::new();
    let creator = Transaction::new(TransactionId(0));
    let frozen = HashSet::new();
    for id in 0..ROWS {
        store.put(key(id), vec![37; VALUE_BYTES], &creator, id as u64 + 1).unwrap();
    }
    for id in 0..ROWS / 2 {
        let transaction_id = if distinct { id as u64 + 1 } else { 1 };
        let lsn = (ROWS + 2 * id) as u64 + 1;
        let deleter = Transaction::new(TransactionId(transaction_id));
        store.delete(&key(id), &deleter, lsn, &frozen).unwrap();
        if distinct {
            store
                .log_wal_entry(&WalEntry::TransactionCommit { lsn: lsn + 1, transaction_id })
                .unwrap();
        }
    }
    if !distinct {
        store
            .log_wal_entry(&WalEntry::TransactionCommit {
                lsn: (2 * ROWS) as u64 + 1,
                transaction_id: 1,
            })
            .unwrap();
    }
    store
}

pub fn file(path: &Path, distinct: bool) -> SimpleFileKvStore {
    // A chronological, valid WAL generated through the production serializer.
    // Sync the complete fixture once; every measured store uses real recovery.
    let mut writer =
        std::io::BufWriter::new(std::fs::File::create(path.with_extension("db.wal")).unwrap());
    for id in 0..ROWS {
        WalEntry::serialize(
            &WalEntry::Put {
                lsn: id as u64 + 1,
                transaction_id: 0,
                key: key(id),
                value: vec![37; VALUE_BYTES],
            },
            &mut writer,
        )
        .unwrap();
    }
    for id in 0..ROWS / 2 {
        let transaction_id = if distinct { id as u64 + 1 } else { 1 };
        let lsn = (ROWS + 2 * id) as u64 + 1;
        WalEntry::serialize(&WalEntry::Delete { lsn, transaction_id, key: key(id) }, &mut writer)
            .unwrap();
        if distinct {
            WalEntry::serialize(
                &WalEntry::TransactionCommit { lsn: lsn + 1, transaction_id },
                &mut writer,
            )
            .unwrap();
        }
    }
    if !distinct {
        WalEntry::serialize(
            &WalEntry::TransactionCommit { lsn: (2 * ROWS) as u64 + 1, transaction_id: 1 },
            &mut writer,
        )
        .unwrap();
    }
    writer.flush().unwrap();
    writer.get_ref().sync_all().unwrap();
    drop(writer);
    SimpleFileKvStore::new(path).unwrap()
}

pub fn verify<S: KeyValueStore<Vec<u8>, Vec<u8>>>(store: &S, active: bool, distinct: bool) {
    let current = committed_ids(distinct);
    let frozen = HashSet::new();
    for id in [0, ROWS / 2 - 1, ROWS / 2, ROWS - 1] {
        let row = key(id);
        assert_eq!(store.contains_key(&row, 0, &current).unwrap(), id >= ROWS / 2);
        if active {
            assert!(store.contains_key(&row, ROWS as u64 + 1, &frozen).unwrap());
        }
    }
}
