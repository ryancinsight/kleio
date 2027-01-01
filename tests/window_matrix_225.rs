#![cfg(not(target_arch = "wasm32"))]
use kleio::{Connection, QueryResult, Value};
use std::time::Instant;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

const SQL: &str = "SELECT id, 5, ROW_NUMBER() OVER (PARTITION BY g ORDER BY id), \
SUM(id) OVER (PARTITION BY g ORDER BY id), \
LAST_VALUE(id) OVER (PARTITION BY g ORDER BY id) + COUNT(*) OVER (PARTITION BY g ORDER BY id), 7 \
FROM w ORDER BY id";

fn seed(db: &mut Connection, start: usize, end: usize) {
    for first in (start..end).step_by(128) {
        let values = (first..(first + 128).min(end))
            .map(|id| format!("({id},{})", id % 2))
            .collect::<Vec<_>>()
            .join(",");
        db.execute(&format!("INSERT INTO w VALUES {values}")).unwrap();
    }
}

fn check(result: QueryResult, n: usize) {
    let QueryResult::Data(data) = result else { panic!("expected rows") };
    assert_eq!(data.rows.len(), n);
    for (offset, row) in data.rows.iter().enumerate() {
        let id = offset as i64 + 1;
        let rank = (id + 1) / 2;
        let sum = rank * (rank + 1 - id % 2);
        assert_eq!(row.values, [id, 5, rank, sum, id + rank, 7].map(Value::Integer), "row {id}");
    }
}

#[test]
fn multiwindow_results_scatter_to_original_rows_and_projection_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE w (id INTEGER PRIMARY KEY, g INTEGER)").unwrap();
    check(db.query(SQL).unwrap(), 0);
    seed(&mut db, 1, 7);
    check(db.query(SQL).unwrap(), 6);
}

#[test]
#[ignore = "paired release matrix allocation measurement"]
fn window_matrix_cost() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE w (id INTEGER PRIMARY KEY, g INTEGER)").unwrap();
    let mut start = 1;
    for n in [128, 1024, 4096] {
        seed(&mut db, start, n + 1);
        start = n + 1;
        check(db.query(SQL).unwrap(), n);
        for sample in 0..16 {
            let ((ns, result), (calls, bytes)) = thread_alloc::measure(|| {
                let start = Instant::now();
                let result = db.query(SQL).unwrap();
                (start.elapsed().as_nanos(), result)
            });
            check(result, n);
            eprintln!("window_matrix n={n} sample={sample} ns={ns} calls={calls} bytes={bytes}");
        }
    }
}
