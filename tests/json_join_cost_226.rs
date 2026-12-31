#![cfg(not(target_arch = "wasm32"))]
use kleio::{Connection, QueryResult, Value};
use mnemosyne::counting::{measure_attempts, AttemptAllocator};
use std::{alloc::System, hint::black_box, time::Instant};

#[global_allocator]
static ALLOCATOR: AttemptAllocator<System> = AttemptAllocator::new(System);

const QUERY: &str = "SELECT l.lid, r.rid FROM l JOIN r ON l.k = r.k ORDER BY l.lid";

fn rows(conn: &mut Connection) -> Vec<Vec<Value>> {
    let QueryResult::Data(data) = conn.query(QUERY).expect("join") else {
        panic!("expected data");
    };
    data.rows.into_iter().map(|r| r.values).collect()
}

fn fixture(conn: &mut Connection, kind: &str, n: usize) {
    let ty = match kind {
        "integer" => "INTEGER",
        "text" => "TEXT",
        _ => "JSONB",
    };
    conn.execute(&format!("CREATE TABLE l (lid INTEGER PRIMARY KEY, k {ty})")).unwrap();
    conn.execute(&format!("CREATE TABLE r (rid INTEGER PRIMARY KEY, k {ty})")).unwrap();
    conn.begin_transaction().unwrap();
    for i in 0..n {
        let k = match kind {
            "integer" => i.to_string(),
            "text" => format!("'part-{i:08}-long-value-for-hash-join'"),
            _ => format!(
                "'{{\"id\":{i},\"data\":{{\"values\":[0,1,2,3,4,5,6,7,8,9],\"name\":\"test\"}}}}'"
            ),
        };
        conn.execute(&format!("INSERT INTO l VALUES ({i}, {k})")).unwrap();
        conn.execute(&format!("INSERT INTO r VALUES ({}, {k})", n + i)).unwrap();
    }
    conn.commit().unwrap();
}

#[test]
#[ignore = "paired release workload"]
fn paired_join_cost() {
    for kind in ["integer", "text", "json"] {
        for n in [128, 512] {
            let dir = tempfile::tempdir().unwrap();
            let mut conn = Connection::open_sql_transactional(dir.path().join("join")).unwrap();
            fixture(&mut conn, kind, n);
            let expected: Vec<_> = (0..n)
                .map(|i| vec![Value::Integer(i as i64), Value::Integer((n + i) as i64)])
                .collect();
            assert_eq!(rows(&mut conn), expected);
            assert_eq!(rows(&mut conn), expected);
            let (actual, attempts) = measure_attempts(|| rows(&mut conn));
            assert_eq!(actual, expected);
            let attempts = attempts.unwrap();
            let count = if n == 128 { 24 } else { 8 };
            for sample in 0..3 {
                let start = Instant::now();
                for _ in 0..count {
                    black_box(rows(&mut conn));
                }
                let elapsed = start.elapsed().as_nanos() as f64;
                eprintln!("JOIN kind={kind} n={n} sample={sample} count={count} ns={:.4} calls={} bytes={}", elapsed/count as f64, attempts.operations(), attempts.requested_bytes);
            }
        }
    }
}
