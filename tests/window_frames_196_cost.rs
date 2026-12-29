//! Release-only sliding frame checks. Validate each output outside the timed interval.
#![cfg(not(target_arch = "wasm32"))]

use kleio::{Connection, QueryResult, Value};
use std::time::Instant;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

fn sample(db: &mut Connection, sql: &str, n: usize, width: usize) -> (u128, usize, usize) {
    let ((ns, result), (calls, bytes)) = thread_alloc::measure(|| {
        let start = Instant::now();
        let output = db.query(sql).unwrap();
        (start.elapsed().as_nanos(), output)
    });
    let QueryResult::Data(data) = result else {
        panic!("expected rows");
    };
    assert_eq!(data.rows.len(), n);
    for (id, row) in data.rows.iter().enumerate() {
        let group = id / width;
        let lo = group.saturating_sub(128) * width;
        let hi = ((group + 65) * width).min(n);
        let sum = (lo + hi - 1) as i64 * (hi - lo) as i64 / 2;
        assert_eq!(row.values, [Value::Integer(id as i64), Value::Integer(sum)], "{sql}");
    }
    (ns, calls, bytes)
}

#[test]
#[ignore = "run alone in release mode"]
fn sliding_cost() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE cost (id INTEGER PRIMARY KEY, k INTEGER)").unwrap();
    let mut previous = [0; 3];
    let mut start = 0;
    for n in [1024, 8192, 32768] {
        while start < n {
            let values = (start..start + 128)
                .map(|i| format!("({i},{})", i / 8))
                .collect::<Vec<_>>()
                .join(",");
            db.execute(&format!("INSERT INTO cost (id,k) VALUES {values}")).unwrap();
            start += 128;
        }
        let frames = [("ROWS", "id", 1), ("RANGE", "k", 8), ("GROUPS", "k", 8)];
        let mut baseline = None;
        for (idx, (unit, key, width)) in frames.into_iter().enumerate() {
            let sql = format!(
                "SELECT id, SUM(id) OVER (ORDER BY {key} {unit} BETWEEN 128 PRECEDING \
                 AND 64 FOLLOWING) FROM cost ORDER BY id"
            );
            sample(&mut db, &sql, n, width);
            let mut samples = [(); 7].map(|_| sample(&mut db, &sql, n, width));
            samples.sort_unstable();
            let (ns, calls, bytes) = samples[3];
            eprintln!("frame={unit} n={n} median_ns={ns} calls={calls} requested={bytes}");
            let (base_calls, base_bytes) = *baseline.get_or_insert((calls, bytes));
            assert!(calls <= base_calls + 8 && bytes <= base_bytes + 2048);
            let factor = if n == 8192 { 16 } else { 10 };
            assert!(previous[idx] == 0 || ns < previous[idx] * factor);
            previous[idx] = ns;
        }
    }
}
