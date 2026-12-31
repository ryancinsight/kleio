use super::tests::setup_bpm;
use super::*;

#[test]
fn superseded_pool_rejects_stale_resident_read_edit_and_clean_flush() {
    let (mut first, disk, file) = setup_bpm(1);
    let (id, page) = first.new_page().unwrap();
    first.unpin_page(id, false).unwrap();
    drop(page);

    let mut second = BufferPoolManager::new(1, Arc::clone(&disk));
    let replacement = second.fetch_page(id).unwrap();
    replacement.write().unwrap()[0] = 41;
    second.unpin_page(id, true).unwrap();
    second.flush_page(id).unwrap();
    assert_eq!(std::fs::read(file.path()).unwrap()[0], 41);

    assert!(matches!(first.fetch_page(id), Err(OxidbError::LockConflict { .. })));
    let absent = CommonPageId(id.0 + 1);
    assert!(matches!(first.flush_page(absent), Err(OxidbError::LockConflict { .. })));
    assert!(matches!(first.unpin_page(absent, false), Err(OxidbError::LockConflict { .. })));
    let first = Mutex::new(first);
    let edit = BufferPoolManager::edit_existing(
        &first,
        id,
        |bytes| {
            bytes[0] = 23;
            Ok(true)
        },
        std::convert::identity,
    );
    assert!(matches!(edit, Err(OxidbError::LockConflict { .. })));
    assert!(matches!(first.lock().unwrap().flush_page(id), Err(OxidbError::LockConflict { .. })));
    assert!(matches!(
        BufferPoolManager::flush_page_shared(&first, id),
        Err(OxidbError::LockConflict { .. })
    ));
    assert_eq!(std::fs::read(file.path()).unwrap()[0], 41);
    let mut reopened = DiskManager::open(file.path().to_path_buf()).unwrap();
    let mut stored = [0; PAGE_SIZE];
    reopened.read_page(id, &mut stored).unwrap();
    assert_eq!(stored[0], 41);
}

#[test]
fn dirty_or_pinned_pool_must_quiesce_before_same_disk_handoff() {
    let (mut first, disk, file) = setup_bpm(1);
    let (id, page) = first.new_page().unwrap();
    let mut second = BufferPoolManager::new(1, Arc::clone(&disk));
    assert!(matches!(second.fetch_page(id), Err(OxidbError::LockConflict { .. })));
    page.write().unwrap()[0] = 23;
    first.unpin_page(id, true).unwrap();
    drop(page);

    assert!(matches!(second.fetch_page(id), Err(OxidbError::LockConflict { .. })));
    first.flush_page(id).unwrap();
    assert_eq!(std::fs::read(file.path()).unwrap()[0], 23);

    let replacement = second.fetch_page(id).unwrap();
    assert_eq!(replacement.read().unwrap()[0], 23);
    assert!(matches!(first.fetch_page(id), Err(OxidbError::LockConflict { .. })));
}

#[test]
fn construction_is_nonblocking_and_claim_reports_busy_or_poisoned_disk() {
    let (_first, disk, _file) = setup_bpm(1);
    let held = disk.lock().unwrap();
    let mut pending = BufferPoolManager::new(1, Arc::clone(&disk));
    assert!(matches!(pending.new_page(), Err(OxidbError::LockConflict { .. })));
    drop(held);
    pending.new_page().unwrap();

    let poison_disk = Arc::clone(&disk);
    assert!(std::thread::spawn(move || {
        let _guard = poison_disk.lock().unwrap();
        panic!("synthetic disk lock poison");
    })
    .join()
    .is_err());
    let mut poisoned = BufferPoolManager::new(1, Arc::clone(&disk));
    assert!(matches!(poisoned.new_page(), Err(OxidbError::Lock(_))));
}

#[test]
fn recovery_replacement_with_smaller_different_disk_never_indexes_old_slot() {
    let (mut first, disk, file) = setup_bpm(1);
    let (old, page) = first.new_page().unwrap();
    page.write().unwrap()[0] = 23;
    first.unpin_page(old, true).unwrap();
    let target = disk.lock().unwrap().allocate_page().unwrap();

    let (replacement, _replacement_disk, _replacement_file) = setup_bpm(0);
    let pool = Arc::new(Mutex::new(first));
    let owner = Arc::clone(&pool);
    disk.lock().unwrap().before_write = Some(Box::new(move || {
        *owner.try_lock().unwrap() = replacement;
    }));
    let result =
        BufferPoolManager::edit_existing(&pool, target, |_| Ok(false), std::convert::identity);
    assert!(matches!(result, Err(OxidbError::LockConflict { .. })));
    assert_eq!(pool.lock().unwrap().frames.len(), 0);
    assert_eq!(std::fs::read(file.path()).unwrap()[0], 23);
}

#[test]
fn unused_pool_does_not_claim_disk_for_absent_pages() {
    let (mut active, disk, _file) = setup_bpm(1);
    let (id, _) = active.new_page().unwrap();
    active.unpin_page(id, false).unwrap();
    let unused = Mutex::new(BufferPoolManager::new(1, Arc::clone(&disk)));
    let held = disk.lock().unwrap();
    BufferPoolManager::flush_page_shared(&unused, id).unwrap();
    let mut pending = unused.lock().unwrap();
    pending.flush_page(id).unwrap();
    pending.flush_all_pages().unwrap();
    drop(held);
    assert!(matches!(pending.unpin_page(id, false), Err(OxidbError::BufferPool(_))));
    pending.flush_page(id).unwrap();
    active.fetch_page(id).unwrap();
    active.unpin_page(id, false).unwrap();
}

#[test]
fn flush_rejects_replaced_device_with_matching_epoch() {
    check_replaced_device(|pool, id| pool.lock().unwrap().flush_page(id));
}

#[test]
fn shared_flush_rejects_replaced_device_with_matching_epoch() {
    check_replaced_device(BufferPoolManager::flush_page_shared);
}

fn check_replaced_device(
    flush: impl Fn(&Mutex<BufferPoolManager>, CommonPageId) -> Result<(), OxidbError>,
) {
    let (mut first, disk, original) = setup_bpm(1);
    let (id, page) = first.new_page().unwrap();
    page.write().unwrap()[0] = 23;
    first.unpin_page(id, true).unwrap();
    let (mut other, device, replacement) = setup_bpm(1);
    let (same_id, newer) = other.new_page().unwrap();
    assert_eq!(id, same_id);
    newer.write().unwrap()[0] = 41;
    other.unpin_page(id, true).unwrap();
    other.flush_page(id).unwrap();
    assert_eq!(first.disk_epoch, other.disk_epoch);
    let pool = Mutex::new(first);
    let swap = || std::mem::swap(&mut *disk.lock().unwrap(), &mut *device.lock().unwrap());
    swap();
    let result = flush(&pool, id);
    assert_eq!(std::fs::read(replacement.path()).unwrap()[0], 41);
    assert!(matches!(result, Err(OxidbError::LockConflict { .. })));
    assert_eq!(std::fs::read(original.path()).unwrap()[0], 0);
    {
        let mut owner = pool.lock().unwrap();
        assert!(matches!(owner.flush_page(id), Err(OxidbError::LockConflict { .. })));
        assert!(matches!(owner.new_page(), Err(OxidbError::LockConflict { .. })));
    }
    let stored = std::fs::read(replacement.path()).unwrap();
    assert_eq!(stored.len(), PAGE_SIZE);
    assert_eq!(stored[0], 41);
    swap();
    flush(&pool, id).unwrap();
    assert_eq!(std::fs::read(original.path()).unwrap()[0], 23);
}
