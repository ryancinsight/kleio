use kleio::core::common::types::{Lsn, TransactionId};
use kleio::core::storage::engine::{
    implementations::{InMemoryKvStore, SimpleFileKvStore},
    traits::{GcHorizon, KeyValueStore},
    wal::WalEntry,
};
use kleio::core::transaction::Transaction;
use kleio::OxidbError;
use std::collections::{BTreeMap, HashSet};

#[test]
fn file_scan_and_lookup_agree_on_ordered_row_events() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let mut store = SimpleFileKvStore::new(dir.path().join("visibility.db")).expect("open");
    let committed = HashSet::from([1]);
    let kept = b"kept".to_vec();
    let deleted = b"deleted".to_vec();
    let pending = b"pending".to_vec();
    let transaction = |id| Transaction::new(TransactionId(id));
    store.put(kept.clone(), b"persisted".to_vec(), &transaction(1), 1).expect("put");
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 1, transaction_id: 1 }).unwrap();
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

// An owned-only provider deliberately does not opt in to borrowed access.
// The real volatile engine now supports it; keep exercising the trait default.
struct OwnedOnlyProvider(InMemoryKvStore);

impl KeyValueStore<Vec<u8>, Vec<u8>> for OwnedOnlyProvider {
    fn put(
        &mut self,
        k: Vec<u8>,
        v: Vec<u8>,
        tx: &Transaction,
        lsn: Lsn,
    ) -> Result<(), OxidbError> {
        self.0.put(k, v, tx, lsn)
    }
    fn get(
        &self,
        k: &Vec<u8>,
        id: u64,
        committed: &HashSet<u64>,
    ) -> Result<Option<Vec<u8>>, OxidbError> {
        self.0.get(k, id, committed)
    }
    fn delete(
        &mut self,
        k: &Vec<u8>,
        tx: &Transaction,
        lsn: Lsn,
        committed: &HashSet<u64>,
    ) -> Result<bool, OxidbError> {
        self.0.delete(k, tx, lsn, committed)
    }
    fn contains_key(
        &self,
        k: &Vec<u8>,
        id: u64,
        committed: &HashSet<u64>,
    ) -> Result<bool, OxidbError> {
        self.0.contains_key(k, id, committed)
    }
    fn log_wal_entry(&mut self, entry: &WalEntry) -> Result<(), OxidbError> {
        self.0.log_wal_entry(entry)
    }
    fn gc(&mut self, horizon: GcHorizon, committed: &HashSet<u64>) -> Result<(), OxidbError> {
        self.0.gc(horizon, committed)
    }
    fn scan(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>, OxidbError> {
        self.0.scan()
    }
    fn get_schema(
        &self,
        k: &Vec<u8>,
        id: u64,
        committed: &HashSet<u64>,
    ) -> Result<Option<kleio::core::types::schema::Schema>, OxidbError> {
        self.0.get_schema(k, id, committed)
    }
}

#[test]
fn providers_without_borrowed_point_capability_fail_explicitly() {
    let mut store = OwnedOnlyProvider(InMemoryKvStore::new());
    let key = b"point".to_vec();
    store.put(key.clone(), b"value".to_vec(), &Transaction::new(TransactionId(0)), 0).unwrap();
    let committed = HashSet::new();
    assert_eq!(store.get(&key, 0, &committed).unwrap(), Some(b"value".to_vec()));
    assert!(matches!(
        store.borrowed_visible_value(&key, 0, &committed),
        Err(kleio::OxidbError::NotImplemented { .. })
    ));
    assert!(matches!(
        store.borrowed_visible_rows(0, &committed),
        Err(kleio::OxidbError::NotImplemented { .. })
    ));
    assert_eq!(
        store.0.borrowed_visible_value(&key, 0, &committed).unwrap(),
        Some(&b"value".to_vec())
    );
}
