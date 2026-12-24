#![cfg(not(target_arch = "wasm32"))]
#[path = "support/thread_alloc.rs"]
mod thread_alloc;
use kleio::core::{
    common::{traits::DataSerializer, types::TransactionId},
    storage::engine::{implementations::SimpleFileKvStore, traits::KeyValueStore, wal::WalEntry},
    transaction::Transaction,
};
use std::{
    collections::HashSet,
    fs::File,
    hint::black_box,
    io::{BufWriter, Write},
    time::Instant,
};

#[test]
#[ignore = "manual paired release benchmark"]
fn pending_checkpoint_measure() {
    let tx = |id| Transaction::new(TransactionId(id));
    let ids = HashSet::new();
    let missing = b"missing".to_vec();
    println!("SIZE,{}", std::mem::size_of::<SimpleFileKvStore>());
    let (_, positive) = thread_alloc::measure(|| black_box(vec![0u8; 1024]));
    assert_eq!(positive, (1, 1024));
    for n in [1usize, 4096, 32768] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("guard.db");
        let mut writer = BufWriter::new(File::create(&path).unwrap());
        for i in 0..n {
            let k = i.to_le_bytes().to_vec();
            let v = vec![37];
            <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(&k, &mut writer).unwrap();
            <Vec<u8> as DataSerializer<Vec<u8>>>::serialize(&v, &mut writer).unwrap();
        }
        writer.flush().unwrap();
        drop(writer);
        let mut store = SimpleFileKvStore::new(&path).unwrap();
        store.put(missing.clone(), vec![1], &tx(1), 1).unwrap();
        let action = || {
            assert!(matches!(
                black_box(&store).persist(),
                Err(kleio::core::common::OxidbError::Transaction(_))
            ));
        };
        for _ in 0..16 {
            action();
        }
        let (_, alloc) = thread_alloc::measure(|| {
            for _ in 0..128 {
                action();
            }
        });
        let start = Instant::now();
        for _ in 0..4096 {
            action();
        }
        println!("GUARD,{n},4096,{},128,{},{}", start.elapsed().as_nanos(), alloc.0, alloc.1);
        store.log_wal_entry(&WalEntry::TransactionRollback { lsn: 2, transaction_id: 1 }).unwrap();
    }
    for overlap in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("writes.db");
        let mut store = SimpleFileKvStore::new(&path).unwrap();
        let n = 128u64;
        let start = Instant::now();
        let ((), alloc) = thread_alloc::measure(|| {
            let mut lsn = 1;
            for i in 1..=n {
                assert!(!store.delete(black_box(&missing), &tx(i), lsn, &ids).unwrap());
                lsn += 1;
                if !overlap {
                    store
                        .log_wal_entry(&WalEntry::TransactionCommit { lsn, transaction_id: i })
                        .unwrap();
                    lsn += 1;
                }
            }
            if overlap {
                for i in (1..=n).rev() {
                    store
                        .log_wal_entry(&WalEntry::TransactionCommit { lsn, transaction_id: i })
                        .unwrap();
                    lsn += 1;
                }
            }
        });
        println!("WRITE,{overlap},{n},{},{},{}", start.elapsed().as_nanos(), alloc.0, alloc.1);
        assert!(store.scan_visible(0, &ids).unwrap().is_empty());
        store.persist().unwrap();
    }
}
