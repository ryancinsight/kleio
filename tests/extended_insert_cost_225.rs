//! Isolated calling-thread allocation requests for extended SQL INSERT.
#![cfg(not(target_arch = "wasm32"))]
use kleio::{Connection, QueryResult, Value};
use std::time::Instant;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

#[test]
#[ignore = "release runtime and allocation comparison"]
fn extended_insert_cost() {
    for n in [256, 2048] {
        let values =
            (0..n).map(|id| format!("({id}, 13, 'payload')")).collect::<Vec<_>>().join(",");
        let sql = format!("INSERT INTO items VALUES {values} RETURNING id, qty, name");
        for sample in 0..2 {
            let mut db = Connection::open_in_memory().unwrap();
            db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, qty INTEGER, name TEXT)")
                .unwrap();
            let ((ns, output), (calls, bytes)) = thread_alloc::measure(|| {
                let begin = Instant::now();
                let output = db.execute(&sql).unwrap();
                (begin.elapsed().as_nanos(), output)
            });
            let QueryResult::Data(data) = output else { panic!("expected RETURNING rows") };
            assert_eq!(data.columns, ["id", "qty", "name"]);
            assert_eq!(data.rows.len(), n);
            for (i, row) in data.rows.into_iter().enumerate() {
                assert_eq!(
                    row.values,
                    [Value::Integer(i as i64), Value::Integer(13), Value::Text("payload".into())]
                );
            }
            eprintln!(
                "extended_insert rows={n} sample={sample} ns={ns} calls={calls} bytes={bytes}"
            );
        }
    }
}

#[test]
fn extended_insert_defaults_and_null_remain_distinct() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY DEFAULT 42, qty INTEGER DEFAULT 13)")
        .unwrap();
    let QueryResult::Data(data) =
        db.execute("INSERT INTO items VALUES (1, DEFAULT), (2, NULL) RETURNING id, qty").unwrap()
    else {
        panic!("expected returning rows");
    };
    assert_eq!(data.columns, ["id", "qty"]);
    assert_eq!(data.rows.len(), 2);
    assert_eq!(data.rows[0].values, [Value::Integer(1), Value::Integer(13)]);
    assert_eq!(data.rows[1].values, [Value::Integer(2), Value::Null]);

    let QueryResult::Data(data) =
        db.execute("INSERT INTO items DEFAULT VALUES RETURNING id, qty").unwrap()
    else {
        panic!("expected returning rows");
    };
    assert_eq!(data.columns, ["id", "qty"]);
    assert_eq!(data.rows.len(), 1);
    assert_eq!(data.rows[0].values, [Value::Integer(42), Value::Integer(13)]);
}
