#![cfg(not(target_arch = "wasm32"))]
use kleio::{Connection, QueryResult, Value};
use std::time::Instant;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

fn seed(db: &mut Connection, start: usize, end: usize) {
    for first in (start..end).step_by(128) {
        let values = (first..(first + 128).min(end))
            .map(|id| format!("({id},0,{})", id % 8))
            .collect::<Vec<_>>()
            .join(",");
        db.execute(&format!("INSERT INTO w VALUES {values}")).unwrap();
    }
}

fn sql(key: &str) -> String {
    format!(
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY {key} ORDER BY id), \
         COUNT(*) OVER (PARTITION BY {key}) FROM w ORDER BY id"
    )
}

fn check(result: QueryResult, n: usize, groups: usize) {
    let QueryResult::Data(data) = result else { panic!("expected rows") };
    assert_eq!(data.rows.len(), n);
    for (id, row) in data.rows.iter().enumerate() {
        let rank = id / groups + 1;
        let count = (n - 1 - id % groups) / groups + 1;
        assert_eq!(row.values, [id, rank, count].map(|v| Value::Integer(v as i64)));
    }
}

#[test]
fn contiguous_partitions_preserve_interleaved_and_singleton_groups() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE w (id INTEGER PRIMARY KEY, g1 INTEGER, g8 INTEGER)").unwrap();
    seed(&mut db, 0, 37);
    for (key, groups) in [("g1", 1), ("g8", 8), ("id", 37)] {
        check(db.query(&sql(key)).unwrap(), 37, groups);
    }
}

#[test]
#[ignore = "paired release partition allocation measurement"]
fn window_grouping_cost() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE w (id INTEGER PRIMARY KEY, g1 INTEGER, g8 INTEGER)").unwrap();
    let mut start = 0;
    for n in [128, 1024, 4096] {
        seed(&mut db, start, n);
        start = n;
        for (key, groups) in [("g1", 1), ("g8", 8), ("id", n)] {
            let sql = sql(key);
            check(db.query(&sql).unwrap(), n, groups);
            for sample in 0..16 {
                let ((ns, result), (calls, bytes)) = thread_alloc::measure(|| {
                    let start = Instant::now();
                    let result = db.query(&sql).unwrap();
                    (start.elapsed().as_nanos(), result)
                });
                check(result, n, groups);
                eprintln!(
                    "window_groups n={n} groups={groups} sample={sample} ns={ns} calls={calls} bytes={bytes}"
                );
            }
        }
    }
}
