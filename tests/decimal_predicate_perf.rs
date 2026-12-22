use kleio::core::common::types::Decimal;
use kleio::{Connection, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

struct Counting;
static ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
#[global_allocator]
static ALLOCATOR: Counting = Counting;
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ENABLED.load(Relaxed) {
            ALLOCATIONS.fetch_add(1, Relaxed);
            BYTES.fetch_add(layout.size(), Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if ENABLED.load(Relaxed) {
            ALLOCATIONS.fetch_add(1, Relaxed);
            BYTES.fetch_add(size, Relaxed);
        }
        unsafe { System.realloc(ptr, layout, size) }
    }
}

fn measure(run: impl FnOnce() -> Vec<i64>) -> (Vec<i64>, u128, usize, usize) {
    ALLOCATIONS.store(0, Relaxed);
    BYTES.store(0, Relaxed);
    ENABLED.store(true, Relaxed);
    let start = std::time::Instant::now();
    let rows = run();
    let ns = start.elapsed().as_nanos();
    ENABLED.store(false, Relaxed);
    (rows, ns, ALLOCATIONS.load(Relaxed), BYTES.load(Relaxed))
}

#[test]
#[ignore = "manual native release comparison using synthetic profile"]
fn server_predicate_v_client_filter() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("BEGIN").unwrap();
    // Exactly one selected adjacent high value per 32 rows. Retain all source rows.
    for id in 0_i64..1024 {
        let literal = if id % 32 == 0 { "9999999999999999.9999" } else { "9999999999999999.9998" };
        let amount = Decimal::parse_literal(literal).unwrap();
        db.execute_with_params(
            "INSERT INTO samples VALUES (?,?)",
            &[Value::Integer(id), Value::Decimal(amount)],
        )
        .unwrap();
    }
    db.execute("COMMIT").unwrap();
    let threshold = Decimal::parse_literal("9999999999999999.99985").unwrap();
    let run = |db: &mut Connection, server: bool| {
        let query = if server {
            "SELECT id,amount FROM samples WHERE amount>9999999999999999.99985"
        } else {
            "SELECT id,amount FROM samples"
        };
        let mut ids: Vec<_> = db
            .query_all(query)
            .unwrap()
            .into_iter()
            .filter_map(|row| {
                let [Value::Integer(id), Value::Decimal(amount)] = row.values.as_slice() else {
                    panic!("unexpected row")
                };
                (server || *amount > threshold).then_some(*id)
            })
            .collect();
        ids.sort_unstable();
        ids
    };
    let expected: Vec<_> = (0_i64..1024).filter(|id| id % 32 == 0).collect();
    for server in [false, true] {
        assert_eq!(run(&mut db, server), expected);
    }
    for pair in 0..6 {
        for server in [pair % 2 == 1, pair % 2 == 0] {
            let (rows, ns, allocs, bytes) = measure(|| run(&mut db, server));
            assert_eq!(rows, expected);
            eprintln!("server={server} rows={} time_ns={ns} allocation_calls={allocs} requested_bytes={bytes}", rows.len());
        }
    }
}

#[test]
#[ignore = "manual native release comparison using synthetic profile"]
fn server_order_v_client_sort() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("BEGIN").unwrap();
    // Many duplicate values and exact signed coefficients, adversarial row
    // order; tie ordering is explicitly specified on the unique integer key.
    for id in 0_i64..1024 {
        let coefficient = i128::from((id * 37) % 61 - 30);
        let amount = Decimal::from_coefficient(coefficient, 4).unwrap();
        db.execute_with_params(
            "INSERT INTO samples VALUES (?,?)",
            &[Value::Integer(id), Value::Decimal(amount)],
        )
        .unwrap();
    }
    db.execute("COMMIT").unwrap();
    let run = |db: &mut Connection, server: bool| {
        let sql = if server {
            "SELECT id,amount FROM samples ORDER BY amount,id"
        } else {
            "SELECT id,amount FROM samples"
        };
        let mut rows = db.query_all(sql).unwrap();
        if !server {
            rows.sort_by(|a, b| {
                let [Value::Integer(ai), Value::Decimal(av)] = a.values.as_slice() else {
                    panic!("bad row")
                };
                let [Value::Integer(bi), Value::Decimal(bv)] = b.values.as_slice() else {
                    panic!("bad row")
                };
                av.cmp(bv).then_with(|| ai.cmp(bi))
            });
        }
        rows.into_iter()
            .map(|row| {
                let Value::Integer(id) = row.values[0] else { panic!("bad PK") };
                id
            })
            .collect::<Vec<_>>()
    };
    let mut expected: Vec<_> = (0_i64..1024).collect();
    expected.sort_by_key(|id| ((id * 37) % 61 - 30, *id));
    for server in [false, true] {
        assert_eq!(run(&mut db, server), expected);
    }
    for pair in 0..6 {
        for server in [pair % 2 == 1, pair % 2 == 0] {
            let (rows, ns, allocs, bytes) = measure(|| run(&mut db, server));
            assert_eq!(rows, expected);
            eprintln!("server_order={server} rows={} time_ns={ns} allocation_calls={allocs} requested_bytes={bytes}", rows.len());
        }
    }
}
