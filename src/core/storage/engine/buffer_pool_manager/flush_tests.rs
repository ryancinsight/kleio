use super::tests::setup_bpm;
use super::*;

#[test]
fn overlapping_flushes_count_the_same_dirty_page_once() {
    let (mut pool, disk, file) = setup_bpm(2);
    let (a, first) = pool.new_page().unwrap();
    first.write().unwrap()[0] = 23;
    pool.unpin_page(a, true).unwrap();
    let (b, second) = pool.new_page().unwrap();
    second.write().unwrap()[0] = 41;
    pool.unpin_page(b, true).unwrap();
    let owner = Mutex::new(pool);
    // A second caller finishes between the first write and clean publication.
    BufferPoolManager::flush_shared_inner(&owner, a, || {
        BufferPoolManager::flush_page_shared(&owner, a).unwrap();
    })
    .unwrap();
    let mut successor = BufferPoolManager::new(1, disk);
    assert!(matches!(successor.fetch_page(b), Err(OxidbError::LockConflict { .. })));
    BufferPoolManager::flush_page_shared(&owner, b).unwrap();
    assert_eq!(successor.fetch_page(b).unwrap().read().unwrap()[0], 41);
    assert_eq!(std::fs::read(file.path()).unwrap()[0], 23);
}

#[test]
fn shared_flush_write_failure_preserves_dirty_owner_for_retry() {
    let (mut pool, disk, file) = setup_bpm(1);
    let (id, page) = pool.new_page().unwrap();
    page.write().unwrap()[0] = 73;
    pool.unpin_page(id, true).unwrap();
    let pool = Mutex::new(pool);

    let original =
        disk.lock().unwrap().swap_file_for_test(std::fs::File::open(file.path()).unwrap());
    let result = BufferPoolManager::flush_page_shared(&pool, id);
    disk.lock().unwrap().swap_file_for_test(original);
    assert!(matches!(result, Err(OxidbError::Io(_))));
    let guard = pool.lock().unwrap();
    assert!(guard.frames[guard.page_table[&id]].lock().unwrap().is_dirty);
    drop(guard);
    assert_eq!(std::fs::read(file.path()).unwrap()[0], 0);

    BufferPoolManager::flush_page_shared(&pool, id).unwrap();
    assert_eq!(std::fs::read(file.path()).unwrap()[0], 73);
    assert!(!pool.lock().unwrap().frames[0].lock().unwrap().is_dirty);
}

#[test]
fn flush_all_retries_only_unwritten_dirty_frames() {
    let (mut pool, disk, file) = setup_bpm(2);
    let (a, first) = pool.new_page().unwrap();
    first.write().unwrap()[0] = 17;
    pool.unpin_page(a, true).unwrap();
    let (b, second) = pool.new_page().unwrap();
    second.write().unwrap()[0] = 42;
    pool.unpin_page(b, true).unwrap();
    let held = second.write().unwrap();
    assert!(matches!(pool.flush_all_pages(), Err(OxidbError::LockConflict { .. })));
    drop(held);
    assert_eq!(pool.dirty_count, 1);
    assert!(!pool.frames[pool.page_table[&a]].lock().unwrap().is_dirty);
    let stored = std::fs::read(file.path()).unwrap();
    assert_eq!((stored[0], stored[PAGE_SIZE]), (17, 0));
    let original =
        disk.lock().unwrap().swap_file_for_test(std::fs::File::open(file.path()).unwrap());
    let result = pool.flush_all_pages();
    disk.lock().unwrap().swap_file_for_test(original);
    assert!(matches!(result, Err(OxidbError::Io(_))));
    assert!(pool.frames[pool.page_table[&b]].lock().unwrap().is_dirty);
    assert_eq!(pool.dirty_count, 1);
    let _held = first.write().unwrap();
    pool.flush_all_pages().unwrap();
    assert_eq!(pool.dirty_count, 0);
    let stored = std::fs::read(file.path()).unwrap();
    assert_eq!((stored[0], stored[PAGE_SIZE]), (17, 42));
}
