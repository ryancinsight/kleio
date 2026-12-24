#![cfg(not(target_arch = "wasm32"))]

use kleio::core::common::types::TransactionId;
use kleio::core::storage::engine::{
    implementations::{InMemoryKvStore, SimpleFileKvStore},
    traits::KeyValueStore,
    wal::WalEntry,
};
use kleio::core::transaction::Transaction;
use std::{collections::HashSet, hint::black_box, time::Instant};

// Uninstrumented process timing: allocator from the normal library build.
fn run<S: KeyValueStore<Vec<u8>, Vec<u8>>>(backend: &str, mut store: S) {
    let tx = |id| Transaction::new(TransactionId(id));
    let small = b"small".to_vec();
    let large = b"large".to_vec();
    let empty = b"empty".to_vec();
    let invisible = b"invisible".to_vec();
    let missing = b"missing".to_vec();
    let committed = HashSet::new();
    for (lsn, (key, len, id)) in
        [(&small, 64, 0), (&large, 65536, 0), (&empty, 0, 0), (&invisible, 65536, 1)]
            .into_iter()
            .enumerate()
    {
        store.put(key.clone(), vec![37; len], &tx(id), (lsn + 1) as u64).unwrap();
    }
    for (case, key, count, expected) in [
        ("small", &small, 200000, true),
        ("large", &large, 50000, true),
        ("empty", &empty, 200000, true),
        ("missing", &missing, 200000, false),
        ("invisible", &invisible, 200000, false),
    ] {
        for _ in 0..128 {
            assert_eq!(
                black_box(store.contains_key(black_box(key), 0, &committed).unwrap()),
                expected
            );
        }
        let start = Instant::now();
        let mut found = 0;
        for _ in 0..count {
            found += usize::from(black_box(
                store.contains_key(black_box(key), black_box(0), black_box(&committed)).unwrap(),
            ));
        }
        let ns = start.elapsed().as_nanos();
        assert_eq!(found, if expected { count } else { 0 });
        println!("KLEIO_PRESENCE,{backend},{case},{count},{ns}");
    }
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 5, transaction_id: 1 }).unwrap();
}

#[test]
#[ignore = "manual same-runner release comparison"]
fn presence_timing() {
    run("memory", InMemoryKvStore::new());
    let dir = tempfile::tempdir().unwrap();
    run("file", SimpleFileKvStore::new(dir.path().join("presence.db")).unwrap());
}
