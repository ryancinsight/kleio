use super::*;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
struct PoolState {
    map: HashMap<CommonPageId, usize>,
    free: VecDeque<usize>,
    fifo: VecDeque<usize>,
    frames: Vec<(Option<CommonPageId>, u32, bool, [u8; PAGE_SIZE])>,
}

fn snapshot(pool: &BufferPoolManager) -> PoolState {
    PoolState {
        map: pool.page_table.clone(),
        free: pool.free_list.clone(),
        fifo: pool.replacer_queue.clone(),
        frames: pool
            .frames
            .iter()
            .map(|frame| {
                let frame = frame.lock().unwrap();
                let data = *frame.data.read().unwrap_or_else(|poison| poison.into_inner());
                (frame.page_id, frame.pin_count, frame.is_dirty, data)
            })
            .collect(),
    }
}

#[test]
fn held_guards_fail_fast_before_any_buffer_or_disk_publication() {
    for mode in [
        "flush_dirty_write",
        "fetch_clean_read",
        "fetch_dirty_read",
        "fetch_dirty_write",
        "new_dirty_read",
        "new_clean_write",
    ] {
        let (mut pool, disk, file) = setup_bpm(2);
        let (old, data) = pool.new_page().unwrap();
        let dirty = !mode.contains("clean");
        if dirty {
            data.write().unwrap()[0] = 42;
        }
        pool.unpin_page(old, dirty).unwrap();
        let (sibling, sibling_data) = pool.new_page().unwrap();
        sibling_data.write().unwrap()[0] = 77;
        pool.unpin_page(sibling, true).unwrap();
        let target = disk.lock().unwrap().allocate_page().unwrap();
        disk.lock().unwrap().write_page(target, &[99; PAGE_SIZE]).unwrap();
        let before = snapshot(&pool);
        let disk_before = std::fs::read(file.path()).unwrap();
        let pool = Arc::new(Mutex::new(pool));

        let read_guard;
        let write_guard;
        if mode.ends_with("read") {
            read_guard = Some(data.read().unwrap());
            write_guard = None;
        } else {
            write_guard = Some(data.write().unwrap());
            read_guard = None;
        }
        let (entered_tx, entered_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let worker_pool = Arc::clone(&pool);
        let worker = std::thread::spawn(move || {
            let mut pool = worker_pool.lock().unwrap();
            entered_tx.send(()).unwrap();
            let start = Instant::now();
            let result = if mode.starts_with("flush") {
                pool.flush_page(old)
            } else if mode.starts_with("new") {
                pool.new_page().map(|_| ())
            } else {
                pool.fetch_page(target).map(|_| ())
            };
            result_tx.send((result, start.elapsed())).unwrap();
        });
        let entered = entered_rx.recv_timeout(Duration::from_secs(5));
        let result = result_rx.recv_timeout(Duration::from_secs(2));
        let disk_while_held = std::fs::read(file.path()).unwrap();
        // Release before asserting; the watchdog cannot strand a regressed
        // worker that has accidentally blocked on the page guard.
        drop(read_guard);
        drop(write_guard);
        worker.join().unwrap();
        assert!(entered.is_ok());
        let (result, elapsed) = result.expect("operation returned before page-guard release");
        eprintln!("busy mode={mode} elapsed={elapsed:?}");
        assert!(matches!(result, Err(OxidbError::LockConflict { .. })), "{mode}: {result:?}");
        assert_eq!(disk_before, disk_while_held, "disk changed before Busy: {mode}");
        assert_eq!(disk_before, std::fs::read(file.path()).unwrap(), "disk changed: {mode}");

        let mut pool = pool.lock().unwrap();
        assert_eq!(snapshot(&pool), before, "metadata, queues, mapping or data changed: {mode}");
        assert!(Arc::ptr_eq(&pool.frames[before.map[&old]].lock().unwrap().data, &data));
        if mode.starts_with("flush") {
            pool.flush_page(old).unwrap();
            assert!(!pool.frames[before.map[&old]].lock().unwrap().is_dirty);
            assert_eq!(pool.page_table, before.map);
            assert_eq!(pool.replacer_queue, before.fifo);
        } else {
            let (loaded, arc) = if mode.starts_with("new") {
                let (id, arc) = pool.new_page().unwrap();
                assert_eq!(id, CommonPageId(target.0 + 1), "Busy consumed a page ID");
                assert_eq!(*arc.read().unwrap(), [0; PAGE_SIZE]);
                (id, arc)
            } else {
                let arc = pool.fetch_page(target).unwrap();
                assert_eq!(*arc.read().unwrap(), [99; PAGE_SIZE]);
                (target, arc)
            };
            assert!(!pool.page_table.contains_key(&old));
            assert_eq!(pool.page_table[&loaded], before.map[&old]);
            assert_eq!(pool.replacer_queue, VecDeque::from([before.map[&sibling]]));
            assert!(Arc::ptr_eq(&arc, &data));
            assert_eq!(pool.frames[before.map[&old]].lock().unwrap().pin_count, 1);
            let expected_len =
                disk_before.len() + if mode.starts_with("new") { PAGE_SIZE } else { 0 };
            assert_eq!(std::fs::metadata(file.path()).unwrap().len(), expected_len as u64);
        }
        let mut bytes = [0u8; PAGE_SIZE];
        disk.lock().unwrap().read_page(old, &mut bytes).unwrap();
        assert_eq!(bytes[0], if dirty { 42 } else { 0 });
        assert_eq!(sibling_data.read().unwrap()[0], 77);
        assert!(pool.frames[before.map[&sibling]].lock().unwrap().is_dirty);
    }
}

#[test]
fn compatible_dirty_reader_and_clean_writer_flush_semantics_remain() {
    let (mut pool, disk, _file) = setup_bpm(1);
    let (page, data) = pool.new_page().unwrap();
    data.write().unwrap()[0] = 42;
    pool.unpin_page(page, true).unwrap();
    let read = data.read().unwrap();
    pool.flush_page(page).unwrap();
    assert_eq!(read[0], 42);
    drop(read);
    assert!(!pool.frames[pool.page_table[&page]].lock().unwrap().is_dirty);
    let write = data.write().unwrap();
    pool.flush_page(page).unwrap(); // clean page needs no data lock
    drop(write);
    let mut bytes = [0; PAGE_SIZE];
    disk.lock().unwrap().read_page(page, &mut bytes).unwrap();
    assert_eq!(bytes[0], 42);
}

#[test]
fn poisoned_page_rejected_without_remap_or_disk_write() {
    let (mut pool, disk, file) = setup_bpm(1);
    let (old, data) = pool.new_page().unwrap();
    data.write().unwrap()[0] = 42;
    pool.unpin_page(old, true).unwrap();
    let target = disk.lock().unwrap().allocate_page().unwrap();
    let victim = Arc::clone(&data);
    let poison = std::thread::spawn(move || {
        let _guard = victim.write().unwrap();
        panic!("synthetic page lock poison");
    });
    assert!(poison.join().is_err());
    let before = snapshot(&pool);
    let disk_before = std::fs::read(file.path()).unwrap();
    assert!(matches!(pool.fetch_page(old), Err(OxidbError::Lock(_))));
    assert!(matches!(pool.fetch_page(target), Err(OxidbError::Lock(_))));
    assert!(matches!(pool.flush_page(old), Err(OxidbError::Lock(_))));
    assert!(matches!(pool.new_page(), Err(OxidbError::Lock(_))));
    assert_eq!(snapshot(&pool), before);
    assert_eq!(std::fs::read(file.path()).unwrap(), disk_before);
    // The test knows the synthetic bytes; the production pool does not clear
    // poisoned locks itself or infer recovery.
    data.clear_poison();
    assert_eq!(pool.new_page().unwrap().0, CommonPageId(target.0 + 1));
    let mut bytes = [0; PAGE_SIZE];
    disk.lock().unwrap().read_page(old, &mut bytes).unwrap();
    assert_eq!(bytes[0], 42);
}

#[test]
fn partial_read_and_real_write_failure_leave_exact_fifo_and_retry_id() {
    for mode in ["partial_read", "dirty_writeback", "dirty_flush", "dirty_new", "clean_new"] {
        let (mut pool, disk, file) = setup_bpm(2);
        let (old, data) = pool.new_page().unwrap();
        let dirty = mode != "clean_new";
        if dirty {
            data.write().unwrap()[0] = 42;
        }
        pool.unpin_page(old, dirty).unwrap();
        let (sibling, _) = pool.new_page().unwrap();
        pool.unpin_page(sibling, false).unwrap();
        let target = disk.lock().unwrap().allocate_page().unwrap();
        disk.lock().unwrap().write_page(target, &[99; PAGE_SIZE]).unwrap();
        let before = snapshot(&pool);
        if mode == "partial_read" {
            std::fs::OpenOptions::new()
                .write(true)
                .open(file.path())
                .unwrap()
                .set_len(target.0 * PAGE_SIZE as u64 + 128)
                .unwrap();
        }
        let disk_before = std::fs::read(file.path()).unwrap();
        let original = if mode != "partial_read" {
            Some(disk.lock().unwrap().swap_file_for_test(std::fs::File::open(file.path()).unwrap()))
        } else {
            None
        };
        let result = if mode.ends_with("new") {
            pool.new_page().map(|_| ())
        } else if mode == "dirty_flush" {
            pool.flush_page(old)
        } else {
            pool.fetch_page(target).map(|_| ())
        };
        if let Some(original) = original {
            disk.lock().unwrap().swap_file_for_test(original);
        }
        assert!(matches!(result, Err(OxidbError::Io(_))), "{mode}: {result:?}");
        assert_eq!(snapshot(&pool), before, "pool changed: {mode}");
        assert_eq!(std::fs::read(file.path()).unwrap(), disk_before, "disk changed: {mode}");
        if mode == "partial_read" {
            disk.lock().unwrap().write_page(target, &[99; PAGE_SIZE]).unwrap();
        }
        if mode.ends_with("new") {
            let (id, arc) = pool.new_page().unwrap();
            assert_eq!(id, CommonPageId(target.0 + 1), "failed I/O consumed ID");
            assert_eq!(*arc.read().unwrap(), [0; PAGE_SIZE]);
        } else if mode == "dirty_flush" {
            pool.flush_page(old).unwrap();
            assert!(!pool.frames[pool.page_table[&old]].lock().unwrap().is_dirty);
        } else {
            assert_eq!(*pool.fetch_page(target).unwrap().read().unwrap(), [99; PAGE_SIZE]);
            assert!(!pool.page_table.contains_key(&old));
            assert!(pool.page_table.contains_key(&sibling));
        }
        let mut bytes = [0; PAGE_SIZE];
        disk.lock().unwrap().read_page(old, &mut bytes).unwrap();
        assert_eq!(bytes[0], if dirty { 42 } else { 0 });
    }
}

#[test]
fn poisoned_clean_flush_is_noop_and_busy_capacity_does_not_allocate() {
    let (mut pool, disk, file) = setup_bpm(1);
    let (old, data) = pool.new_page().unwrap();
    // No frame can be selected while old is pinned; even this preflight
    // error must not consume or initialize a new disk page.
    let before = snapshot(&pool);
    let disk_before = std::fs::read(file.path()).unwrap();
    assert!(matches!(pool.new_page(), Err(OxidbError::BufferPool(_))));
    assert_eq!(snapshot(&pool), before);
    assert_eq!(std::fs::read(file.path()).unwrap(), disk_before);
    pool.unpin_page(old, false).unwrap();
    let victim = Arc::clone(&data);
    assert!(std::thread::spawn(move || {
        let _guard = victim.write().unwrap();
        panic!("synthetic clean page poison");
    })
    .join()
    .is_err());
    let before = snapshot(&pool);
    pool.flush_page(old).unwrap(); // clean no-op needs no data access
    assert!(matches!(pool.fetch_page(old), Err(OxidbError::Lock(_))));
    assert!(matches!(pool.new_page(), Err(OxidbError::Lock(_))));
    assert_eq!(snapshot(&pool), before);
    assert_eq!(std::fs::read(file.path()).unwrap(), disk_before);
    data.clear_poison();
    let (next, arc) = pool.new_page().unwrap();
    assert_eq!(next, CommonPageId(old.0 + 1));
    assert_eq!(*arc.read().unwrap(), [0; PAGE_SIZE]);
    assert_eq!(std::fs::metadata(file.path()).unwrap().len(), 2 * PAGE_SIZE as u64);
    let mut stored = [1; PAGE_SIZE];
    disk.lock().unwrap().read_page(next, &mut stored).unwrap();
    assert_eq!(stored, [0; PAGE_SIZE]);
}

#[test]
fn recovery_owns_no_transferable_pin_or_blocking_disk_wait() {
    let (mut pool, disk, _file) = setup_bpm(1);
    let (old, page) = pool.new_page().unwrap();
    let next = disk.lock().unwrap().allocate_page().unwrap();
    pool.unpin_page(old, false).unwrap();
    let pool = Mutex::new(pool);
    let apply = |id| {
        BufferPoolManager::edit_existing(
            &pool,
            id,
            |bytes| {
                assert!(pool.try_lock().is_err());
                bytes[0] = 55;
                Ok(true)
            },
            std::convert::identity,
        )
    };
    let held = page.read().unwrap();
    assert!(matches!(apply(old), Err(OxidbError::LockConflict { .. })));
    drop(held);
    drop(page);
    let busy = disk.lock().unwrap();
    apply(old).unwrap();
    let before = snapshot(&pool.lock().unwrap());
    assert!(matches!(apply(next), Err(OxidbError::LockConflict { .. })));
    assert!(matches!(pool.lock().unwrap().flush_page(old), Err(OxidbError::LockConflict { .. })));
    assert!(matches!(pool.lock().unwrap().new_page(), Err(OxidbError::LockConflict { .. })));
    assert_eq!(snapshot(&pool.lock().unwrap()), before);
    drop(busy);
    assert!(pool.lock().unwrap().unpin_page(old, false).is_err());
    apply(next).unwrap();
    let mut bytes = [0; PAGE_SIZE];
    disk.lock().unwrap().read_page(old, &mut bytes).unwrap();
    assert_eq!(bytes[0], 55);
    assert!(pool.lock().unwrap().unpin_page(next, false).is_err());
    pool.lock().unwrap().flush_page(next).unwrap();
    disk.lock().unwrap().read_page(next, &mut bytes).unwrap();
    assert_eq!(bytes[0], 55);
}

#[test]
fn recovery_rejects_outstanding_victim_aliases_and_exhausted_manual_pins() {
    let (mut pool, disk, _file) = setup_bpm(1);
    let (first, page) = pool.new_page().unwrap();
    let second = disk.lock().unwrap().allocate_page().unwrap();
    let weak = Arc::downgrade(&page);
    pool.unpin_page(first, false).unwrap();
    let pool = Mutex::new(pool);
    let apply =
        || BufferPoolManager::edit_existing(&pool, second, |_| Ok(false), std::convert::identity);
    assert!(apply().is_err());
    drop(page);
    assert!(apply().is_err());
    drop(weak);
    apply().unwrap();
    let mut pool = pool.lock().unwrap();
    drop(pool.fetch_page(second).unwrap());
    pool.frames[0].lock().unwrap().pin_count = u32::MAX;
    let before = snapshot(&pool);
    assert!(pool.fetch_page(second).is_err());
    assert_eq!(snapshot(&pool), before);
}

#[test]
fn staged_recovery_releases_manager_and_rechecks_a_reused_victim() {
    let (mut pool, disk, file) = setup_bpm(2);
    let (old, data) = pool.new_page().unwrap();
    data.write().unwrap()[9] = 71;
    drop(data);
    pool.unpin_page(old, true).unwrap();
    let (other, data) = pool.new_page().unwrap();
    drop(data);
    pool.unpin_page(other, false).unwrap();
    let incoming = disk.lock().unwrap().allocate_page().unwrap();
    let pool = Arc::new(Mutex::new(pool));
    let owner = Arc::clone(&pool);
    let (entered, paused) = mpsc::channel();
    let (resume, waiting) = mpsc::channel();
    let waiting = Mutex::new(waiting);
    let limit = Duration::from_secs(10);
    disk.lock().unwrap().before_read = Some(Box::new(move || {
        entered.send(()).unwrap();
        waiting.into_inner().unwrap().recv_timeout(limit).unwrap();
    }));
    let reader = std::thread::spawn(move || {
        BufferPoolManager::edit_existing(
            &owner,
            incoming,
            |_| -> Result<bool, OxidbError> {
                Err(OxidbError::BufferPool("Edited a changed victim before revalidation".into()))
            },
            std::convert::identity,
        )
    });
    paused.recv_timeout(limit).unwrap();
    assert!(disk.try_lock().is_err());
    let old_handle = {
        let mut guard = pool.try_lock().expect("disk read must release the manager");
        let unrelated = guard.fetch_page(other).unwrap();
        assert_eq!(unrelated.try_read().unwrap()[9], 0);
        guard.unpin_page(other, false).unwrap();
        guard.fetch_page(old).unwrap()
    };
    resume.send(()).unwrap();
    assert!(matches!(reader.join().unwrap(), Err(OxidbError::LockConflict { .. })));
    assert_eq!(old_handle.read().unwrap()[9], 71);
    drop(old_handle);
    {
        let mut guard = pool.lock().unwrap();
        assert!(!guard.page_table.contains_key(&incoming));
        guard.unpin_page(old, false).unwrap();
        guard.flush_page(old).unwrap();
    }
    assert_eq!(std::fs::read(file.path()).unwrap()[9], 71);
    BufferPoolManager::edit_existing(&pool, incoming, |_| Ok(false), std::convert::identity)
        .unwrap();
}

#[test]
fn shared_flush_releases_manager_but_holds_page_until_publication() {
    let (mut pool, disk, file) = setup_bpm(2);
    let (dirty, page) = pool.new_page().unwrap();
    page.write().unwrap()[9] = 71;
    pool.unpin_page(dirty, true).unwrap();
    let (other, _) = pool.new_page().unwrap();
    pool.unpin_page(other, false).unwrap();
    let pool = Arc::new(Mutex::new(pool));

    let held = page.write().unwrap();
    let busy = BufferPoolManager::flush_page_shared(&pool, dirty);
    assert!(matches!(busy, Err(OxidbError::LockConflict { .. })));
    drop(held);
    let before = snapshot(&pool.lock().unwrap());
    let device = disk.lock().unwrap();
    let busy = BufferPoolManager::flush_page_shared(&pool, dirty);
    assert!(matches!(busy, Err(OxidbError::LockConflict { .. })));
    BufferPoolManager::flush_page_shared(&pool, other).unwrap();
    drop(device);
    assert_eq!(snapshot(&pool.lock().unwrap()), before);

    let owner = Arc::clone(&pool);
    disk.lock().unwrap().before_write = Some(Box::new(move || {
        let mut guard = owner.try_lock().expect("disk write must release the manager");
        assert!(page.try_write().is_err());
        let unrelated = guard.fetch_page(other).unwrap();
        assert_eq!(unrelated.try_read().unwrap()[9], 0);
        guard.unpin_page(other, false).unwrap();
    }));
    BufferPoolManager::flush_page_shared(&pool, dirty).unwrap();
    assert!(disk.lock().unwrap().before_write.is_none());
    assert_eq!(std::fs::read(file.path()).unwrap()[9], 71);
    let after = snapshot(&pool.lock().unwrap());
    let mut expected = before;
    expected.frames[expected.map[&dirty]].2 = false;
    assert_eq!(after, expected);
}

#[test]
fn shared_flush_cannot_clear_a_replacement_pools_dirty_bit() {
    let (mut first, disk, _file) = setup_bpm(1);
    let (id, page) = first.new_page().unwrap();
    page.write().unwrap()[0] = 23;
    first.unpin_page(id, true).unwrap();
    let (mut second, _disk, file) = setup_bpm(1);
    let (same_id, other) = second.new_page().unwrap();
    assert_eq!(same_id, id);
    other.write().unwrap()[0] = 41;
    second.unpin_page(id, true).unwrap();
    let pool = Arc::new(Mutex::new(first));
    let owner = Arc::clone(&pool);
    disk.lock().unwrap().before_write = Some(Box::new(move || {
        *owner.try_lock().unwrap() = second;
    }));
    let result = BufferPoolManager::flush_page_shared(&pool, id);
    assert!(matches!(result, Err(OxidbError::LockConflict { .. })));
    assert_eq!(std::fs::read(file.path()).unwrap()[0], 0);
    BufferPoolManager::flush_page_shared(&pool, id).unwrap();
    assert_eq!(std::fs::read(file.path()).unwrap()[0], 41);
}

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
