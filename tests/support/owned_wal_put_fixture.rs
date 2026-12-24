use kleio::core::{
    common::types::TransactionId,
    storage::engine::{implementations::SimpleFileKvStore, traits::KeyValueStore, wal::WalEntry},
    transaction::Transaction,
};
use std::collections::HashSet;

pub const WRITES: usize = 64;
pub const KEY_BYTES: usize = 256;

fn key(index: usize) -> Vec<u8> {
    let mut key = vec![0x68; KEY_BYTES];
    key[..8].copy_from_slice(&(index as u64).to_le_bytes());
    key
}

pub fn inputs(unique: bool, value_bytes: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
    (0..WRITES).map(|i| (key(if unique { i } else { 0 }), vec![i as u8; value_bytes])).collect()
}

pub fn write(store: &mut SimpleFileKvStore, inputs: Vec<(Vec<u8>, Vec<u8>)>) {
    let tx = Transaction::new(TransactionId(1));
    for (i, (key, value)) in inputs.into_iter().enumerate() {
        store.put(key, value, &tx, i as u64 + 1).unwrap();
    }
}

pub fn verify(store: &mut SimpleFileKvStore, unique: bool, value_bytes: usize) {
    store
        .log_wal_entry(&WalEntry::TransactionCommit { lsn: WRITES as u64 + 1, transaction_id: 1 })
        .unwrap();
    let committed = HashSet::from([1]);
    let row_count = if unique { WRITES } else { 1 };
    assert_eq!(store.scan_visible(0, &committed).unwrap().len(), row_count);
    for i in 0..row_count {
        let value = if unique { i } else { WRITES - 1 };
        assert_eq!(
            store.get(&key(i), 0, &committed).unwrap(),
            Some(vec![value as u8; value_bytes])
        );
    }
}
