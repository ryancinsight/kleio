//! Calling-thread allocation requests for deleting sequence metadata, including SQL dispatch.
#![cfg(not(target_arch = "wasm32"))]
use kleio::{Connection, QueryResult, Value};
use std::time::Instant;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

#[test]
#[ignore = "release allocation and runtime comparison"]
fn sequence_drop_cost() {
    for n in [256, 2048] {
        for sample in 0..6 {
            let dir = tempfile::tempdir().unwrap();
            let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
            db.execute("CREATE TABLE doomed (id SERIAL PRIMARY KEY)").unwrap();
            db.execute("CREATE TABLE retained (id INTEGER PRIMARY KEY, payload TEXT)").unwrap();
            db.execute("INSERT INTO doomed (id) VALUES (15)").unwrap();
            let payload = "x".repeat(256);
            for start in (0..n).step_by(128) {
                let values = (start..start + 128)
                    .map(|id| format!("({id},'{payload}')"))
                    .collect::<Vec<_>>()
                    .join(",");
                db.execute(&format!("INSERT INTO retained VALUES {values}")).unwrap();
            }
            let ((ns, result), (calls, bytes)) = thread_alloc::measure(|| {
                let start = Instant::now();
                let result = db.execute("DROP TABLE doomed");
                (start.elapsed().as_nanos(), result)
            });
            result.unwrap();
            db.execute("CREATE TABLE doomed (id SERIAL PRIMARY KEY, name TEXT)").unwrap();
            db.execute("INSERT INTO doomed (name) VALUES ('new')").unwrap();
            let QueryResult::Data(new) = db.query("SELECT id FROM doomed").unwrap() else {
                panic!("expected sequence result");
            };
            assert_eq!(new.rows.len(), 1);
            assert_eq!(new.rows[0].values, [Value::Integer(1)]);
            let QueryResult::Data(other) = db.query("SELECT COUNT(*) FROM retained").unwrap()
            else {
                panic!("expected retained-row result");
            };
            assert_eq!(other.rows.len(), 1);
            assert_eq!(other.rows[0].values, [Value::Integer(n as i64)]);
            eprintln!("sequence_drop rows={n} sample={sample} ns={ns} calls={calls} bytes={bytes}");
        }
    }
}
