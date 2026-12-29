//! Compare complete in-process queries with the same harness on both revisions.
//! The caller-thread counter includes result construction, excluding validation.
#![cfg(not(target_arch = "wasm32"))]

use kleio::{Connection, QueryResult, Value};
use std::time::Instant;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

fn values(db: &mut Connection, sql: &str) -> Vec<i64> {
    let QueryResult::Data(data) = db.query(sql).unwrap() else {
        panic!("expected rows");
    };
    data.rows
        .iter()
        .map(|row| match &row.values[..] {
            [Value::Integer(_), Value::Integer(v)] => *v,
            other => panic!("unexpected row {other:?}"),
        })
        .collect()
}

#[test]
#[ignore = "paired release measurement on disposable revisions"]
fn window_cost() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)").unwrap();
    db.execute("INSERT INTO t (id, v) VALUES (1,10),(2,20),(3,30)").unwrap();
    let sql = "SELECT id, LAST_VALUE(v) OVER (ORDER BY id) AS lv FROM t ORDER BY id";
    let witness = values(&mut db, sql);
    eprintln!("witness={witness:?}");
    let legacy = witness == [30, 30, 30];
    assert!(witness == [10, 20, 30] || (legacy && std::env::var_os("KLEIO_CONTROL").is_some()));

    db.execute("CREATE TABLE cost (id INTEGER PRIMARY KEY, k INTEGER, v INTEGER)").unwrap();
    let mut start = 0;
    for n in [1024, 8192] {
        while start < n {
            let batch = (start..start + 128)
                .map(|id| format!("({id},{},{})", id / 32, id * 3))
                .collect::<Vec<_>>()
                .join(",");
            db.execute(&format!("INSERT INTO cost (id,k,v) VALUES {batch}")).unwrap();
            start += 128;
        }
        for (case, expr) in [
            ("point", "SELECT id, v FROM cost WHERE id = 7"),
            ("group", "SELECT k, COUNT(*) FROM cost GROUP BY k ORDER BY k"),
            ("join", "SELECT a.id, b.v FROM cost a INNER JOIN cost b ON a.id=b.id ORDER BY a.id"),
            ("unique", "LAST_VALUE(v) OVER (ORDER BY id)"),
            ("prefix", "SUM(v) OVER (ORDER BY id)"),
            ("ties", "LAST_VALUE(k) OVER (ORDER BY k DESC)"),
            ("unordered", "LAST_VALUE(42) OVER ()"),
        ] {
            let sql = if expr.starts_with("SELECT") {
                expr.to_owned()
            } else {
                format!("SELECT id, {expr} FROM cost ORDER BY id")
            };
            for trial in 0..8 {
                let ((elapsed, result), (calls, bytes)) = thread_alloc::measure(|| {
                    let now = Instant::now();
                    let result = db.query(&sql).unwrap();
                    (now.elapsed().as_nanos(), result)
                });
                let QueryResult::Data(data) = result else {
                    panic!("expected rows");
                };
                let expected_len = match case {
                    "point" => 1,
                    "group" => n / 32,
                    _ => n,
                };
                assert_eq!(data.rows.len(), expected_len);
                for (i, row) in data.rows.iter().enumerate() {
                    let expected = match case {
                        "unique" if legacy => (n - 1) * 3,
                        "point" => 21,
                        "group" => 32,
                        "unique" | "join" => i * 3,
                        "prefix" => 3 * i * (i + 1) / 2,
                        "ties" if legacy => 0,
                        "ties" => i / 32,
                        _ => 42,
                    };
                    let id = if case == "point" { 7 } else { i };
                    let want = [Value::Integer(id as i64), Value::Integer(expected as i64)];
                    assert_eq!(row.values, want);
                }
                if trial > 0 {
                    eprintln!("cost {case} {n} {elapsed} {calls} {bytes}");
                }
            }
        }
    }
}
