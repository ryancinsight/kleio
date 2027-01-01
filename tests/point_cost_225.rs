//! Diagnostic only: isolate point-query dispatch across exact provider/source roles.
#![cfg(not(target_arch = "wasm32"))]
use kleio::{Connection, QueryResult, Value};
use std::time::Instant;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

fn point(db: &mut Connection) {
    let QueryResult::Data(data) = db.query("SELECT id, v FROM cost WHERE id = 7").unwrap() else {
        panic!("expected point row");
    };
    assert_eq!(data.rows.len(), 1);
    assert_eq!(data.rows[0].values, [Value::Integer(7), Value::Integer(21)]);
}

#[test]
#[ignore = "same-runner diagnostic, original window gate remains required"]
fn point_batch_cost_225() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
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
        for _ in 0..256 {
            point(&mut db);
        }
        for sample in 0..8 {
            let (ns, (calls, bytes)) = thread_alloc::measure(|| {
                let now = Instant::now();
                for _ in 0..2048 {
                    point(&mut db);
                }
                now.elapsed().as_nanos()
            });
            eprintln!("point_batch n={n} sample={sample} ns={ns} calls={calls} bytes={bytes}");
        }
    }
}
