use kleio::{Connection, OxidbError, QueryResult, SnapshotReader, Value};
use std::sync::{Arc, Barrier};

fn query_rows(conn: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    match conn.query(sql).expect("query failed") {
        QueryResult::Data(ds) => ds.rows.into_iter().map(|r| r.values).collect(),
        other => panic!("expected Data result for '{sql}', got {other:?}"),
    }
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn savepoints_nested_rollback_release_and_reopen_durability() {
    let dir = tempfile::tempdir().expect("v4 dir");
    {
        let mut conn = Connection::open_sql_transactional(dir.path()).expect("v4");
        conn.execute("CREATE TABLE log (id INTEGER PRIMARY KEY, msg TEXT)").expect("log");
        conn.execute("BEGIN").expect("begin");
        conn.execute("INSERT INTO log VALUES (1, 'base')").expect("ins 1");
        conn.execute("SAVEPOINT s1").expect("sp s1");
        conn.execute("INSERT INTO log VALUES (2, 'after_s1')").expect("ins 2");
        conn.execute("SAVEPOINT s2").expect("sp s2");
        conn.execute("INSERT INTO log VALUES (3, 'after_s2')").expect("ins 3");
        conn.execute("ROLLBACK TO SAVEPOINT s2").expect("rb s2");
        assert_eq!(
            query_rows(&mut conn, "SELECT id FROM log ORDER BY id"),
            vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
        );
        conn.execute("RELEASE SAVEPOINT s1").expect("release s1");
        // Add a fresh savepoint, roll back, re-insert same PK, commit
        conn.execute("SAVEPOINT s3").expect("sp s3");
        conn.execute("INSERT INTO log VALUES (4, 'temp')").expect("ins 4");
        conn.execute("ROLLBACK TO s3").expect("rb s3");
        conn.execute("INSERT INTO log VALUES (4, 'kept')").expect("re-ins 4");
        conn.execute("COMMIT").expect("commit");
        // s1 and nested s2 are gone after RELEASE s1 (checked in its own tx block)
        conn.execute("BEGIN").expect("begin 2");
        assert!(matches!(
            conn.execute("ROLLBACK TO SAVEPOINT s2"),
            Err(OxidbError::Transaction(_))
        ));
        conn.execute("ROLLBACK").expect("rollback 2");
    }
    let mut reopened = Connection::open_sql_transactional(dir.path()).expect("reopen");
    assert_eq!(
        query_rows(&mut reopened, "SELECT id, msg FROM log ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Text("base".into())],
            vec![Value::Integer(2), Value::Text("after_s1".into())],
            vec![Value::Integer(4), Value::Text("kept".into())],
        ]
    );
}

#[test]
fn pg_25p02_aborted_transaction_state_and_savepoint_recovery() {
    let dir = tempfile::tempdir().expect("v4 dir");
    let mut conn = Connection::open_sql_transactional(dir.path()).expect("v4");
    conn.execute("CREATE TABLE acc (id INTEGER PRIMARY KEY, bal INTEGER CHECK (bal >= 0))")
        .expect("acc");
    conn.execute("INSERT INTO acc VALUES (1, 100)").expect("seed");

    conn.execute("BEGIN").expect("begin");
    conn.execute("SAVEPOINT ok").expect("sp ok");
    // Trigger CHECK failure -> enters 25P02 aborted state
    assert!(matches!(
        conn.execute("UPDATE acc SET bal = -5 WHERE id = 1"),
        Err(OxidbError::ConstraintViolation(_))
    ));
    assert!(matches!(
        conn.query("SELECT id FROM acc"),
        Err(OxidbError::TransactionAborted { sqlstate: "25P02", .. })
    ));
    assert!(matches!(
        conn.execute("COMMIT"),
        Err(OxidbError::TransactionAborted { sqlstate: "25P02", .. })
    ));
    // ROLLBACK TO SAVEPOINT clears 25P02 and keeps transaction alive
    conn.execute("ROLLBACK TO SAVEPOINT ok").expect("recover");
    conn.execute("INSERT INTO acc VALUES (2, 50)").expect("ins 2");
    conn.execute("COMMIT").expect("commit");
    assert_eq!(
        query_rows(&mut conn, "SELECT id, bal FROM acc ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Integer(100)],
            vec![Value::Integer(2), Value::Integer(50)],
        ]
    );
}

#[test]
fn concurrent_mvcc_snapshot_readers_and_checkpoint_coordination() {
    assert_send_sync::<SnapshotReader>();
    let dir = tempfile::tempdir().expect("v4 dir");
    let mut writer = Connection::open_sql_transactional(dir.path()).expect("v4");
    writer.execute("CREATE TABLE snap (id INTEGER PRIMARY KEY, v INTEGER)").expect("snap");
    writer.execute("INSERT INTO snap VALUES (1, 10), (2, 20)").expect("seed");

    let reader = writer.snapshot_reader().expect("snapshot reader");
    // Checkpoint must reject while SnapshotReader holds a live reference
    assert!(matches!(writer.checkpoint(), Err(OxidbError::LockConflict { .. })));

    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let r = reader.clone();
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            let QueryResult::Data(ds) = r.query("SELECT SUM(v) FROM snap").expect("reader query")
            else {
                panic!("expected Data");
            };
            assert_eq!(ds.rows[0].values, vec![Value::Integer(30)]);
        }));
    }

    barrier.wait();
    // Writer commits a new row while readers run against the frozen snapshot
    writer.execute("INSERT INTO snap VALUES (3, 100)").expect("writer insert");
    for h in handles {
        h.join().expect("reader thread joined");
    }

    // Frozen reader still sees SUM = 30; writer sees SUM = 130
    let QueryResult::Data(stale) = reader.query("SELECT SUM(v) FROM snap").expect("stale read")
    else {
        panic!("expected Data");
    };
    assert_eq!(stale.rows[0].values, vec![Value::Integer(30)]);
    assert_eq!(query_rows(&mut writer, "SELECT SUM(v) FROM snap"), vec![vec![Value::Integer(130)]]);

    // Dropping SnapshotReader unblocks checkpoint()
    drop(reader);
    let receipt = writer.checkpoint().expect("checkpoint succeeds after reader drop");
    assert!(receipt.live_entries >= 4);
}
