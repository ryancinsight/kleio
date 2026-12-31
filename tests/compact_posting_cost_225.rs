//! Compare allocation requests and runtime through the indexed SQL entry point.
#![cfg(not(target_arch = "wasm32"))]
use kleio::{Connection, QueryResult, Value};
use std::time::Instant;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

#[test]
#[ignore = "release index lookup allocation comparison"]
fn compact_posting_cost() {
    for n in [128, 512] {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
        db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, grp INTEGER, name TEXT)").unwrap();
        let values = (0..(n + 1))
            .map(|id| format!("({id},{},'payload')", usize::from(id == n)))
            .collect::<Vec<_>>()
            .join(",");
        db.execute(&format!("INSERT INTO items VALUES {values}")).unwrap();
        db.execute("CREATE INDEX grp_idx ON items (grp)").unwrap();
        for sample in 0..16 {
            let ((ns, result), (calls, bytes)) = thread_alloc::measure(|| {
                let start = Instant::now();
                let result = db.query("SELECT id,name FROM items WHERE grp=0 ORDER BY id").unwrap();
                (start.elapsed().as_nanos(), result)
            });
            let QueryResult::Data(data) = result else { panic!("expected rows") };
            assert_eq!(data.rows.len(), n);
            for (i, row) in data.rows.into_iter().enumerate() {
                assert_eq!(row.values, [Value::Integer(i as i64), Value::Text("payload".into())]);
            }
            eprintln!("posting rows={n} sample={sample} ns={ns} calls={calls} bytes={bytes}");
        }
        let QueryResult::Data(data) = db.query("SELECT id FROM items WHERE grp=2").unwrap() else {
            panic!("expected rows")
        };
        assert!(data.rows.is_empty());
    }
}
