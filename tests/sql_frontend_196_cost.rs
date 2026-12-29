//! Isolated release measurements for the new grammar. Caller allocations
//! include result construction. These are request totals, not live heap.
#![cfg(not(target_arch = "wasm32"))]
use kleio::{Connection, QueryResult, Value};
use std::time::Instant;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

#[test]
#[ignore = "release scaling and allocation budgets"]
fn frontend_cost() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, k INTEGER)").unwrap();
    db.execute("PREPARE finditem (INTEGER) AS SELECT k FROM items WHERE id=$1").unwrap();
    let mut prior = [(0u128, 0usize, 0usize); 4];
    let mut start = 0;
    for n in [1024, 8192] {
        while start < n {
            let batch = (start..start + 128)
                .map(|id| format!("({id},{})", id / 32))
                .collect::<Vec<_>>()
                .join(",");
            db.execute(&format!("INSERT INTO items VALUES {batch}")).unwrap();
            start += 128;
        }
        for (i, (case, sql)) in [
            ("using", "SELECT COUNT(*) FROM items a JOIN items b USING (id)"),
            ("rollup", "SELECT COUNT(*) AS c FROM items GROUP BY ROLLUP(k) ORDER BY c"),
            ("adhoc", "SELECT k FROM items WHERE id=70"),
            ("prepared", "EXECUTE finditem(70)"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut times = Vec::new();
            let mut counts = Vec::new();
            let mut sizes = Vec::new();
            for sample in 0..12 {
                let ((ns, output), (calls, bytes)) = thread_alloc::measure(|| {
                    let begin = Instant::now();
                    let output = db.execute(sql).unwrap();
                    (begin.elapsed().as_nanos(), output)
                });
                let QueryResult::Data(data) = output else { panic!("missing {case} output") };
                assert_eq!(data.rows.len(), if i == 1 { n / 32 + 1 } else { 1 });
                for (j, row) in data.rows.iter().enumerate() {
                    let v = if i >= 2 {
                        2
                    } else if i == 1 && j < n / 32 {
                        32
                    } else {
                        n
                    };
                    assert_eq!(row.values, [Value::Integer(v as i64)]);
                }
                if sample > 0 {
                    times.push(ns);
                    counts.push(calls);
                    sizes.push(bytes);
                }
            }
            times.sort_unstable();
            counts.sort_unstable();
            sizes.sort_unstable();
            let (ns, calls, bytes) = (times[5], counts[5], sizes[5]);
            eprintln!("frontend {case} rows={n} median_ns={ns} calls={calls} requested={bytes}");
            let (old_ns, old_calls, old_bytes) = prior[i];
            if old_ns > 0 {
                let factor = if i >= 2 { 3 } else { 16 };
                assert!(
                    ns <= old_ns * factor as u128
                        && calls <= old_calls * factor
                        && bytes <= old_bytes * factor,
                    "{case} scaling"
                );
            }
            if i == 3 {
                assert!(
                    calls < prior[2].1 && bytes < prior[2].2,
                    "parsed reads must save allocations"
                );
            }
            prior[i] = (ns, calls, bytes);
        }
    }
}
