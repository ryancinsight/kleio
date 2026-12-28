use crate::core::common::{types::TransactionId, OxidbError};
use crate::core::storage::engine::{
    implementations::{InMemoryKvStore, SimpleFileKvStore},
    traits::{GcHorizon, KeyValueStore, RowEvent},
    wal::WalEntry,
};
use crate::core::transaction::Transaction;
use std::collections::{BTreeMap, HashSet};

fn tx(id: u64) -> Transaction {
    Transaction::new(TransactionId(id))
}

type Event = (u64, Option<Vec<u8>>);

// Independent forward-fold oracle; it intentionally stores even no-op
// tombstones and does not perform the engine's GC or reversed lookup.
#[derive(Clone, Default)]
struct Oracle {
    events: BTreeMap<Vec<u8>, Vec<Event>>,
    committed: HashSet<u64>,
}

impl Oracle {
    fn apply(&mut self, key: &[u8], id: u64, value: Option<Vec<u8>>) {
        let events = self.events.entry(key.to_vec()).or_default();
        if id == 0 {
            events.clear();
        }
        events.push((id, value));
    }

    fn abort(&mut self, id: u64) {
        for events in self.events.values_mut() {
            events.retain(|(creator, _)| *creator != id);
        }
    }

    fn get(&self, key: &[u8], own: u64, included: &HashSet<u64>) -> Option<Vec<u8>> {
        let mut visible = None;
        if let Some(events) = self.events.get(key) {
            for (id, change) in events {
                if *id == 0 || *id == own || included.contains(id) {
                    visible = change.clone();
                }
            }
        }
        visible
    }

    fn discard_undecided(&mut self) {
        for events in self.events.values_mut() {
            events.retain(|(id, _)| *id == 0 || self.committed.contains(id));
        }
    }

    fn qualify<S: KeyValueStore<Vec<u8>, Vec<u8>>>(&self, store: &S, own: u64) {
        let ids: Vec<_> = self.committed.iter().copied().collect();
        for subset in 0..(1_usize << ids.len()) {
            let included: HashSet<_> = ids
                .iter()
                .enumerate()
                .filter_map(|(i, id)| (subset & (1 << i) != 0).then_some(*id))
                .collect();
            let mut expected = BTreeMap::new();
            for key in self.events.keys() {
                let value = self.get(key, own, &included);
                assert_eq!(
                    store.get(key, own, &included).unwrap(),
                    value,
                    "own={own}, ids={included:?}, key={key:?}"
                );
                assert_eq!(store.contains_key(key, own, &included).unwrap(), value.is_some());
                assert_eq!(
                    store.borrowed_visible_value(key, own, &included).unwrap(),
                    value.as_ref()
                );
                if let Some(value) = value {
                    expected.insert(key.clone(), value);
                }
            }
            let actual: BTreeMap<_, _> =
                store.scan_visible(own, &included).unwrap().into_iter().collect();
            assert_eq!(actual, expected);
            let borrowed: BTreeMap<_, _> = store
                .borrowed_visible_rows(own, &included)
                .unwrap()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert_eq!(borrowed, expected);
        }
    }
}

fn put<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    store: &mut S,
    oracle: &mut Oracle,
    key: &[u8],
    id: u64,
    lsn: u64,
    value: &[u8],
) {
    store.put(key.to_vec(), value.to_vec(), &tx(id), lsn).unwrap();
    oracle.apply(key, id, Some(value.to_vec()));
}
fn delete<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    store: &mut S,
    oracle: &mut Oracle,
    key: &[u8],
    id: u64,
    lsn: u64,
) {
    let was_present = oracle.get(key, id, &oracle.committed).is_some();
    assert_eq!(store.delete(&key.to_vec(), &tx(id), lsn, &oracle.committed).unwrap(), was_present);
    oracle.apply(key, id, None);
}
fn commit<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    store: &mut S,
    oracle: &mut Oracle,
    id: u64,
    lsn: u64,
) {
    store.log_wal_entry(&WalEntry::TransactionCommit { lsn, transaction_id: id }).unwrap();
    oracle.committed.insert(id);
}
fn rollback<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
    store: &mut S,
    oracle: &mut Oracle,
    id: u64,
    lsn: u64,
) {
    store.log_wal_entry(&WalEntry::TransactionRollback { lsn, transaction_id: id }).unwrap();
    oracle.abort(id);
}

fn exercise<S: KeyValueStore<Vec<u8>, Vec<u8>>>(store: &mut S) -> Oracle {
    let mut model = Oracle::default();
    let key = b"row";
    put(store, &mut model, key, 0, 90, b"A");
    put(store, &mut model, key, 10, 3, b"pending");
    put(store, &mut model, key, 3, 2, b"");
    commit(store, &mut model, 3, 1);
    put(store, &mut model, key, 10, 8, b"replacement");
    model.qualify(store, 0);
    model.qualify(store, 10);
    // Supplied IDs cannot give a foreign pending writer a physical decision.
    assert!(matches!(
        store.delete(&key.to_vec(), &tx(4), 6, &HashSet::from([3, 10])),
        Err(OxidbError::LockConflict { .. })
    ));
    assert!(matches!(
        store.delete(&key.to_vec(), &tx(0), 6, &HashSet::from([3, 10])),
        Err(OxidbError::LockConflict { .. })
    ));
    rollback(store, &mut model, 10, 1);
    model.qualify(store, 0);
    assert_eq!(store.get(&key.to_vec(), 0, &HashSet::from([3])).unwrap(), Some(vec![]));
    // The visible delete masks *all* earlier values for raw nonprefix {8}.
    delete(store, &mut model, key, 8, 7);
    commit(store, &mut model, 8, 5);
    model.qualify(store, 0);
    // A stale, incomplete row decision view is not qualified for mutation.
    assert!(matches!(
        store.delete(&key.to_vec(), &tx(9), 6, &HashSet::from([8])),
        Err(OxidbError::LockConflict { .. })
    ));
    // Current row absent but retained history: a second tombstone must mask
    // A even for the nonprefix set {5}.
    delete(store, &mut model, key, 5, 2);
    commit(store, &mut model, 5, 2);
    model.qualify(store, 0);
    put(store, &mut model, key, 12, 3, b"later");
    commit(store, &mut model, 12, 3);
    delete(store, &mut model, key, 14, 1);
    put(store, &mut model, key, 14, 1, b"");
    model.qualify(store, 14);
    rollback(store, &mut model, 14, 1);
    model.qualify(store, 0);

    // Nothing existed before this pending no-history DELETE. A subsequent
    // unconditional PUT is later in append order regardless of ID or LSN.
    let never = b"never";
    delete(store, &mut model, never, 20, 5);
    put(store, &mut model, never, 0, 1, b"");
    commit(store, &mut model, 20, 0);
    put(store, &mut model, never, 21, 1, b"later-empty");
    commit(store, &mut model, 21, 0);
    // A transaction-zero deletion hides all prior commits for all subsets.
    let barrier = b"barrier";
    put(store, &mut model, barrier, 22, 2, b"old");
    commit(store, &mut model, 22, 4);
    put(store, &mut model, barrier, 0, 1, b"new");
    delete(store, &mut model, barrier, 0, 1);
    model.qualify(store, 0);
    store.gc(GcHorizon::ReadersMayBeActive, &model.committed).unwrap();
    model.qualify(store, 0);
    // Aborted and committed transaction IDs cannot be reused for mutations.
    assert!(store.put(key.to_vec(), b"bad".to_vec(), &tx(10), 1).is_err());
    assert!(store.delete(&key.to_vec(), &tx(12), 1, &model.committed).is_err());
    model.qualify(store, 0);
    model
}

#[test]
fn forward_fold_powerset_matches_volatile_and_file_live_and_wal_only_replay() {
    let mut memory = InMemoryKvStore::new();
    let model = exercise(&mut memory);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.db");
    let mut file = SimpleFileKvStore::new(&path).unwrap();
    let model_file = exercise(&mut file);
    model.qualify(&file, 0);
    model_file.qualify(&memory, 0);
    let crash = dir.path().join("events-crash.db");
    std::fs::copy(path.with_extension("db.wal"), crash.with_extension("db.wal")).unwrap();
    let mut recovered = SimpleFileKvStore::new(&crash).unwrap();
    model.qualify(&recovered, 0);
    recovered.gc(GcHorizon::ReadersMayBeActive, &model.committed).unwrap();
    model.qualify(&recovered, 0);
    // Pending own value is visible live but cannot publish through recovery.
    let key = b"row";
    let mut pending_model = model_file.clone();
    put(&mut file, &mut pending_model, key, 27, 1, b"undecided");
    pending_model.qualify(&file, 27);
    assert_eq!(file.get(&key.to_vec(), 27, &model.committed).unwrap(), Some(b"undecided".to_vec()));
    let pending = dir.path().join("events-pending.db");
    std::fs::copy(path.with_extension("db.wal"), pending.with_extension("db.wal")).unwrap();
    let recovered_pending = SimpleFileKvStore::new(&pending).unwrap();
    pending_model.discard_undecided();
    pending_model.qualify(&recovered_pending, 27);
    file.log_wal_entry(&WalEntry::TransactionRollback { lsn: 0, transaction_id: 27 }).unwrap();
    file.persist().unwrap();
    drop(file);
    let reopened = SimpleFileKvStore::new(&path).unwrap();
    for key in model.events.keys() {
        assert_eq!(
            reopened.get(key, 0, &HashSet::new()).unwrap(),
            model.get(key, 0, &model.committed)
        );
    }
}

#[test]
fn quiescent_absent_row_then_no_history_delete_remains_absent_across_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("quiescent.db");
    let mut file = SimpleFileKvStore::new(&path).unwrap();
    let mut memory = InMemoryKvStore::new();
    let mut model_file = Oracle::default();
    let mut model_memory = Oracle::default();
    let key = b"row";
    fn run<S: KeyValueStore<Vec<u8>, Vec<u8>>>(store: &mut S, model: &mut Oracle, key: &[u8]) {
        put(store, model, key, 0, 1, b"value");
        delete(store, model, key, 1, 2);
        commit(store, model, 1, 3);
        store.gc(GcHorizon::Quiescent, &model.committed).unwrap();
        assert!(!store.contains_key(&key.to_vec(), 0, &model.committed).unwrap());
        delete(store, model, key, 2, 4);
        commit(store, model, 2, 5);
        assert!(!store.contains_key(&key.to_vec(), 0, &model.committed).unwrap());
        put(store, model, key, 3, 6, b"");
        commit(store, model, 3, 7);
        assert_eq!(store.get(&key.to_vec(), 0, &model.committed).unwrap(), Some(vec![]));
    }
    run(&mut file, &mut model_file, key);
    run(&mut memory, &mut model_memory, key);
    assert_eq!(file.get_cache_entry_for_test(&key.to_vec()).unwrap(), &[RowEvent::put(3, vec![])]);
    assert_eq!(memory.data[&key.to_vec()], [RowEvent::put(3, vec![])]);
    let crash = dir.path().join("quiescent-crash.db");
    std::fs::copy(path.with_extension("db.wal"), crash.with_extension("db.wal")).unwrap();
    let recovered = SimpleFileKvStore::new(&crash).unwrap();
    // Old views after the live quiescent collection are not eligible, but
    // the retained WAL still permits their coherent interpretation on reopen.
    model_file.qualify(&recovered, 0);
    assert_eq!(recovered.get(&key.to_vec(), 0, &model_file.committed).unwrap(), Some(vec![]));
}

#[test]
fn no_history_delete_logs_record_without_materializing_and_failed_mutation_is_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absent.db");
    let wal = path.with_extension("db.wal");
    let key = b"absent".to_vec();
    let mut file = SimpleFileKvStore::new(&path).unwrap();
    assert!(!file.delete(&key, &tx(1), 5, &HashSet::new()).unwrap());
    assert!(file.get_cache_entry_for_test(&key).is_none());
    assert!(std::fs::metadata(&wal).unwrap().len() > 0);
    file.log_wal_entry(&WalEntry::TransactionCommit { lsn: 3, transaction_id: 1 }).unwrap();
    file.put(key.clone(), vec![], &tx(2), 2).unwrap();
    let before = std::fs::read(&wal).unwrap();
    let cache_before = file.get_cache_entry_for_test(&key).unwrap().clone();
    assert!(matches!(
        file.delete(&key, &tx(3), 4, &HashSet::from([1, 2])),
        Err(OxidbError::LockConflict { .. })
    ));
    assert_eq!(std::fs::read(&wal).unwrap(), before);
    assert_eq!(file.get_cache_entry_for_test(&key).unwrap(), &cache_before);
    file.log_wal_entry(&WalEntry::TransactionCommit { lsn: 1, transaction_id: 2 }).unwrap();
    let before = std::fs::read(&wal).unwrap();
    let saved = dir.path().join("saved.wal");
    file.close_wal_handle_for_test();
    std::fs::rename(&wal, &saved).unwrap();
    std::fs::create_dir(&wal).unwrap();
    assert!(matches!(file.delete(&key, &tx(3), 4, &HashSet::from([1, 2])), Err(OxidbError::Io(_))));
    assert_eq!(file.get_cache_entry_for_test(&key).unwrap(), &cache_before);
    std::fs::remove_dir(&wal).unwrap();
    std::fs::rename(&saved, &wal).unwrap();
    assert_eq!(std::fs::read(&wal).unwrap(), before);
    drop(file);
    let recovered = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(recovered.get(&key, 0, &HashSet::from([1, 2])).unwrap(), Some(vec![]));
    assert_eq!(recovered.get(&key, 0, &HashSet::from([1])).unwrap(), None);
}

#[test]
fn active_gc_removes_same_creator_tombstone_predecessors_without_hiding_older_views() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("same-creator.db");
    let key = b"row".to_vec();
    let mut file = SimpleFileKvStore::new(&path).unwrap();
    let mut memory = InMemoryKvStore::new();
    fn run<S: KeyValueStore<Vec<u8>, Vec<u8>>>(store: &mut S, key: &Vec<u8>) {
        store.put(key.clone(), b"old".to_vec(), &tx(0), 1).unwrap();
        store.put(key.clone(), vec![], &tx(1), 2).unwrap();
        assert!(store.delete(key, &tx(1), 3, &HashSet::new()).unwrap());
        assert_eq!(store.get(key, 1, &HashSet::new()).unwrap(), None);
        store.put(key.clone(), b"new".to_vec(), &tx(1), 4).unwrap();
        store.log_wal_entry(&WalEntry::TransactionCommit { lsn: 5, transaction_id: 1 }).unwrap();
        store.gc(GcHorizon::ReadersMayBeActive, &HashSet::from([1])).unwrap();
        assert_eq!(store.get(key, 0, &HashSet::new()).unwrap(), Some(b"old".to_vec()));
        assert_eq!(store.get(key, 0, &HashSet::from([1])).unwrap(), Some(b"new".to_vec()));
    }
    run(&mut file, &key);
    run(&mut memory, &key);
    let expected = [RowEvent::put(0, b"old".to_vec()), RowEvent::put(1, b"new".to_vec())];
    assert_eq!(file.get_cache_entry_for_test(&key).unwrap(), &expected);
    assert_eq!(memory.data[&key], expected);
    println!("ROW_EVENT_LAYOUT,vec_u8_bytes={}", std::mem::size_of::<RowEvent<Vec<u8>>>());
}

#[test]
fn pending_foreign_tombstone_conflicts_and_interleaved_creator_reclaims_by_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tombstone-conflicts.db");
    let mut file = SimpleFileKvStore::new(&path).unwrap();
    let mut memory = InMemoryKvStore::new();
    let key = b"row";
    fn drive<S: KeyValueStore<Vec<u8>, Vec<u8>>>(store: &mut S, key: &[u8]) -> Oracle {
        let mut model = Oracle::default();
        put(store, &mut model, key, 0, 1, b"A");
        delete(store, &mut model, key, 1, 2);
        let forged = HashSet::from([1]);
        assert!(matches!(
            store.delete(&key.to_vec(), &tx(2), 3, &forged),
            Err(OxidbError::LockConflict { .. })
        ));
        assert!(matches!(
            store.delete(&key.to_vec(), &tx(0), 3, &forged),
            Err(OxidbError::LockConflict { .. })
        ));
        assert!(matches!(
            store.put(key.to_vec(), b"bad".to_vec(), &tx(0), 3),
            Err(OxidbError::LockConflict { .. })
        ));
        assert_eq!(store.get(&key.to_vec(), 1, &HashSet::new()).unwrap(), None);
        assert_eq!(store.get(&key.to_vec(), 0, &HashSet::new()).unwrap(), Some(b"A".to_vec()));
        // Overlapping PUT remains admitted. Append order is A, tombstone
        // from 1, value from 2, then another value from 1.
        put(store, &mut model, key, 2, 1, b"B");
        put(store, &mut model, key, 1, 1, b"C");
        commit(store, &mut model, 1, 4);
        commit(store, &mut model, 2, 3);
        model.qualify(store, 0);
        store.gc(GcHorizon::ReadersMayBeActive, &model.committed).unwrap();
        model.qualify(store, 0);
        model
    }
    let model = drive(&mut file, key);
    drive(&mut memory, key);
    let expected = [
        RowEvent::put(0, b"A".to_vec()),
        RowEvent::put(2, b"B".to_vec()),
        RowEvent::put(1, b"C".to_vec()),
    ];
    assert_eq!(file.get_cache_entry_for_test(&key.to_vec()).unwrap(), &expected);
    assert_eq!(memory.data[&key.to_vec()], expected);
    let crash = dir.path().join("tombstone-crash.db");
    std::fs::copy(path.with_extension("db.wal"), crash.with_extension("db.wal")).unwrap();
    let mut recovered = SimpleFileKvStore::new(&crash).unwrap();
    model.qualify(&recovered, 0);
    recovered.gc(GcHorizon::ReadersMayBeActive, &model.committed).unwrap();
    model.qualify(&recovered, 0);
    assert_eq!(recovered.get_cache_entry_for_test(&key.to_vec()).unwrap(), &expected);
}

#[test]
fn active_gc_bitmap_boundary_and_sparse_maximum_ids_match_powerset() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wide-ids.db");
    let mut file = SimpleFileKvStore::new(&path).unwrap();
    let mut memory = InMemoryKvStore::new();
    let bitmap = b"bitmap";
    let sparse = b"sparse";
    fn drive<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
        store: &mut S,
        bitmap: &[u8],
        sparse: &[u8],
    ) -> Oracle {
        let mut model = Oracle::default();
        // Domain width exactly 64 including the highest representable ID,
        // without requiring the intervening IDs to exist.
        let low = u64::MAX - 63;
        put(store, &mut model, bitmap, low, 2, b"old");
        put(store, &mut model, bitmap, u64::MAX, 1, b"other");
        put(store, &mut model, bitmap, low, 1, b"latest");
        commit(store, &mut model, low, 4);
        commit(store, &mut model, u64::MAX, 3);
        // A much wider sparse domain must use the fallback without overflow
        // or discarding nonadjacent events from the wrong creator.
        put(store, &mut model, sparse, 0, 1, b"seed");
        let high = u64::MAX - 1;
        put(store, &mut model, sparse, high, 2, b"old");
        put(store, &mut model, sparse, 5, 1, b"other");
        put(store, &mut model, sparse, high, 1, b"latest");
        commit(store, &mut model, 5, 4);
        commit(store, &mut model, high, 3);
        model.qualify(store, 0);
        store.gc(GcHorizon::ReadersMayBeActive, &model.committed).unwrap();
        model.qualify(store, 0);
        model
    }
    let model = drive(&mut file, bitmap, sparse);
    drive(&mut memory, bitmap, sparse);
    let bitmap_expected = [
        RowEvent::put(u64::MAX, b"other".to_vec()),
        RowEvent::put(u64::MAX - 63, b"latest".to_vec()),
    ];
    let sparse_expected = [
        RowEvent::put(0, b"seed".to_vec()),
        RowEvent::put(5, b"other".to_vec()),
        RowEvent::put(u64::MAX - 1, b"latest".to_vec()),
    ];
    assert_eq!(file.get_cache_entry_for_test(&bitmap.to_vec()).unwrap(), &bitmap_expected);
    assert_eq!(memory.data[&bitmap.to_vec()], bitmap_expected);
    assert_eq!(file.get_cache_entry_for_test(&sparse.to_vec()).unwrap(), &sparse_expected);
    assert_eq!(memory.data[&sparse.to_vec()], sparse_expected);
    let crash = dir.path().join("wide-ids-crash.db");
    std::fs::copy(path.with_extension("db.wal"), crash.with_extension("db.wal")).unwrap();
    let mut recovered = SimpleFileKvStore::new(&crash).unwrap();
    model.qualify(&recovered, 0);
    recovered.gc(GcHorizon::ReadersMayBeActive, &model.committed).unwrap();
    model.qualify(&recovered, 0);
    assert_eq!(recovered.get_cache_entry_for_test(&bitmap.to_vec()).unwrap(), &bitmap_expected);
    assert_eq!(recovered.get_cache_entry_for_test(&sparse.to_vec()).unwrap(), &sparse_expected);
}

#[test]
fn active_gc_sparse_inline_cutoff_and_spill_keep_exact_authority() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sparse-cutoff.db");
    let mut file = SimpleFileKvStore::new(&path).unwrap();
    let mut memory = InMemoryKvStore::new();

    // These IDs have identical low bits, but alternate between distant
    // regions including the upper u64 boundary. Rows cover the exact
    // inline cutoff, first spill and later spilled duplicates (including
    // pending and omitted creators). Two spilling rows reuse scratch.
    let ids: Vec<_> =
        (0_u64..33).map(|i| if i % 2 == 0 { u64::MAX - i * 128 } else { 127 + i * 128 }).collect();
    let pending = ids[0];
    let omitted = ids[1];

    fn drive<S: KeyValueStore<Vec<u8>, Vec<u8>>>(
        store: &mut S,
        ids: &[u64],
        pending: u64,
        omitted: u64,
    ) -> Oracle {
        let keys = [
            (b"inline".as_slice(), 31),
            (b"edge".as_slice(), 32),
            (b"spill".as_slice(), 33),
            (b"spill-again".as_slice(), 33),
            (b"inline-after".as_slice(), 31),
        ];
        let mut model = Oracle::default();
        for (key, count) in keys {
            put(store, &mut model, key, 0, 0, b"seed");
            for round in 0_u8..3 {
                for (j, &id) in ids[..count].iter().enumerate() {
                    put(store, &mut model, key, id, j as u64, &[round, j as u8]);
                }
            }
        }
        for (i, &id) in ids.iter().enumerate() {
            if id != pending {
                commit(store, &mut model, id, i as u64);
            }
        }
        // A forged supplied commit cannot authorize removing a pending
        // creator, and an actual commit omitted from supplied authority
        // also cannot authorize removal.
        let mut supplied = model.committed.clone();
        supplied.remove(&omitted);
        supplied.insert(pending);
        store.gc(GcHorizon::ReadersMayBeActive, &supplied).unwrap();
        store.gc(GcHorizon::ReadersMayBeActive, &supplied).unwrap();
        for (key, _) in keys {
            for own in [0, pending] {
                let mut views = vec![HashSet::new(), model.committed.clone(), supplied.clone()];
                views.extend(ids.iter().map(|&id| HashSet::from([id])));
                views.extend(ids.windows(2).map(|pair| HashSet::from([pair[0], pair[1]])));
                for view in views {
                    assert_eq!(
                        store.get(&key.to_vec(), own, &view).unwrap(),
                        model.get(key, own, &view)
                    );
                }
            }
        }
        model
    }

    let model = drive(&mut file, &ids, pending, omitted);
    drive(&mut memory, &ids, pending, omitted);
    for (key, n) in [
        (b"inline".as_slice(), 32),
        (b"edge".as_slice(), 33),
        (b"spill".as_slice(), 34),
        (b"spill-again".as_slice(), 34),
        (b"inline-after".as_slice(), 32),
    ] {
        let expected: Vec<_> = model.events[key]
            .iter()
            .enumerate()
            .filter(|(i, (id, _))| {
                *id == pending
                    || *id == omitted
                    || !model.events[key][i + 1..].iter().any(|(later, _)| later == id)
            })
            .map(|(_, (id, value))| RowEvent::put(*id, value.clone().unwrap()))
            .collect();
        assert_eq!(expected.len(), n + 4);
        assert_eq!(file.get_cache_entry_for_test(&key.to_vec()).unwrap(), &expected);
        assert_eq!(memory.data[key], expected);
    }
}
