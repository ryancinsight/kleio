//! Verify the compact posting-list snapshots against independent expected keys.
#![cfg(not(target_arch = "wasm32"))]

use kleio::core::indexing::manager::IndexManager;

#[test]
fn compact_index_snapshots_keep_keys_order_and_miss_semantics() {
    let dir = tempfile::tempdir().unwrap();
    let mut manager = IndexManager::new(dir.path().to_path_buf()).unwrap();
    for engine in ["hash", "btree"] {
        let name = format!("posting_{engine}");
        manager.create_index(name.clone(), engine).unwrap();
        let value = b"same bucket".to_vec();
        let expected = (0u16..24).map(|i| [i as u8, (i * 3) as u8].to_vec()).collect::<Vec<_>>();
        for key in &expected {
            manager.insert_into_index(&name, &value, key).unwrap();
        }
        let compact = manager.find_key_list(&name, &value).unwrap().unwrap();
        let legacy = manager.find_by_index(&name, &value).unwrap().unwrap();
        assert_eq!(compact.len(), expected.len());
        assert!(compact.iter().eq(legacy.iter().map(Vec::as_slice)));
        let mut keys = compact.to_primary_keys();
        keys.sort();
        assert_eq!(keys, expected);
        assert!(manager.find_key_list(&name, &b"missing".to_vec()).unwrap().is_none());
        assert!(manager.find_by_index(&name, &b"missing".to_vec()).unwrap().is_none());
        // Ownership: the snapshot remains valid after an independent mutation.
        manager.delete_from_index(&name, &value, Some(&expected[0])).unwrap();
        assert_eq!(compact.len(), expected.len());
        assert!(compact.contains(&expected[0]));
        let live = manager.find_key_list(&name, &value).unwrap().unwrap();
        assert_eq!(live.len(), expected.len() - 1);
        assert!(!live.contains(&expected[0]));
    }
    assert!(manager.find_key_list("absent", &vec![]).is_err());
}
