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

#[test]
fn materialized_sources_and_trigger_rows_preserve_transaction_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE origin (id INTEGER PRIMARY KEY, label TEXT)").unwrap();
    db.execute("CREATE TABLE mirror (id INTEGER PRIMARY KEY, label TEXT)").unwrap();
    db.execute("CREATE TRIGGER mirror_rows AFTER INSERT ON origin FOR EACH ROW INSERT INTO mirror VALUES (NEW.id, NEW.label)").unwrap();
    db.execute("INSERT INTO origin VALUES (1,'one'),(2,'two') RETURNING *").unwrap();
    // Source is evaluated before any new row is written, including self-SELECT.
    db.execute("INSERT INTO origin SELECT id+10,label FROM origin ORDER BY id RETURNING *")
        .unwrap();
    assert!(db
        .execute("INSERT INTO origin VALUES (30,'pending'),(31,not_a_real_function(0)) RETURNING *")
        .is_err());
    assert!(db.execute("INSERT INTO origin VALUES (40,'pending'), (41) RETURNING *").is_err());
    db.execute("INSERT INTO origin VALUES (2,'ignored'),(21,'new') ON CONFLICT (id) DO NOTHING")
        .unwrap();
    db.execute("CREATE TEMP TABLE local_rows (id INTEGER NOT NULL, label TEXT)").unwrap();
    db.execute("INSERT INTO local_rows SELECT id,label FROM origin ORDER BY id").unwrap();
    let expected = [(1, "one"), (2, "two"), (11, "one"), (12, "two"), (21, "new")];
    for table in ["origin", "mirror", "local_rows"] {
        let QueryResult::Data(data) =
            db.query(&format!("SELECT id,label FROM {table} ORDER BY id")).unwrap()
        else {
            panic!("expected rows")
        };
        assert_eq!(data.rows.len(), expected.len());
        for (row, (id, label)) in data.rows.into_iter().zip(expected) {
            assert_eq!(row.values, [Value::Integer(id), Value::Text(label.into())]);
        }
    }
}

#[test]
#[ignore = "release INSERT SELECT and trigger allocation comparison"]
fn materialized_select_trigger_cost() {
    for n in [128, 512] {
        let values = (0..n).map(|id| format!("({id},'payload')")).collect::<Vec<_>>().join(",");
        for sample in 0..8 {
            let dir = tempfile::tempdir().unwrap();
            let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
            for table in ["input", "target", "mirror"] {
                db.execute(&format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY, label TEXT)"))
                    .unwrap();
            }
            db.execute("CREATE TRIGGER copy_rows AFTER INSERT ON target FOR EACH ROW INSERT INTO mirror VALUES (NEW.id, NEW.label)").unwrap();
            db.execute(&format!("INSERT INTO input VALUES {values}")).unwrap();
            db.execute("BEGIN").unwrap();
            let ((ns, result), (calls, bytes)) = thread_alloc::measure(|| {
                let start = Instant::now();
                let result = db.execute("INSERT INTO target SELECT id,label FROM input ORDER BY id RETURNING id,label").unwrap();
                (start.elapsed().as_nanos(), result)
            });
            db.execute("COMMIT").unwrap();
            let QueryResult::Data(data) = result else { panic!("expected RETURNING rows") };
            assert_eq!(data.rows.len(), n);
            for (i, row) in data.rows.into_iter().enumerate() {
                assert_eq!(row.values, [Value::Integer(i as i64), Value::Text("payload".into())]);
            }
            let QueryResult::Data(data) =
                db.query("SELECT id,label FROM mirror ORDER BY id").unwrap()
            else {
                panic!("expected mirror rows")
            };
            assert_eq!(data.rows.len(), n);
            for (i, row) in data.rows.into_iter().enumerate() {
                assert_eq!(row.values, [Value::Integer(i as i64), Value::Text("payload".into())]);
            }
            eprintln!(
                "select_trigger rows={n} sample={sample} ns={ns} calls={calls} bytes={bytes}"
            );
        }
    }
}
