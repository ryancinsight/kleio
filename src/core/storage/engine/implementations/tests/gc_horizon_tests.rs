use crate::core::common::types::TransactionId;
use crate::core::storage::engine::{
    implementations::{InMemoryKvStore, SimpleFileKvStore},
    traits::{GcHorizon, KeyValueStore, RowEvent},
    wal::WalEntry,
};
use crate::core::transaction::Transaction;
use std::collections::HashSet;

fn retained(versions: Option<&Vec<RowEvent<Vec<u8>>>>) -> (usize, usize) {
    versions.map_or((0, 0), |versions| {
        (versions.len(), versions.iter().filter_map(RowEvent::value).map(Vec::capacity).sum())
    })
}

fn qualify<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    mut store: S,
    retained: impl Fn(&S, &Vec<u8>) -> (usize, usize),
    unchanged_storage: impl Fn(&S),
) {
    let key = b"row".to_vec();
    let payload = vec![37; 65536];
    let tx = |id| Transaction::new(TransactionId(id));
    let frozen = HashSet::new();
    let committed = HashSet::from([1]);
    store.put(key.clone(), payload.clone(), &tx(0), 1).unwrap();
    assert!(store.delete(&key, &tx(1), 2, &frozen).unwrap());
    assert_eq!(store.get(&key, 2, &frozen).unwrap(), Some(payload.clone()));
    // A falsely reported commit is not a durable/in-memory terminal marker.
    store.gc(GcHorizon::Quiescent, &committed).unwrap();
    assert_eq!(retained(&store, &key), (2, 65536));
    assert_eq!(store.get(&key, 2, &frozen).unwrap(), Some(payload.clone()));
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 3, transaction_id: 1 }).unwrap();

    unchanged_storage(&store);
    assert_eq!(store.get(&key, 2, &frozen).unwrap(), Some(payload.clone()));
    assert!(store.contains_key(&key, 2, &frozen).unwrap());
    assert_eq!(store.scan_visible(2, &frozen).unwrap(), vec![(key.clone(), payload.clone())]);
    assert_eq!(store.get(&key, 0, &committed).unwrap(), None);
    store.gc(GcHorizon::ReadersMayBeActive, &committed).unwrap();
    assert_eq!(retained(&store, &key), (2, 65536));
    assert_eq!(store.get(&key, 2, &frozen).unwrap(), Some(payload.clone()));
    assert_eq!(store.scan_visible(2, &frozen).unwrap(), vec![(key.clone(), payload.clone())]);
    unchanged_storage(&store);

    // Reader 2 has released its snapshot. An incomplete supplied commit set
    // is still insufficient to reclaim, even when the caller is idle.
    store.gc(GcHorizon::Quiescent, &frozen).unwrap();
    assert_eq!(retained(&store, &key), (2, 65536));
    store.gc(GcHorizon::Quiescent, &committed).unwrap();
    assert_eq!(retained(&store, &key), (0, 0));
    assert_eq!(store.get(&key, 0, &committed).unwrap(), None);
    unchanged_storage(&store);

    // An unresolved creator and its same-tx supersession must survive GC
    // until its actual terminal marker, irrespective of a supplied ID set.
    store.put(key.clone(), payload.clone(), &tx(3), 4).unwrap();
    store.put(key.clone(), vec![4; 65536], &tx(3), 5).unwrap();
    let lied = HashSet::from([1, 3]);
    store.gc(GcHorizon::Quiescent, &lied).unwrap();
    assert_eq!(retained(&store, &key), (2, 131072));
    assert_eq!(store.get(&key, 3, &committed).unwrap(), Some(vec![4; 65536]));
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 6, transaction_id: 3 }).unwrap();
    assert_eq!(retained(&store, &key), (0, 0));

    store.put(key.clone(), payload.clone(), &tx(4), 7).unwrap();
    store.put(key.clone(), vec![5; 65536], &tx(4), 8).unwrap();
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 9, transaction_id: 4 }).unwrap();
    let current = HashSet::from([1, 4]);
    // Earlier events from the same committed creator are universally masked.
    store.gc(GcHorizon::ReadersMayBeActive, &current).unwrap();
    assert_eq!(retained(&store, &key), (1, 65536));
    assert_eq!(store.get(&key, 0, &current).unwrap(), Some(vec![5; 65536]));
    assert_eq!(store.get(&key, 0, &committed).unwrap(), None);
    assert!(store.delete(&key, &tx(5), 10, &current).unwrap());
    store.gc(GcHorizon::ReadersMayBeActive, &current).unwrap();
    assert_eq!(retained(&store, &key), (2, 65536));
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 11, transaction_id: 5 }).unwrap();
    assert_eq!(store.get(&key, 0, &current).unwrap(), Some(vec![5; 65536]));

    // An expired transaction-zero version is universally invisible at the
    // same key, even when earlier readers are admitted.
    let zero = b"zero".to_vec();
    store.put(zero.clone(), vec![6; 65536], &tx(0), 12).unwrap();
    store.put(zero.clone(), vec![7; 65536], &tx(0), 13).unwrap();
    store.gc(GcHorizon::ReadersMayBeActive, &current).unwrap();
    assert_eq!(retained(&store, &zero), (1, 65536));
    assert_eq!(store.get(&zero, 0, &frozen).unwrap(), Some(vec![7; 65536]));
}

#[test]
fn file_gc_horizon_preserves_frozen_reader_and_requires_authoritative_decisions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gc-horizon.db");
    let wal = dir.path().join("gc-horizon.db.wal");
    let store = SimpleFileKvStore::new(&path).unwrap();
    let bytes = std::cell::OnceCell::new();
    qualify(
        store,
        |store, key| retained(store.get_cache_entry_for_test(key)),
        |_| {
            let observed = std::fs::read(&wal).unwrap();
            assert_eq!(&observed, bytes.get_or_init(|| observed.clone()));
            assert!(!path.exists(), "GC must not write a checkpoint");
        },
    );
}

#[test]
fn memory_gc_horizon_preserves_frozen_reader_and_requires_authoritative_decisions() {
    qualify(InMemoryKvStore::new(), |store, key| retained(store.data.get(key)), |_| {});
}

#[test]
fn memory_quiescent_gc_compacts_terminal_history_restored_by_interleaved_rollback() {
    let mut store = InMemoryKvStore::new();
    let key = b"row".to_vec();
    let tx = |id| Transaction::new(TransactionId(id));
    let frozen = HashSet::new();
    let current = HashSet::from([2]);
    store.put(key.clone(), b"A".to_vec(), &tx(0), 1).unwrap();
    store.put(key.clone(), b"B".to_vec(), &tx(1), 2).unwrap();
    store.put(key.clone(), b"C".to_vec(), &tx(2), 3).unwrap();
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 4, transaction_id: 1 }).unwrap();
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 5, transaction_id: 2 }).unwrap();
    assert_eq!(store.data[&key].len(), 2);
    assert!(store.data[&key].iter().all(|event| event.value().is_some()));
    store.gc(GcHorizon::ReadersMayBeActive, &current).unwrap();
    assert_eq!(store.get(&key, 3, &frozen).unwrap(), Some(b"A".to_vec()));
    assert_eq!(store.get(&key, 0, &current).unwrap(), Some(b"C".to_vec()));
    assert_eq!(store.data[&key].len(), 2);
    // A truthful but incomplete commit set cannot authorize removal.
    store.gc(GcHorizon::Quiescent, &frozen).unwrap();
    assert_eq!(store.data[&key].len(), 2);
    store.gc(GcHorizon::Quiescent, &current).unwrap();
    assert_eq!(store.data[&key].len(), 1);
    assert_eq!(store.get(&key, 3, &HashSet::from([2, 4])).unwrap(), Some(b"C".to_vec()));
}
