#![cfg(not(target_arch = "wasm32"))]
#[path = "support/owned_wal_put_fixture.rs"]
mod fixture;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;
use kleio::core::{
    common::types::TransactionId,
    storage::engine::{
        implementations::SimpleFileKvStore,
        traits::KeyValueStore,
        wal::{WalEntry, WalWriter},
    },
    transaction::Transaction,
};
use std::hint::black_box;

#[test]
fn warm_owned_put_allocates_only_its_physical_wal() {
    let dir = tempfile::tempdir().unwrap();
    let tx = Transaction::new(TransactionId(0));
    let mut store = SimpleFileKvStore::new(dir.path().join("own.db")).unwrap();
    let writer = WalWriter::new(&dir.path().join("ref.db"));
    writer
        .log_entry(&WalEntry::Put { lsn: 0, transaction_id: 0, key: vec![], value: vec![] })
        .unwrap();
    let (_, positive) = thread_alloc::measure(|| black_box(vec![0u8; 1024]));
    assert_eq!(positive, (1, 1024));
    for (i, (key_len, value_len)) in [(256, 65536), (0, 0), (256, 64)].into_iter().enumerate() {
        let key = vec![0x37; key_len];
        let value = vec![0x73; value_len];
        let lsn = 2 * i as u64 + 1;
        store.put(key.clone(), vec![], &tx, lsn).unwrap();
        // The map key and one-event vector are already allocated. Each tx0
        // replacement clears without reallocating; direct WAL work is identical.
        let reference = WalEntry::Put {
            lsn: lsn + 1,
            transaction_id: 0,
            key: key.clone(),
            value: value.clone(),
        };
        let ((), wal) = thread_alloc::measure(|| writer.log_entry(&reference).unwrap());
        let ((), actual) = thread_alloc::measure(|| {
            store.put(black_box(key), black_box(value), &tx, lsn + 1).unwrap()
        });
        assert_eq!(
            actual, wal,
            "key {key_len}, value {value_len}: actual vs direct serialized WAL"
        );
    }
}

#[test]
#[ignore = "manual release allocation comparison against the integrated predecessor"]
fn owned_put_allocation_measure() {
    for value_bytes in [64, 65536] {
        for unique in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = SimpleFileKvStore::new(dir.path().join("owned.db")).unwrap();
            let inputs = fixture::inputs(unique, value_bytes);
            let ((), counts) = thread_alloc::measure(|| fixture::write(&mut store, inputs));
            fixture::verify(&mut store, unique, value_bytes);
            println!(
                "OWNED_ALLOC,{unique},{value_bytes},{},{},{}",
                fixture::WRITES,
                counts.0,
                counts.1
            );
        }
    }
}

#[test]
fn warmed_append_requests_one_exact_frame_per_record() {
    let dir = tempfile::tempdir().unwrap();
    let writer = WalWriter::new(&dir.path().join("frames.db"));
    writer.log_entry(&WalEntry::TransactionRollback { lsn: 1, transaction_id: 1 }).unwrap();
    for (entry, bytes) in [
        (WalEntry::Put { lsn: 2, transaction_id: 2, key: vec![1; 15], value: vec![3; 48] }, 100),
        (WalEntry::Put { lsn: 3, transaction_id: 2, key: vec![], value: vec![0; 65536] }, 65573),
        (WalEntry::Delete { lsn: 4, transaction_id: 2, key: vec![1; 15] }, 44),
        (WalEntry::TransactionCommit { lsn: 5, transaction_id: 2 }, 21),
        (WalEntry::TransactionRollback { lsn: 6, transaction_id: 3 }, 21),
    ] {
        let (_, requests) = thread_alloc::measure(|| writer.log_entry(&entry).unwrap());
        assert_eq!(requests, (1, bytes));
    }
}
