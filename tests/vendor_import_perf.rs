use kleio::Connection;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
struct Counting;
static ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
#[global_allocator]
static ALLOCATOR: Counting = Counting;
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ENABLED.load(Relaxed) {
            ALLOCS.fetch_add(1, Relaxed);
            BYTES.fetch_add(layout.size(), Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if ENABLED.load(Relaxed) {
            ALLOCS.fetch_add(1, Relaxed);
            BYTES.fetch_add(size, Relaxed);
        }
        unsafe { System.realloc(ptr, layout, size) }
    }
}
fn measure<T>(work: impl FnOnce() -> T) -> (T, u128, usize, usize) {
    ALLOCS.store(0, Relaxed);
    BYTES.store(0, Relaxed);
    ENABLED.store(true, Relaxed);
    let start = std::time::Instant::now();
    let result = work();
    let ns = start.elapsed().as_nanos();
    ENABLED.store(false, Relaxed);
    (result, ns, ALLOCS.load(Relaxed), BYTES.load(Relaxed))
}

#[test]
#[ignore = "manual release import/preflight measurement on synthetic data"]
fn synthetic_vendor_import_and_late_preflight_failure_cost() {
    use std::fmt::Write;
    let dir = tempfile::tempdir().unwrap();
    let mut manifest: serde_json::Value = serde_json::from_slice(include_bytes!(
        "fixtures/logical-migration/v1/import-manifest.json"
    ))
    .unwrap();
    manifest["row_count"] = 256.into();
    let manifest = serde_json::to_vec(&manifest).unwrap();
    let mut projection = String::new();
    for id in 0..256 {
        writeln!(&mut projection, "{id}\t{id}.0000\tT4E554C4C").unwrap();
    }
    let invalid = projection.replace("255\t255.0000", "255\t255.00001");
    for pair in 0..3 {
        let absent = dir.path().join(format!("bad{pair}"));
        let (result, ns, allocs, bytes) = measure(|| {
            Connection::migrate_vendor_logical_v1(&manifest, invalid.as_bytes(), &absent)
        });
        assert!(result.is_err());
        assert!(!absent.exists());
        eprintln!("invalid_late_preflight rows=256 ns={ns} allocations={allocs} bytes={bytes}");
        let destination = dir.path().join(format!("good{pair}"));
        let (receipt, ns, allocs, bytes) = measure(|| {
            Connection::migrate_vendor_logical_v1(&manifest, projection.as_bytes(), &destination)
        });
        let receipt = receipt.unwrap();
        assert_eq!(receipt.rows, 256);
        let mut db = Connection::open_decimal_transactional(&receipt.profile_directory).unwrap();
        assert_eq!(db.query_all("SELECT id FROM ledger").unwrap().len(), 256);
        eprintln!("verified_import rows=256 ns={ns} allocations={allocs} bytes={bytes}");
    }
}
