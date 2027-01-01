use kleio::{Connection, OxidbError, QueryResult, Value};

fn query_rows(conn: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    match conn.query(sql).expect("query failed") {
        QueryResult::Data(ds) => ds.rows.into_iter().map(|r| r.values).collect(),
        other => panic!("expected Data result for '{sql}', got {other:?}"),
    }
}

#[test]
fn durable_serial_and_identity_sequences_survive_reopen_and_checkpoint() {
    let dir = tempfile::tempdir().expect("v4 dir");
    {
        let mut conn = Connection::open_sql_transactional(dir.path()).expect("open v4");
        conn.execute("CREATE TABLE items (id SERIAL PRIMARY KEY, name TEXT)").expect("items");
        conn.execute(
            "CREATE TABLE strictid (id INTEGER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, label TEXT)",
        )
        .expect("strictid");
        conn.execute("INSERT INTO items (name) VALUES ('a'), ('b')").expect("auto 1,2");
        conn.execute("INSERT INTO items (id, name) VALUES (10, 'jump')").expect("explicit 10");
        conn.execute("INSERT INTO items (name) VALUES ('after')").expect("auto 11");
        assert_eq!(
            query_rows(&mut conn, "SELECT id, name FROM items ORDER BY id"),
            vec![
                vec![Value::Integer(1), Value::Text("a".into())],
                vec![Value::Integer(2), Value::Text("b".into())],
                vec![Value::Integer(10), Value::Text("jump".into())],
                vec![Value::Integer(11), Value::Text("after".into())],
            ]
        );
        // GENERATED ALWAYS rejects explicit non-NULL value unless OVERRIDING SYSTEM VALUE
        assert!(matches!(
            conn.execute("INSERT INTO strictid (id, label) VALUES (5, 'bad')"),
            Err(OxidbError::ConstraintViolation(_))
        ));
        conn.execute("INSERT INTO strictid (id, label) OVERRIDING SYSTEM VALUE VALUES (5, 'ok')")
            .expect("override");
        conn.execute("INSERT INTO strictid (label) VALUES ('next')").expect("next 6");
        conn.checkpoint().expect("checkpoint");
    }
    let mut reopened = Connection::open_sql_transactional(dir.path()).expect("reopen v4");
    reopened.execute("INSERT INTO items (name) VALUES ('reopened')").expect("auto 12");
    assert_eq!(
        query_rows(&mut reopened, "SELECT id, name FROM items WHERE id = 12"),
        vec![vec![Value::Integer(12), Value::Text("reopened".into())]]
    );
    assert_eq!(
        query_rows(&mut reopened, "SELECT id, label FROM strictid ORDER BY id"),
        vec![
            vec![Value::Integer(5), Value::Text("ok".into())],
            vec![Value::Integer(6), Value::Text("next".into())],
        ]
    );
}

#[test]
fn unbounded_multi_column_unique_index_and_legacy_unique_reopen() {
    let dir_v4 = tempfile::tempdir().expect("v4 dir");
    {
        let mut conn = Connection::open_sql_transactional(dir_v4.path()).expect("open v4");
        conn.execute(
            "CREATE TABLE events (id INTEGER PRIMARY KEY, region TEXT, code INTEGER, flag BOOLEAN UNIQUE)",
        )
        .expect("events");
        conn.execute("INSERT INTO events VALUES (1, 'us', 100, true), (2, 'eu', 200, false)")
            .expect("seed");
        // Insert > 1024 rows to confirm no 1024-row cap on secondary index creation.
        conn.begin_transaction().expect("begin");
        for i in 3..=1100 {
            conn.execute(&format!("INSERT INTO events VALUES ({i}, 'r{}', {i}, NULL)", i % 10))
                .expect("bulk insert");
        }
        conn.commit().expect("commit");
        conn.execute("CREATE UNIQUE INDEX idxeve ON events (region, code)").expect("create idx");
        conn.execute("CREATE UNIQUE INDEX IF NOT EXISTS idxeve ON events (region, code)")
            .expect("idempotent");
        assert!(matches!(
            conn.execute("INSERT INTO events VALUES (2000, 'us', 100, NULL)"),
            Err(OxidbError::ConstraintViolation(_))
        ));
        conn.checkpoint().expect("checkpoint");
    }
    let mut reopened = Connection::open_sql_transactional(dir_v4.path()).expect("reopen v4");
    assert_eq!(
        query_rows(&mut reopened, "SELECT COUNT(*) FROM events"),
        vec![vec![Value::Integer(1100)]]
    );
    reopened.execute("DROP INDEX idxeve").expect("drop idx");
    reopened.execute("DROP INDEX IF EXISTS idxeve").expect("drop idx if exists");

    // Legacy UNIQUE on non-Int/Text column and AUTOINCREMENT reopen must succeed.
    let dir_leg = tempfile::tempdir().expect("leg dir");
    let db_path = dir_leg.path().join("leg.db");
    {
        let mut leg = Connection::open(&db_path).expect("open leg");
        leg.execute(
            "CREATE TABLE flags (id INTEGER PRIMARY KEY AUTOINCREMENT, active BOOLEAN UNIQUE)",
        )
        .expect("leg create");
        leg.execute("INSERT INTO flags (active) VALUES (true)").expect("ins 1");
        leg.persist().expect("persist");
    }
    let mut leg2 = Connection::open(&db_path).expect("reopen leg");
    leg2.execute("INSERT INTO flags (active) VALUES (false)").expect("ins 2");
    assert_eq!(
        query_rows(&mut leg2, "SELECT id, active FROM flags ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Boolean(true)],
            vec![Value::Integer(2), Value::Boolean(false)],
        ]
    );
}

#[test]
fn non_integer_primary_key_and_v1_profile_isolation() {
    let dir_v1 = tempfile::tempdir().expect("v1 dir");
    let mut v1 = Connection::open_transactional(dir_v1.path()).expect("v1");
    assert!(matches!(
        v1.execute("CREATE TABLE bad (id SERIAL PRIMARY KEY, name TEXT)"),
        Err(OxidbError::NotImplemented { .. } | OxidbError::SqlParsing(_))
    ));

    let dir_v4 = tempfile::tempdir().expect("v4 dir");
    let mut v4 = Connection::open_sql_transactional(dir_v4.path()).expect("v4");
    v4.execute("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT NOT NULL)").expect("kv");
    v4.execute("INSERT INTO kv VALUES ('alpha', 'one'), ('beta', 'two')").expect("ins");
    assert!(matches!(
        v4.execute("INSERT INTO kv VALUES ('alpha', 'dup')"),
        Err(OxidbError::ConstraintViolation(_))
    ));
    assert_eq!(
        query_rows(&mut v4, "SELECT k, v FROM kv ORDER BY k"),
        vec![
            vec![Value::Text("alpha".into()), Value::Text("one".into())],
            vec![Value::Text("beta".into()), Value::Text("two".into())],
        ]
    );
}

#[test]
fn drop_sequences_keeps_adjacent_prefix_and_resets_recreated_table() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
        db.execute("CREATE TABLE item (id SERIAL PRIMARY KEY, name TEXT)").unwrap();
        db.execute("CREATE TABLE items (id SERIAL PRIMARY KEY, name TEXT)").unwrap();
        db.execute("INSERT INTO item (id, name) VALUES (10,'old')").unwrap();
        db.execute("INSERT INTO items (id, name) VALUES (20,'other')").unwrap();
        db.execute("DROP TABLE item").unwrap();
        db.execute("CREATE TABLE item (id SERIAL PRIMARY KEY, name TEXT)").unwrap();
        db.execute("INSERT INTO item (name) VALUES ('new')").unwrap();
        db.execute("INSERT INTO items (name) VALUES ('next')").unwrap();
        db.checkpoint().unwrap();
    }
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    assert_eq!(
        query_rows(&mut db, "SELECT id FROM item ORDER BY id"),
        vec![vec![Value::Integer(1)]]
    );
    assert_eq!(
        query_rows(&mut db, "SELECT id FROM items ORDER BY id"),
        vec![vec![Value::Integer(20)], vec![Value::Integer(21)]]
    );
}

#[test]
fn drop_sequence_scan_restrict_and_rollback_preserve_rows_and_high_watermark() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE item (id SERIAL PRIMARY KEY, name TEXT)").unwrap();
    db.execute("CREATE TABLE items (id SERIAL PRIMARY KEY, name TEXT)").unwrap();
    db.execute("CREATE TABLE child (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES item(id))")
        .unwrap();
    db.execute("INSERT INTO item VALUES (10,'old')").unwrap();
    db.execute("INSERT INTO items VALUES (90,'other')").unwrap();
    db.execute("INSERT INTO child VALUES (1,10)").unwrap();
    assert!(matches!(db.execute("DROP TABLE item"), Err(OxidbError::ConstraintViolation(_))));
    assert_eq!(query_rows(&mut db, "SELECT id FROM item"), [vec![Value::Integer(10)]]);
    db.execute("DROP TABLE child").unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("DROP TABLE item").unwrap();
    db.execute("ROLLBACK").unwrap();
    assert_eq!(query_rows(&mut db, "SELECT id FROM item"), [vec![Value::Integer(10)]]);
    db.execute("INSERT INTO item (name) VALUES ('next')").unwrap();
    db.execute("INSERT INTO items (name) VALUES ('next')").unwrap();
    assert_eq!(
        query_rows(&mut db, "SELECT id FROM item ORDER BY id"),
        [vec![Value::Integer(10)], vec![Value::Integer(11)]]
    );
    assert_eq!(
        query_rows(&mut db, "SELECT id FROM items ORDER BY id"),
        [vec![Value::Integer(90)], vec![Value::Integer(91)]]
    );
}
