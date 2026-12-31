use super::tests::{create_temp_db_path, write_new_fixture};
use super::*;

#[test]
fn test_write_page_invalid_data_length() {
    let (dir, db_path) = create_temp_db_path();
    assert!(!db_path.exists());

    let mut dm = DiskManager::open(db_path.clone())
        .expect("Failed to open DiskManager for invalid data length test");
    let page_id = dm.allocate_page().expect("Failed to allocate page for invalid data length test");

    let short_data = vec![0u8; PAGE_SIZE - 1];
    let result = dm.write_page(page_id, &short_data);
    assert!(matches!(result, Err(OxidbError::Io(_))), "Expected IO error for writing short data");
    if let Err(OxidbError::Io(err)) = result {
        assert!(
            err.to_string().contains("Page data length mismatch"),
            "Error message should indicate length mismatch"
        );
    } else {
        panic!("Expected IO error for short data write, got {:?}", result);
    }
    drop(dm);
    dir.close().expect("Failed to clean up database fixture directory");
}

#[test]
fn test_read_page_invalid_buffer_length() {
    let (dir, db_path) = create_temp_db_path();
    assert!(!db_path.exists());

    let mut dm = DiskManager::open(db_path.clone())
        .expect("Failed to open DiskManager for invalid buffer length test");
    dm.allocate_page().expect("Failed to allocate page for invalid buffer length test"); // Allocate PageId(0)

    let mut short_buf = vec![0u8; PAGE_SIZE - 1];
    let result = dm.read_page(PageId(0), &mut short_buf);
    assert!(
        matches!(result, Err(OxidbError::Io(_))),
        "Expected IO error for reading into short buffer"
    );
    if let Err(OxidbError::Io(err)) = result {
        assert!(
            err.to_string().contains("Page data buffer length mismatch"),
            "Error message should indicate buffer length mismatch"
        );
    } else {
        panic!("Expected IO error for short data read buffer, got {:?}", result);
    }
    drop(dm);
    dir.close().expect("Failed to clean up database fixture directory");
}
#[test]
fn failed_page_initialization_reuses_unconsumed_id() {
    let (dir, db_path) = create_temp_db_path();
    let mut disk = DiskManager::open(db_path.clone()).unwrap();
    assert_eq!(disk.allocate_page().unwrap(), PageId(0));
    disk.write_page(PageId(0), &[42; PAGE_SIZE]).unwrap();
    let before = std::fs::read(&db_path).unwrap();
    let original = disk.swap_file_for_test(std::fs::File::open(&db_path).unwrap());
    assert!(matches!(disk.allocate_page(), Err(OxidbError::Io(_))));
    drop(disk.swap_file_for_test(original));
    assert_eq!(std::fs::read(&db_path).unwrap(), before);
    assert_eq!(disk.next_page_id, PageId(1));
    assert_eq!(disk.allocate_page().unwrap(), PageId(1));
    assert_eq!(disk.next_page_id, PageId(2));
    let bytes = std::fs::read(&db_path).unwrap();
    assert_eq!(bytes.len(), 2 * PAGE_SIZE);
    assert_eq!(&bytes[..PAGE_SIZE], &[42; PAGE_SIZE]);
    assert_eq!(&bytes[PAGE_SIZE..], &[0; PAGE_SIZE]);
    drop(disk);
    dir.close().expect("Failed to clean up database fixture directory");
}

#[test]
fn reject_unallocated_writes_before_seeking() {
    for count in [0, 1, 3] {
        let (dir, db_path) = create_temp_db_path();
        let original = vec![73; PAGE_SIZE * count];
        write_new_fixture(&db_path, &original);
        let mut disk = DiskManager::open(db_path.clone()).unwrap();
        let next = count as u64;
        for id in [next, next + 7, u64::MAX] {
            assert!(disk.write_page(PageId(id), &[11; PAGE_SIZE]).is_err());
            assert_eq!(disk.db_file.stream_position().unwrap(), 0);
            assert_eq!(disk.next_page_id, PageId(next));
            assert_eq!(std::fs::read(&db_path).unwrap(), original);
        }
        assert_eq!(disk.allocate_page().unwrap(), PageId(next));
        drop(disk);
        let mut disk = DiskManager::open(db_path.clone()).unwrap();
        assert_eq!(disk.next_page_id, PageId(next + 1));
        let mut buf = [1; PAGE_SIZE];
        disk.read_page(PageId(next), &mut buf).unwrap();
        assert_eq!(buf, [0; PAGE_SIZE]);
        assert_eq!(&std::fs::read(&db_path).unwrap()[..original.len()], original);
        drop(disk);
        dir.close().expect("Failed to clean up database fixture directory");
    }
}

#[test]
fn reject_partial_tail_without_altering_the_file() {
    for len in [1, PAGE_SIZE - 1, PAGE_SIZE + 1, 3 * PAGE_SIZE - 1] {
        let (dir, db_path) = create_temp_db_path();
        let original = vec![73; len];
        write_new_fixture(&db_path, &original);
        assert!(matches!(DiskManager::open(db_path.clone()),
            Err(OxidbError::Io(e)) if e.kind() == ErrorKind::InvalidData));
        assert_eq!(std::fs::read(&db_path).unwrap(), original);
        dir.close().expect("Failed to clean up database fixture directory");
    }
}

#[test]
fn unrepresentable_page_end_never_seeks_or_advances() {
    let (dir, db_path) = create_temp_db_path();
    let mut disk = DiskManager::open(db_path.clone()).unwrap();
    for id in [i64::MAX as u64 / PAGE_SIZE as u64, u64::MAX / PAGE_SIZE as u64, u64::MAX] {
        disk.next_page_id = PageId(id);
        assert!(disk.allocate_page().is_err());
        assert_eq!(disk.db_file.stream_position().unwrap(), 0);
        assert_eq!(disk.next_page_id, PageId(id));
        assert_eq!(std::fs::metadata(&db_path).unwrap().len(), 0);
    }
    drop(disk);
    dir.close().expect("Failed to clean up database fixture directory");
}

#[test]
fn fixture_directories_keep_identical_child_names_independent() {
    let (existing_dir, existing_path) = create_temp_db_path();
    let (fresh_dir, fresh_path) = create_temp_db_path();
    assert_eq!(existing_path.file_name(), fresh_path.file_name());
    assert_ne!(existing_dir.path(), fresh_dir.path());
    assert!(!fresh_path.exists());

    // Interpose an existing three-page file at the same child name in a
    // different live fixture namespace, then open the absent child normally.
    let original = vec![73; 3 * PAGE_SIZE];
    write_new_fixture(&existing_path, &original);
    let existing = DiskManager::open(existing_path.clone()).unwrap();
    assert_eq!(existing.next_page_id, PageId(3));
    assert_eq!(std::fs::read(&existing_path).unwrap(), original);
    assert!(!fresh_path.exists());

    let mut fresh = DiskManager::open(fresh_path.clone()).unwrap();
    assert_eq!(fresh.allocate_page().unwrap(), PageId(0));
    fresh.write_page(PageId(0), &[42; PAGE_SIZE]).unwrap();
    assert_eq!(std::fs::read(&existing_path).unwrap(), original);
    drop(existing);
    existing_dir.close().unwrap();
    assert!(!existing_path.exists());
    let mut readback = [0; PAGE_SIZE];
    fresh.read_page(PageId(0), &mut readback).unwrap();
    assert_eq!(readback, [42; PAGE_SIZE]);
    drop(fresh);
    fresh_dir.close().unwrap();
    assert!(!fresh_path.exists());
}
