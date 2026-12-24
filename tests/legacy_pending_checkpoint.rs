//! Physical decisions, not retained row payloads, govern WAL retirement.
use kleio::core::common::{types::TransactionId, OxidbError};
use kleio::core::storage::engine::{
    implementations::SimpleFileKvStore,
    traits::{GcHorizon, KeyValueStore},
    wal::WalEntry,
};
use kleio::core::transaction::Transaction;
use std::{collections::HashSet, fs, path::Path};

fn tx(id: u64) -> Transaction {
    Transaction::new(TransactionId(id))
}

fn decision(id: u64, lsn: u64, commit: bool) -> WalEntry {
    if commit {
        WalEntry::TransactionCommit { lsn, transaction_id: id }
    } else {
        WalEntry::TransactionRollback { lsn, transaction_id: id }
    }
}

fn blocked(store: &SimpleFileKvStore, path: &Path) {
    let wal = path.with_extension("db.wal");
    let before = fs::read(&wal).unwrap();
    let checkpoint = fs::read(path).ok();
    for restart in [false, true] {
        let result = if restart { store.checkpoint() } else { store.persist() };
        assert!(matches!(result, Err(OxidbError::Transaction(_))));
        assert_eq!(fs::read(&wal).unwrap(), before);
        assert_eq!(fs::read(path).ok(), checkpoint);
        assert!(!path.with_extension("tmp").exists());
    }
}

#[test]
fn absent_delete_keeps_physical_authority_across_drop_and_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("raw.db");
    let seed = b"seed".to_vec();
    let absent = b"missing".to_vec();
    let empty = HashSet::new();
    let wal = path.with_extension("db.wal");
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    store.put(seed.clone(), b"safe".to_vec(), &tx(0), 1).unwrap();
    assert!(!store.delete(&absent, &tx(7), 2, &empty).unwrap());
    assert!(!store.contains_key(&absent, 7, &empty).unwrap());
    let before = fs::read(&wal).unwrap();
    // A forged horizon cannot authorize retiring a physically undecided ID.
    store.gc(GcHorizon::Quiescent, &HashSet::from([7])).unwrap();
    blocked(&store, &path);
    drop(store);
    assert!(!path.exists());
    assert_eq!(fs::read(&wal).unwrap(), before);
    let mut store = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(store.recovered_transactions(), (vec![], 8));
    assert_eq!(store.get(&seed, 0, &empty).unwrap(), Some(b"safe".to_vec()));
    assert!(!store.contains_key(&absent, 0, &empty).unwrap());
    assert!(matches!(store.delete(&absent, &tx(7), 3, &empty), Err(OxidbError::Transaction(_))));
    assert!(matches!(store.log_wal_entry(&decision(7, 3, true)), Err(OxidbError::Transaction(_))));
    assert_eq!(fs::read(&wal).unwrap(), before);
    store.persist().unwrap();
    drop(store);
    assert!(!wal.exists());
    // A fresh epoch after complete ownership termination can reuse IDs.
    let mut fresh = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(fresh.recovered_transactions(), (vec![], 1));
    fresh.put(absent.clone(), vec![42], &tx(7), 1).unwrap();
    fresh.log_wal_entry(&decision(7, 2, true)).unwrap();
    drop(fresh);
    let reopened = SimpleFileKvStore::new(&path).unwrap();
    assert_eq!(reopened.get(&absent, 0, &empty).unwrap(), Some(vec![42]));
}

#[test]
fn present_and_absent_overlapping_data_retire_only_on_their_own_decision() {
    for rollback_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raw.db");
        let seed = b"seed".to_vec();
        let absent = b"missing".to_vec();
        let fresh = b"fresh".to_vec();
        let empty = HashSet::new();
        let mut store = SimpleFileKvStore::new(&path).unwrap();
        store.put(seed.clone(), b"safe".to_vec(), &tx(0), 1).unwrap();
        assert!(store.delete(&seed, &tx(31), 2, &empty).unwrap());
        assert!(!store.delete(&absent, &tx(u64::MAX), 3, &empty).unwrap());
        store.put(fresh.clone(), vec![1], &tx(11), 4).unwrap();
        assert!(!store.delete(&absent, &tx(u64::MAX), 5, &empty).unwrap());
        assert!(!store.delete(&absent, &tx(0), 6, &empty).unwrap());
        assert!(matches!(
            store.log_wal_entry(&decision(0, 7, true)),
            Err(OxidbError::Transaction(_))
        ));
        // A terminal decision with no data does not settle any other ID.
        store.log_wal_entry(&decision(99, 7, true)).unwrap();
        blocked(&store, &path);
        let ids = if rollback_first { [31, 11, u64::MAX] } else { [u64::MAX, 31, 11] };
        for (i, id) in ids.into_iter().enumerate() {
            let lsn = 8 + i as u64;
            store.log_wal_entry(&decision(id, lsn, id != 31)).unwrap();
            assert!(matches!(
                store.log_wal_entry(&decision(id, lsn, false)),
                Err(OxidbError::Transaction(_))
            ));
            assert!(matches!(
                store.delete(&absent, &tx(id), lsn, &empty),
                Err(OxidbError::Transaction(_))
            ));
            if i != 2 {
                blocked(&store, &path);
            }
        }
        assert_eq!(store.recovered_transactions().1, u64::MAX);
        let committed = HashSet::from([11, 99, u64::MAX]);
        assert_eq!(store.get(&seed, 0, &committed).unwrap(), Some(b"safe".to_vec()));
        assert_eq!(store.get(&fresh, 0, &committed).unwrap(), Some(vec![1]));
        store.gc(GcHorizon::Quiescent, &committed).unwrap();
        store.checkpoint().unwrap();
        assert!(fs::read(path.with_extension("db.wal")).unwrap().is_empty());
        drop(store);
        let reopened = SimpleFileKvStore::new(&path).unwrap();
        assert_eq!(reopened.get(&seed, 0, &empty).unwrap(), Some(b"safe".to_vec()));
        assert_eq!(reopened.get(&fresh, 0, &empty).unwrap(), Some(vec![1]));
        assert!(!reopened.contains_key(&absent, 0, &empty).unwrap());
    }
}
