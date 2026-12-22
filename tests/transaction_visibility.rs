use kleio::core::common::types::TransactionId;
use kleio::core::storage::engine::{implementations::SimpleFileKvStore, traits::KeyValueStore};
use kleio::core::transaction::Transaction;
use std::collections::{BTreeMap, HashSet};

#[test]
fn file_scan_and_lookup_agree_on_creators_and_expirations() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let mut store = SimpleFileKvStore::new(dir.path().join("visibility.db")).expect("open");
    let committed = HashSet::from([1]);
    let kept = b"kept".to_vec();
    let deleted = b"deleted".to_vec();
    let pending = b"pending".to_vec();
    let transaction = |id| Transaction::new(TransactionId(id));
    store.put(kept.clone(), b"persisted".to_vec(), &transaction(1), 1).expect("put");
    store.put(deleted.clone(), b"legacy".to_vec(), &transaction(0), 2).expect("legacy put");
    store.put(pending.clone(), b"own".to_vec(), &transaction(2), 3).expect("pending put");
    assert!(store.delete(&deleted, &transaction(2), 4, &committed).expect("delete"));

    for (reader, expected) in [
        (
            0,
            BTreeMap::from([
                (deleted.clone(), b"legacy".to_vec()),
                (kept.clone(), b"persisted".to_vec()),
            ]),
        ),
        (
            2,
            BTreeMap::from([
                (kept.clone(), b"persisted".to_vec()),
                (pending.clone(), b"own".to_vec()),
            ]),
        ),
        (
            3,
            BTreeMap::from([
                (deleted.clone(), b"legacy".to_vec()),
                (kept.clone(), b"persisted".to_vec()),
            ]),
        ),
    ] {
        let observed: BTreeMap<_, _> =
            store.scan_visible(reader, &committed).expect("scan").into_iter().collect();
        assert_eq!(observed, expected);
        for key in [&kept, &deleted, &pending] {
            assert_eq!(
                store.get(key, reader, &committed).expect("point lookup"),
                expected.get(key).cloned()
            );
            assert_eq!(
                store.borrowed_visible_value(key, reader, &committed).expect("borrowed point"),
                expected.get(key)
            );
        }
    }
}

#[test]
fn providers_without_borrowed_point_capability_fail_explicitly() {
    use kleio::core::storage::engine::implementations::InMemoryKvStore;
    let mut store = InMemoryKvStore::new();
    let key = b"point".to_vec();
    store.put(key.clone(), b"value".to_vec(), &Transaction::new(TransactionId(0)), 0).unwrap();
    let committed = HashSet::new();
    assert_eq!(store.get(&key, 0, &committed).unwrap(), Some(b"value".to_vec()));
    assert!(matches!(
        store.borrowed_visible_value(&key, 0, &committed),
        Err(kleio::OxidbError::NotImplemented { .. })
    ));
}
