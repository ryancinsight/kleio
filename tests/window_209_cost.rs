#![cfg(not(target_arch = "wasm32"))]

use kleio::{Connection, QueryResult};
use mnemosyne::counting::{measure, measure_attempts, AttemptAllocator, CountingAllocator};
use std::{alloc::System, hint::black_box, time::Instant};

#[global_allocator]
static ALLOCATOR: AttemptAllocator<CountingAllocator<System>> =
    AttemptAllocator::new(CountingAllocator::new(System));

fn run(conn: &mut Connection, sql: &str, n: usize) {
    let QueryResult::Data(data) = conn.query(black_box(sql)).unwrap() else {
        panic!("expected query data");
    };
    assert_eq!(data.rows.len(), n);
    drop(black_box(data));
}

fn cost(conn: &mut Connection, sql: &str, n: usize) -> (usize, usize, u128) {
    run(conn, sql, n);
    let (((), delta), attempts) = measure_attempts(|| measure(|| run(conn, sql, n)));
    let attempts = attempts.unwrap();
    let mut times = [0; 11];
    for time in &mut times {
        let start = Instant::now();
        run(conn, sql, n);
        *time = start.elapsed().as_nanos();
    }
    times.sort_unstable();
    let ops = attempts.operations();
    let bytes = attempts.requested_bytes;
    let net = delta.bytes_retained();
    eprintln!("n={n} {sql} ops={ops} requested={bytes} net={net} median_ns={}", times[5]);
    (ops, bytes, times[5])
}

#[test]
#[ignore = "release cost comparison, run alone on a hosted runner"]
fn last_value_cost() {
    let mut previous = [0_u128; 4];
    for n in [1024_usize, 4096, 16384] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = Connection::open_sql_transactional(dir.path().join("cost")).unwrap();
        conn.execute("CREATE TABLE w (id INTEGER PRIMARY KEY, k INTEGER, g INTEGER)").unwrap();
        for start in (0..n).step_by(128) {
            let values = (start..start + 128)
                .map(|id| format!("({id}, {}, 1)", id / 64))
                .collect::<Vec<_>>()
                .join(",");
            conn.execute(&format!("INSERT INTO w (id, k, g) VALUES {values}")).unwrap();
        }
        let orders = ["ORDER BY id", "ORDER BY k", "ORDER BY g", ""];
        for (i, order) in orders.iter().enumerate() {
            let first = format!("SELECT FIRST_VALUE(id) OVER ({order}) FROM w");
            let last = format!("SELECT LAST_VALUE(id) OVER ({order}) FROM w");
            let (base_ops, base_bytes, _) = cost(&mut conn, &first, n);
            let (ops, bytes, ns) = cost(&mut conn, &last, n);
            // Allow small fixed differences in the SQL text, parser and test harness.
            assert!(ops <= base_ops + 32, "{order} n={n} ops={ops} base={base_ops}");
            assert!(bytes <= base_bytes + 4096, "{order} n={n} bytes={bytes} base={base_bytes}");
            if previous[i] != 0 {
                // A full repeated prefix scan tends toward 16x for 4x as many rows.
                assert!(ns < 12 * previous[i], "{order} n={n} ns={ns} prev={}", previous[i]);
            }
            previous[i] = ns;
        }
    }
}
