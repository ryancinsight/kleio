#![cfg(not(target_arch = "wasm32"))]

use kleio::core::common::types::PageId;
use kleio::core::storage::engine::{
    buffer_pool_manager::BufferPoolManager, disk_manager::DiskManager, page::PAGE_SIZE,
};
use std::sync::{Arc, Mutex};
use std::time::Instant;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;
use thread_alloc::measure;

fn setup() -> (tempfile::NamedTempFile, Arc<Mutex<DiskManager>>, BufferPoolManager) {
    let file = tempfile::NamedTempFile::new().unwrap();
    let disk = Arc::new(Mutex::new(DiskManager::open(file.path().to_path_buf()).unwrap()));
    let pool = BufferPoolManager::new(1, Arc::clone(&disk));
    (file, disk, pool)
}

fn sample(f: impl FnOnce()) -> (u128, usize, usize) {
    let (ns, (calls, bytes)) = measure(|| {
        let start = Instant::now();
        f();
        start.elapsed().as_nanos()
    });
    (ns, calls, bytes)
}

fn calibrate_counter() {
    use std::alloc::{alloc, dealloc, Layout};
    use std::hint::black_box;
    let ((), counts) = measure(|| {
        let layout = Layout::from_size_align(128, 8).unwrap();
        unsafe {
            let ptr = black_box(alloc(layout));
            assert!(!ptr.is_null());
            ptr.write_volatile(42);
            dealloc(ptr, layout);
        }
    });
    assert_eq!(counts, (1, 128));
    eprintln!("buffer allocator positive control calls={} requested_bytes={}", counts.0, counts.1);
}

#[test]
#[ignore = "manual same-runner release comparison of synchronous buffer paths"]
fn buffer_successful_hot_paths() {
    calibrate_counter();
    for round in 0..5 {
        for mode in ["hit", "clean_miss", "dirty_miss", "new_page"] {
            let (file, disk, mut pool) = setup();
            let n = match mode {
                "hit" => 100_000,
                "new_page" => 256,
                _ => 2_000,
            };
            let mut expected = [0u8; 2];
            if mode != "new_page" {
                for id in [0usize, 1] {
                    let mut disk = disk.lock().unwrap();
                    assert_eq!(disk.allocate_page().unwrap(), PageId(id as u64));
                    expected[id] = id as u8 + 10;
                    disk.write_page(PageId(id as u64), &[expected[id]; PAGE_SIZE]).unwrap();
                }
                pool.fetch_page(PageId(0)).unwrap();
                pool.unpin_page(PageId(0), false).unwrap();
            }
            let (ns, calls, bytes) = sample(|| {
                for i in 0..n {
                    if mode == "new_page" {
                        let (id, arc) = pool.new_page().unwrap();
                        assert_eq!(id, PageId(i as u64));
                        assert!(arc.read().unwrap().iter().all(|byte| *byte == 0));
                        pool.unpin_page(id, false).unwrap();
                    } else {
                        let id = if mode == "hit" { 0 } else { (i + 1) % 2 };
                        let arc = pool.fetch_page(PageId(id as u64)).unwrap();
                        let dirty = mode == "dirty_miss";
                        if dirty {
                            let mut data = arc.write().unwrap();
                            assert_eq!(data[0], expected[id]);
                            assert_eq!(data[PAGE_SIZE - 1], expected[id]);
                            let next = (i % 251) as u8;
                            data.fill(next);
                            expected[id] = next;
                        } else {
                            let data = arc.read().unwrap();
                            assert_eq!(data[0], expected[id]);
                            assert_eq!(data[PAGE_SIZE - 1], expected[id]);
                        }
                        pool.unpin_page(PageId(id as u64), dirty).unwrap();
                    }
                }
            });
            if mode == "new_page" {
                assert_eq!(std::fs::metadata(file.path()).unwrap().len(), (n * PAGE_SIZE) as u64);
                assert!(std::fs::read(file.path()).unwrap().iter().all(|x| *x == 0));
            } else {
                pool.flush_all_pages().unwrap();
                for (id, &byte) in expected.iter().enumerate() {
                    let mut bytes = [0; PAGE_SIZE];
                    disk.lock().unwrap().read_page(PageId(id as u64), &mut bytes).unwrap();
                    assert_eq!(bytes, [byte; PAGE_SIZE]);
                }
            }
            eprintln!("buffer round={round} mode={mode} operations={n} ns={ns} allocation_calls={calls} requested_bytes={bytes}");
        }
    }
}

#[test]
#[ignore = "manual candidate-only release measurement of held-page Busy rejection"]
fn buffer_busy_rejection_cost() {
    calibrate_counter();
    let (file, disk, mut pool) = setup();
    let (old, data) = pool.new_page().unwrap();
    data.write().unwrap()[0] = 42;
    pool.unpin_page(old, true).unwrap();
    let target = disk.lock().unwrap().allocate_page().unwrap();
    let before = std::fs::read(file.path()).unwrap();
    let held = data.read().unwrap();
    for round in 0..5 {
        let (ns, calls, bytes) = sample(|| {
            for _ in 0..10_000 {
                assert!(matches!(
                    pool.fetch_page(target),
                    Err(kleio::OxidbError::LockConflict { .. })
                ));
                assert!(matches!(pool.new_page(), Err(kleio::OxidbError::LockConflict { .. })));
            }
        });
        eprintln!("buffer busy round={round} operations=20000 ns={ns} allocation_calls={calls} requested_bytes={bytes}");
    }
    drop(held);
    assert_eq!(std::fs::read(file.path()).unwrap(), before);
    assert_eq!(pool.new_page().unwrap().0, PageId(target.0 + 1));
}

#[test]
fn warmed_flush_paths_do_not_allocate_page_lists() {
    calibrate_counter();
    let (file, _disk, pool) = setup();
    let pool = Mutex::new(pool);
    // Set up through the caller's mutex so its first use is part of setup.
    let id = {
        let mut guard = pool.lock().unwrap();
        let (id, data) = guard.new_page().unwrap();
        data.write().unwrap()[0] = 17;
        guard.unpin_page(id, true).unwrap();
        id
    };
    let (result, counts) = measure(|| BufferPoolManager::flush_page_shared(&pool, id));
    result.unwrap();
    assert_eq!(counts, (0, 0));
    assert_eq!(std::fs::read(file.path()).unwrap()[0], 17);

    let mut guard = pool.lock().unwrap();
    guard.fetch_page(id).unwrap().write().unwrap()[0] = 42;
    guard.unpin_page(id, true).unwrap();
    let (result, counts) = measure(|| guard.flush_all_pages());
    result.unwrap();
    assert_eq!(counts, (0, 0));
    assert_eq!(std::fs::read(file.path()).unwrap()[0], 42);
}

#[test]
fn fresh_page_admission_has_no_retained_generation_allocation() {
    calibrate_counter();
    let (_file, disk, mut pool) = setup();
    // Include the very first fetch, then distinct misses at fixed capacity.
    for byte in 1..=128 {
        let id = disk.lock().unwrap().allocate_page().unwrap();
        disk.lock().unwrap().write_page(id, &[byte; PAGE_SIZE]).unwrap();
        let (result, counts) = measure(|| pool.fetch_page(id));
        let page = result.unwrap();
        assert_eq!(page.read().unwrap()[0], byte);
        assert_eq!(counts, (0, 0));
        pool.unpin_page(id, false).unwrap();
    }
}
