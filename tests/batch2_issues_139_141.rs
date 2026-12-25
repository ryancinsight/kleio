use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use kleio::core::common::types::ids::SlotId;
use kleio::core::indexing::blink_tree::{BlinkTreeIndex, BlinkTreeNode};
use kleio::core::indexing::btree::{BPlusTreeIndex, BPlusTreeNode, PageManager, SENTINEL_PAGE_ID};
use kleio::core::indexing::hash::HashIndex;
use kleio::core::indexing::traits::Index;
use kleio::core::storage::engine::heap::table_page::TablePage;
use kleio::OxidbError;

const BTREE_PAGE_SIZE: u64 = 4096;

fn read_btree_metadata(path: &Path) -> (u32, u64, u64, u64) {
    let mut file = OpenOptions::new().read(true).open(path).unwrap();
    let mut u32_buf = [0u8; 4];
    let mut u64_buf = [0u8; 8];
    file.read_exact(&mut u32_buf).unwrap();
    let order = u32::from_be_bytes(u32_buf);
    file.read_exact(&mut u64_buf).unwrap();
    let root = u64::from_be_bytes(u64_buf);
    file.read_exact(&mut u64_buf).unwrap();
    let next_avail = u64::from_be_bytes(u64_buf);
    file.read_exact(&mut u64_buf).unwrap();
    let free_head = u64::from_be_bytes(u64_buf);
    (order, root, next_avail, free_head)
}

fn read_btree_free_list(path: &Path) -> Vec<u64> {
    let (_, _, _, mut current) = read_btree_metadata(path);
    let mut file = OpenOptions::new().read(true).open(path).unwrap();
    let mut visited = Vec::new();
    let mut buf = [0u8; 8];
    while current != SENTINEL_PAGE_ID {
        assert!(
            !visited.contains(&current),
            "free-list cycle detected at page {current}: chain={visited:?}"
        );
        visited.push(current);
        let offset = BTREE_PAGE_SIZE + current * BTREE_PAGE_SIZE;
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.read_exact(&mut buf).unwrap();
        let next = u64::from_be_bytes(buf);
        assert_ne!(next, current, "free-list self-loop detected: {current} -> {current}");
        current = next;
    }
    visited
}

#[test]
fn issue_139_btree_merge_free_list_has_no_self_loop_and_persists_head() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree_freelist.idx");

    // Build a valid 3-level B+ tree directly via PageManager (order 4, min keys 1).
    // Note: deleting "04" triggers a non-root leaf merge (L2+L3 -> L2, frees L3=6)
    // followed by a non-root internal merge (IL0+IL1 -> IL0, frees IL1=4).
    {
        let mut pm = PageManager::new(&path, 4, true).unwrap();
        let nodes = vec![
            BPlusTreeNode::Internal {
                page_id: 0,
                parent_page_id: None,
                keys: vec![b"03".to_vec(), b"07".to_vec()],
                children: vec![1, 4, 7],
            },
            BPlusTreeNode::Internal {
                page_id: 1,
                parent_page_id: Some(0),
                keys: vec![b"01".to_vec()],
                children: vec![2, 3],
            },
            BPlusTreeNode::Leaf {
                page_id: 2,
                parent_page_id: Some(1),
                keys: vec![b"00".to_vec()],
                values: vec![vec![b"v00".to_vec()].into()],
                next_leaf: Some(3),
            },
            BPlusTreeNode::Leaf {
                page_id: 3,
                parent_page_id: Some(1),
                keys: vec![b"02".to_vec()],
                values: vec![vec![b"v02".to_vec()].into()],
                next_leaf: Some(5),
            },
            BPlusTreeNode::Internal {
                page_id: 4,
                parent_page_id: Some(0),
                keys: vec![b"05".to_vec()],
                children: vec![5, 6],
            },
            BPlusTreeNode::Leaf {
                page_id: 5,
                parent_page_id: Some(4),
                keys: vec![b"04".to_vec()],
                values: vec![vec![b"v04".to_vec()].into()],
                next_leaf: Some(6),
            },
            BPlusTreeNode::Leaf {
                page_id: 6,
                parent_page_id: Some(4),
                keys: vec![b"06".to_vec()],
                values: vec![vec![b"v06".to_vec()].into()],
                next_leaf: Some(8),
            },
            BPlusTreeNode::Internal {
                page_id: 7,
                parent_page_id: Some(0),
                keys: vec![b"09".to_vec()],
                children: vec![8, 9],
            },
            BPlusTreeNode::Leaf {
                page_id: 8,
                parent_page_id: Some(7),
                keys: vec![b"08".to_vec()],
                values: vec![vec![b"v08".to_vec()].into()],
                next_leaf: Some(9),
            },
            BPlusTreeNode::Leaf {
                page_id: 9,
                parent_page_id: Some(7),
                keys: vec![b"10".to_vec()],
                values: vec![vec![b"v10".to_vec()].into()],
                next_leaf: None,
            },
        ];
        for node in &nodes {
            pm.write_node(node).unwrap();
        }
        // Advance next_available_page_id past all constructed pages.
        for _ in 0..9 {
            pm.allocate_new_page_id().unwrap();
        }
        pm.write_metadata().unwrap();
    }

    let mut tree = BPlusTreeIndex::new("idx".to_string(), path.clone(), 4).unwrap();
    assert!(tree.delete(&b"04".to_vec(), None).unwrap());

    let (_, _, _, free_head_after_delete) = read_btree_metadata(&path);
    assert_eq!(free_head_after_delete, 4, "expected IL1 (4) persisted at free_list_head_page_id");

    let free_chain = read_btree_free_list(&path);
    assert_eq!(free_chain, vec![4, 6], "expected acyclic free list [IL1=4, L3=6]");

    // Reopen and verify metadata persisted and remaining keys are intact.
    drop(tree);
    let reopened = BPlusTreeIndex::new("idx".to_string(), path.clone(), 4).unwrap();
    let (_, _, _, reopened_head) = read_btree_metadata(&path);
    assert_eq!(reopened_head, 4);
    for (k, v) in [("00", "v00"), ("02", "v02"), ("06", "v06"), ("08", "v08"), ("10", "v10")] {
        assert_eq!(
            reopened.find_primary_keys(&k.as_bytes().to_vec()).unwrap(),
            Some(vec![v.as_bytes().to_vec()])
        );
    }

    // Direct PageManager deallocate rejects double-freeing the free-list head.
    drop(reopened);
    let mut pm = PageManager::new(&path, 4, false).unwrap();
    assert!(pm.deallocate_page_id(4).is_err());
    pm.deallocate_page_id(10).unwrap();
    assert_eq!(read_btree_metadata(&path).3, 10);
}

#[test]
fn issue_139_hash_index_save_is_atomic_and_leaves_no_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut idx = HashIndex::new("hidx".to_string(), dir.path()).unwrap();
    idx.insert(&b"alpha".to_vec(), &b"pk1".to_vec()).unwrap();
    idx.save().unwrap();

    let idx_path = dir.path().join("hidx.idx");
    let first_bytes = fs::read(&idx_path).unwrap();
    assert!(!first_bytes.is_empty(), "saved hash index must be flushed to disk");

    // No temp siblings should remain.
    let entries: Vec<_> =
        fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("hidx.idx")]);

    // Overwriting with additional data must atomically replace and preserve readability.
    idx.insert(&b"beta".to_vec(), &b"pk2".to_vec()).unwrap();
    idx.save().unwrap();
    let entries: Vec<_> =
        fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("hidx.idx")]);

    let reloaded = HashIndex::new("hidx".to_string(), dir.path()).unwrap();
    assert_eq!(reloaded.find(&b"alpha".to_vec()).unwrap(), Some(vec![b"pk1".to_vec()]));
    assert_eq!(reloaded.find(&b"beta".to_vec()).unwrap(), Some(vec![b"pk2".to_vec()]));

    // Failing to save in a read-only directory must preserve the previous .idx bytes intact.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let before = fs::read(&idx_path).unwrap();
        let orig_perms = fs::metadata(dir.path()).unwrap().permissions();
        let mut ro = orig_perms.clone();
        ro.set_mode(0o555);
        fs::set_permissions(dir.path(), ro).unwrap();
        let save_res = idx.save();
        fs::set_permissions(dir.path(), orig_perms).unwrap();
        // Skip assertion if running as root (uid 0 bypasses directory write bits).
        if save_res.is_err() {
            assert_eq!(fs::read(&idx_path).unwrap(), before, "previous .idx must stay intact");
        }
    }

    // Saving when the target path is replaced by a directory must return Err without leaving temp files.
    let bad_dir = tempfile::tempdir().unwrap();
    let mut bad_idx = HashIndex::new("bad".to_string(), bad_dir.path()).unwrap();
    bad_idx.insert(&b"x".to_vec(), &b"1".to_vec()).unwrap();
    // Create a directory at bad.idx so atomic rename fails cleanly.
    fs::create_dir(bad_dir.path().join("bad.idx")).unwrap();
    assert!(bad_idx.save().is_err());
    let leftover: Vec<_> = fs::read_dir(bad_dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        leftover,
        vec!["bad.idx".to_string()],
        "temp file must be cleaned up on save failure"
    );
}

#[test]
fn issue_139_table_page_update_record_checks_bounds_and_overflow() {
    let mut page = vec![0u8; 64];
    TablePage::init(&mut page).unwrap();
    let slot = TablePage::insert_record(&mut page, b"hello").unwrap();

    // Normal in-place updates still work.
    TablePage::update_record(&mut page, slot, b"world").unwrap();
    assert_eq!(TablePage::get_record(&page, slot).unwrap(), Some(b"world".to_vec()));
    TablePage::update_record(&mut page, slot, b"hi").unwrap();
    assert_eq!(TablePage::get_record(&page, slot).unwrap(), Some(b"hi".to_vec()));

    // Oversized new_data must be rejected cleanly.
    let huge = vec![1u8; u16::MAX as usize + 1];
    assert!(matches!(
        TablePage::update_record(&mut page, slot, &huge),
        Err(OxidbError::InvalidInput { .. })
    ));

    // Corrupt slot 0 offset to u16::MAX - 2, length to 10 (overflows u16 arithmetic).
    page[4..6].copy_from_slice(&(u16::MAX - 2).to_le_bytes());
    page[6..8].copy_from_slice(&10u16.to_le_bytes());
    assert!(TablePage::update_record(&mut page, SlotId(0), b"abcd").is_err());

    // Corrupt slot 0 so start is in-bounds but start + old_len > page.len().
    let near_end = (page.len() - 2) as u16;
    page[4..6].copy_from_slice(&near_end.to_le_bytes());
    page[6..8].copy_from_slice(&10u16.to_le_bytes());
    assert!(TablePage::update_record(&mut page, SlotId(0), b"abcd").is_err());
    assert!(TablePage::update_record(&mut page, SlotId(0), b"ab").is_err());

    // Corrupt slot 0 so offset overlaps the page header/slot directory.
    page[4..6].copy_from_slice(&0u16.to_le_bytes());
    page[6..8].copy_from_slice(&8u16.to_le_bytes());
    let header_before = page[0..8].to_vec();
    assert!(TablePage::update_record(&mut page, SlotId(0), b"xxxx").is_err());
    assert_eq!(
        &page[0..8],
        header_before.as_slice(),
        "header/slot directory must not be overwritten"
    );
}

#[test]
fn issue_141_blink_leaf_and_internal_split_high_key_matches_routing() {
    let mut leaf = BlinkTreeNode::Leaf {
        page_id: 1,
        parent_page_id: None,
        keys: vec![
            b"k10".to_vec(),
            b"k20".to_vec(),
            b"k30".to_vec(),
            b"k40".to_vec(),
            b"k50".to_vec(),
        ],
        values: vec![
            vec![b"p10".to_vec()].into(),
            vec![b"p20".to_vec()].into(),
            vec![b"p30".to_vec()].into(),
            vec![b"p40".to_vec()].into(),
            vec![b"p50".to_vec()].into(),
        ],
        right_link: None,
        high_key: None,
    };

    let (leaf_split_key, leaf_right) = leaf.split(5, 2).unwrap();
    let parent_for_leaf = BlinkTreeNode::Internal {
        page_id: 10,
        parent_page_id: None,
        keys: vec![leaf_split_key.clone()],
        children: vec![1, 2],
        right_link: None,
        high_key: None,
    };

    // split_key must have identical routing between parent.find_child_index and left.is_safe_for_key.
    assert_eq!(
        parent_for_leaf.find_child_index(&leaf_split_key).unwrap() == 0,
        leaf.is_safe_for_key(&leaf_split_key),
        "Leaf::split high_key disagrees with find_child_index for split_key"
    );
    for key in leaf.get_keys() {
        assert!(leaf.is_safe_for_key(key));
        assert_eq!(parent_for_leaf.find_child_index(key).unwrap(), 0);
    }
    for key in leaf_right.get_keys() {
        assert!(!leaf.is_safe_for_key(key));
        assert_eq!(parent_for_leaf.find_child_index(key).unwrap(), 1);
    }

    // Internal::split must obey the exact same invariant.
    let mut internal = BlinkTreeNode::Internal {
        page_id: 20,
        parent_page_id: None,
        keys: vec![b"k10".to_vec(), b"k20".to_vec(), b"k30".to_vec(), b"k40".to_vec()],
        children: vec![100, 101, 102, 103, 104],
        right_link: None,
        high_key: None,
    };
    let (int_split_key, int_right) = internal.split(5, 21).unwrap();
    let parent_for_int = BlinkTreeNode::Internal {
        page_id: 30,
        parent_page_id: None,
        keys: vec![int_split_key.clone()],
        children: vec![20, 21],
        right_link: None,
        high_key: None,
    };

    assert_eq!(
        parent_for_int.find_child_index(&int_split_key).unwrap() == 0,
        internal.is_safe_for_key(&int_split_key),
        "Internal::split high_key disagrees with find_child_index for split_key"
    );
    assert_eq!(int_right.get_high_key(), None);
    let mut above = int_split_key.clone();
    above.push(0);
    assert!(!internal.is_safe_for_key(&above));
    assert_eq!(parent_for_int.find_child_index(&above).unwrap(), 1);
    for key in internal.get_keys() {
        assert!(internal.is_safe_for_key(key));
        assert_eq!(parent_for_int.find_child_index(key).unwrap(), 0);
    }
    for key in int_right.get_keys() {
        assert!(!internal.is_safe_for_key(key));
        assert_eq!(parent_for_int.find_child_index(key).unwrap(), 1);
    }
}

#[test]
fn issue_141_blink_range_scan_skips_empty_leaves_and_verify_3_level_tree() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("blink_3lvl.idx");
    let mut tree = BlinkTreeIndex::new("b".to_string(), path, 3).unwrap();

    let total = 40u32;
    for i in 0..total {
        tree.insert(format!("k{i:03}").into_bytes(), format!("p{i:03}").into_bytes()).unwrap();
    }

    let stats = tree.get_tree_stats().unwrap();
    assert!(stats.max_depth >= 2, "expected 3+ level tree, got max_depth={}", stats.max_depth);
    tree.verify_structure().expect("verify_structure must pass on 3+ level Blink tree");

    for i in 0..total {
        let key = format!("k{i:03}").into_bytes();
        assert_eq!(
            tree.find_primary_keys(&key).unwrap(),
            Some(vec![format!("p{i:03}").into_bytes()])
        );
    }

    // Delete a wide middle range so multiple interior leaves become empty.
    for i in 5..30 {
        let key = format!("k{i:03}").into_bytes();
        assert!(tree.delete(&key, None).unwrap());
    }

    let scanned = tree.range_scan(&b"k000".to_vec(), &b"k999".to_vec()).unwrap();
    let scanned_keys: Vec<String> =
        scanned.into_iter().map(|(k, _)| String::from_utf8(k).unwrap()).collect();
    let mut expected_keys: Vec<String> = (0..5).map(|i| format!("k{i:03}")).collect();
    expected_keys.extend((30..total).map(|i| format!("k{i:03}")));
    assert_eq!(scanned_keys, expected_keys);
    tree.verify_structure().unwrap();
}

#[test]
fn issue_141_blink_dedups_pks_and_delete_absent_pk_returns_false() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("blink_pks.idx");
    let mut tree = BlinkTreeIndex::new("b".to_string(), path, 4).unwrap();

    tree.insert(b"dup".to_vec(), b"pk1".to_vec()).unwrap();
    tree.insert(b"dup".to_vec(), b"pk1".to_vec()).unwrap();
    tree.insert(b"dup".to_vec(), b"pk2".to_vec()).unwrap();
    tree.insert(b"dup".to_vec(), b"pk1".to_vec()).unwrap();
    assert_eq!(
        tree.find_primary_keys(&b"dup".to_vec()).unwrap(),
        Some(vec![b"pk1".to_vec(), b"pk2".to_vec()])
    );

    // Deleting an absent PK for an existing key must return false and leave existing PKs intact.
    assert!(!tree.delete(&b"dup".to_vec(), Some(&b"missing".to_vec())).unwrap());
    assert_eq!(
        tree.find_primary_keys(&b"dup".to_vec()).unwrap(),
        Some(vec![b"pk1".to_vec(), b"pk2".to_vec()])
    );
}

#[test]
fn issue_141_blink_binary_prefix_keys_and_empty_leaf_chain() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("blink_prefix.idx");
    let mut tree = BlinkTreeIndex::new("bp".to_string(), path, 3).unwrap();

    let keys: Vec<Vec<u8>> = vec![
        b"a".to_vec(),
        b"a\x00".to_vec(),
        b"a\x00\x00".to_vec(),
        b"a\x00\x01".to_vec(),
        b"a\x01".to_vec(),
        b"a\x01\x00".to_vec(),
        b"a\xff".to_vec(),
        b"b".to_vec(),
        b"b\x00".to_vec(),
        b"b\x01".to_vec(),
        b"c".to_vec(),
        b"d".to_vec(),
        b"e".to_vec(),
    ];
    for (i, key) in keys.iter().enumerate() {
        tree.insert(key.clone(), format!("p{i}").into_bytes()).unwrap();
        tree.verify_structure().unwrap();
    }
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(tree.find_primary_keys(key).unwrap(), Some(vec![format!("p{i}").into_bytes()]));
    }

    // Delete 10 consecutive interior keys so a chain of >= 3 empty leaves forms.
    for key in &keys[1..11] {
        assert!(tree.delete(key, None).unwrap());
    }
    let scanned: Vec<Vec<u8>> = tree
        .range_scan(&b"a".to_vec(), &b"z".to_vec())
        .unwrap()
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(scanned, vec![keys[0].clone(), keys[11].clone(), keys[12].clone()]);
    tree.verify_structure().unwrap();
}
