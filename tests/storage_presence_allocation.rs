#![cfg(not(target_arch = "wasm32"))]

#[path = "support/thread_alloc.rs"]
mod thread_alloc;
use kleio::core::common::types::TransactionId;
use kleio::core::storage::engine::{
    implementations::{InMemoryKvStore, SimpleFileKvStore},
    traits::KeyValueStore,
    wal::WalEntry,
};
use kleio::core::transaction::Transaction;
use std::{collections::HashSet, hint::black_box};

fn verify<S: KeyValueStore<Vec<u8>, Vec<u8>>>(mut store: S) {
    let own = b"own".to_vec();
    let deleted = b"deleted".to_vec();
    let empty = Vec::new();
    let missing = b"missing".to_vec();
    let large = vec![37; 65536];
    let new = |id| Transaction::new(TransactionId(id));
    let mut committed = HashSet::new();
    store.put(deleted.clone(), large.clone(), &new(0), 1).unwrap();
    store.put(empty.clone(), Vec::new(), &new(0), 2).unwrap();
    store.put(own.clone(), large.clone(), &new(1), 3).unwrap();

    fn check<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
        store: &S,
        key: &Vec<u8>,
        reader: u64,
        committed: &HashSet<u64>,
        expected: bool,
    ) {
        assert_eq!(store.get(key, reader, committed).unwrap().is_some(), expected);
        let (found, budget) = thread_alloc::measure(|| {
            let mut count = 0;
            for _ in 0..64 {
                count += usize::from(black_box(
                    store
                        .contains_key(black_box(key), black_box(reader), black_box(committed))
                        .unwrap(),
                ));
            }
            count
        });
        assert_eq!(found, if expected { 64 } else { 0 });
        assert_eq!(budget, (0, 0), "reader {reader}, key {key:?}");
    }
    let (_, positive) = thread_alloc::measure(|| black_box(vec![37u8; 1024]));
    assert_eq!(positive, (1, 1024));

    check(&store, &own, 0, &committed, false);
    check(&store, &own, 1, &committed, true);
    check(&store, &own, 2, &committed, false);
    check(&store, &deleted, 2, &committed, true);
    check(&store, &empty, 2, &committed, true);
    check(&store, &missing, 2, &committed, false);
    store.log_wal_entry(&WalEntry::TransactionCommit { transaction_id: 1, lsn: 4 }).unwrap();
    committed.insert(1);
    check(&store, &own, 2, &committed, true);
    assert!(store.delete(&deleted, &new(2), 5, &committed).unwrap());
    check(&store, &deleted, 2, &committed, false);
    check(&store, &deleted, 3, &committed, true);
    store.log_wal_entry(&WalEntry::TransactionRollback { transaction_id: 2, lsn: 6 }).unwrap();
    check(&store, &deleted, 3, &committed, true);
    assert!(store.delete(&deleted, &new(3), 7, &committed).unwrap());
    store.log_wal_entry(&WalEntry::TransactionCommit { transaction_id: 3, lsn: 8 }).unwrap();
    committed.insert(3);
    check(&store, &deleted, 4, &committed, false);
    assert_eq!(store.get(&own, 4, &committed).unwrap(), Some(large));
}

#[test]
fn in_memory_presence_uses_no_payload_allocation() {
    verify(InMemoryKvStore::new());
}

#[test]
fn file_presence_uses_no_payload_allocation() {
    let dir = tempfile::tempdir().unwrap();
    verify(SimpleFileKvStore::new(dir.path().join("presence.db")).unwrap());
}
