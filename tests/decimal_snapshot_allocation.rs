use kleio::core::common::types::Decimal;
use kleio::core::indexing::decimal_key::DecimalIndexComparison;
use kleio::{Connection, Value};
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
#[ignore = "manual synthetic release comparison of derived snapshots"]
fn measure_rebuild_and_lookup_vs_exact_sql_scan() {
    for (count, duplicates) in [(256_i64, false), (1024_i64, true)] {
        workload(count, duplicates);
    }
}
fn workload(count: i64, duplicates: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_decimal_transactional(dir.path().join("profile")).unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("BEGIN").unwrap();
    for id in 0_i64..count {
        db.execute_with_params(
            "INSERT INTO samples VALUES (?,?)",
            &[
                Value::Integer(id),
                Value::Decimal(
                    Decimal::from_coefficient(i128::from(if duplicates { 7 } else { id % 32 }), 4)
                        .unwrap(),
                ),
            ],
        )
        .unwrap();
    }
    db.execute("COMMIT").unwrap();
    let threshold = Decimal::parse_literal("0.0007").unwrap();
    let expected: Vec<_> = (0_i64..count).filter(|id| duplicates || id % 32 == 7).collect();
    let scan = |db: &mut Connection| {
        let mut ids: Vec<_> = db
            .query_all("SELECT id FROM samples WHERE amount=0.0007")
            .unwrap()
            .into_iter()
            .map(|row| match row.values[0] {
                Value::Integer(id) => id,
                _ => panic!("wrong PK"),
            })
            .collect();
        ids.sort_unstable();
        ids
    };
    let repeats = std::env::var("KLEIO_DECIMAL_BENCH_REPEATS")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(4_usize);
    eprintln!("workload={count}, duplicates={duplicates}");
    for pair in 0..repeats {
        if pair % 2 == 0 {
            let (rows, ns, allocs, bytes) = measure(|| scan(&mut db));
            assert_eq!(rows, expected);
            eprintln!("sql_scan rows={} ns={ns} allocs={allocs} bytes={bytes}", rows.len());
        }
        let start = std::time::Instant::now();
        ALLOCS.store(0, Relaxed);
        BYTES.store(0, Relaxed);
        ENABLED.store(true, Relaxed);
        db.with_decimal_index_snapshot("samples", "amount", false, |snapshot| {
            let rebuild_ns = start.elapsed().as_nanos();
            ENABLED.store(false, Relaxed);
            let build_allocs = ALLOCS.load(Relaxed);
            let build_bytes = BYTES.load(Relaxed);
            eprintln!(
                "snapshot_build rows={} ns={rebuild_ns} allocs={build_allocs} bytes={build_bytes}",
                snapshot.indexed_rows()
            );
            let (rows, ns, allocs, bytes) =
                measure(|| snapshot.lookup(DecimalIndexComparison::Eq, Some(threshold)).unwrap());
            assert_eq!(rows, expected);
            eprintln!("snapshot_lookup rows={} ns={ns} allocs={allocs} bytes={bytes}", rows.len());
            Ok(())
        })
        .unwrap();
        if pair % 2 == 1 {
            let (rows, ns, allocs, bytes) = measure(|| scan(&mut db));
            assert_eq!(rows, expected);
            eprintln!("sql_scan rows={} ns={ns} allocs={allocs} bytes={bytes}", rows.len());
        }
    }
}
