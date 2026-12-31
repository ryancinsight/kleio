//! Integration tests for #195: index-backed v4 scans, hash joins, and delta savepoints.

use kleio::{Connection, OxidbError, QueryResult, Value};

fn rows(conn: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    match conn.query(sql).expect("query should succeed") {
        QueryResult::Data(data) => data.rows.into_iter().map(|r| r.values).collect(),
        other => panic!("expected Data, got {other:?}"),
    }
}

#[test]
fn pk_lookup_and_secondary_unique_index_seeks_return_exact_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("idx_seek_v4");
    let mut conn = Connection::open_sql_transactional(&profile).expect("open v4");
    conn.execute(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL, dept TEXT NOT NULL, ranknum INTEGER NOT NULL)",
    )
    .expect("create users");
    conn.execute("CREATE UNIQUE INDEX idx_users_email ON users (email)").expect("unique email idx");
    conn.execute("CREATE INDEX idx_users_dept_rank ON users (dept, ranknum)")
        .expect("composite idx");

    conn.begin_transaction().expect("begin");
    for i in 0..200_i64 {
        let dept = if i % 2 == 0 { "eng" } else { "ops" };
        conn.execute(&format!(
            "INSERT INTO users (id, email, dept, ranknum) VALUES ({i}, 'u{i}@ex.test', '{dept}', {})",
            i % 10
        ))
        .expect("insert");
    }
    conn.commit().expect("commit");

    assert_eq!(
        rows(&mut conn, "SELECT email FROM users WHERE id = 137"),
        vec![vec![Value::Text("u137@ex.test".into())]]
    );
    assert_eq!(
        rows(&mut conn, "SELECT email FROM users WHERE id = 99999"),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        rows(&mut conn, "SELECT id FROM users WHERE email = 'u42@ex.test'"),
        vec![vec![Value::Integer(42)]]
    );
    let eng_r2 =
        rows(&mut conn, "SELECT id FROM users WHERE dept = 'eng' AND ranknum = 2 ORDER BY id ASC");
    assert_eq!(eng_r2.len(), 20);
    assert_eq!(eng_r2[0], vec![Value::Integer(2)]);
    assert_eq!(eng_r2[19], vec![Value::Integer(192)]);

    let dup = conn.execute(
        "INSERT INTO users (id, email, dept, ranknum) VALUES (500, 'u42@ex.test', 'eng', 1)",
    );
    assert!(matches!(
        dup,
        Err(OxidbError::ConstraintViolation(message))
            if message == "Duplicate value violates UNIQUE index 'idx_users_email'"
    ));
    assert_eq!(rows(&mut conn, "SELECT id FROM users WHERE id = 500"), Vec::<Vec<Value>>::new());
    assert_eq!(
        rows(&mut conn, "SELECT id FROM users WHERE email = 'u42@ex.test'"),
        vec![vec![Value::Integer(42)]]
    );

    conn.execute("UPDATE users SET email = 'updated@ex.test' WHERE id = 42").expect("update");
    assert_eq!(
        rows(&mut conn, "SELECT id FROM users WHERE email = 'updated@ex.test'"),
        vec![vec![Value::Integer(42)]]
    );
    assert_eq!(
        rows(&mut conn, "SELECT id FROM users WHERE email = 'u42@ex.test'"),
        Vec::<Vec<Value>>::new()
    );

    let snap = conn.snapshot_reader().expect("snapshot");
    let QueryResult::Data(snap_data) =
        snap.query("SELECT email FROM users WHERE id = 42").expect("snap")
    else {
        panic!("expected Data");
    };
    assert_eq!(snap_data.rows[0].values, vec![Value::Text("updated@ex.test".into())]);
}

#[test]
fn hash_join_covers_all_join_types_nulls_mixed_numerics_and_scale() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("hash_join_v4");
    let mut conn = Connection::open_sql_transactional(&profile).expect("open v4");
    conn.execute(
        "CREATE TABLE leftt (id INTEGER PRIMARY KEY, k INTEGER, tag DECIMAL(10, 2), score INTEGER)",
    )
    .expect("create left");
    conn.execute("CREATE TABLE rightt (id INTEGER PRIMARY KEY, k INTEGER, tag DECIMAL(10, 2), bonus INTEGER)")
        .expect("create right");

    conn.begin_transaction().expect("begin");
    for i in 1..=2_000_i64 {
        conn.execute(&format!(
            "INSERT INTO leftt (id, k, tag, score) VALUES ({i}, {i}, {i}.00, {})",
            i % 5
        ))
        .expect("insert left");
    }
    conn.execute("INSERT INTO leftt (id, k, tag, score) VALUES (2001, NULL, NULL, 0)")
        .expect("insert left null");
    for i in 1_001..=2_500_i64 {
        conn.execute(&format!(
            "INSERT INTO rightt (id, k, tag, bonus) VALUES ({i}, {i}, {i}.0, {})",
            i % 5
        ))
        .expect("insert right");
    }
    conn.execute("INSERT INTO rightt (id, k, tag, bonus) VALUES (2501, NULL, NULL, 0)")
        .expect("insert right null");
    conn.commit().expect("commit");

    assert_eq!(
        rows(
            &mut conn,
            "SELECT COUNT(*) FROM leftt l INNER JOIN rightt r ON l.k = r.k AND l.tag = r.tag"
        ),
        vec![vec![Value::Integer(1_000)]]
    );
    assert_eq!(
        rows(
            &mut conn,
            "SELECT COUNT(*) FROM leftt l INNER JOIN rightt r ON l.k = r.k AND l.score = r.bonus AND r.bonus >= 3"
        ),
        vec![vec![Value::Integer(400)]]
    );
    assert_eq!(
        rows(&mut conn, "SELECT COUNT(*) FROM leftt l LEFT JOIN rightt r ON l.k = r.k"),
        vec![vec![Value::Integer(2_001)]]
    );
    assert_eq!(
        rows(&mut conn, "SELECT COUNT(*) FROM leftt l RIGHT JOIN rightt r ON l.k = r.k"),
        vec![vec![Value::Integer(1_501)]]
    );
    assert_eq!(
        rows(&mut conn, "SELECT COUNT(*) FROM leftt l FULL JOIN rightt r ON l.k = r.k"),
        vec![vec![Value::Integer(2_502)]]
    );
    // Cross-type integer = decimal equality hashes identically.
    assert_eq!(
        rows(&mut conn, "SELECT COUNT(*) FROM leftt l INNER JOIN rightt r ON l.k = r.tag"),
        vec![vec![Value::Integer(1_000)]]
    );
}

#[test]
fn delta_savepoints_rollback_cleanly_and_invalidate_index_cache() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("delta_sp_v4");
    let mut conn = Connection::open_sql_transactional(&profile).expect("open v4");
    conn.execute(
        "CREATE TABLE ledger (id INTEGER PRIMARY KEY, code TEXT NOT NULL, amt INTEGER NOT NULL)",
    )
    .expect("create ledger");
    conn.execute("CREATE INDEX idx_ledger_code ON ledger (code)").expect("create idx");

    conn.begin_transaction().expect("seed begin");
    for i in 0..2_000_i64 {
        conn.execute(&format!(
            "INSERT INTO ledger (id, code, amt) VALUES ({i}, 'c{}', {i})",
            i % 20
        ))
        .expect("seed insert");
    }
    conn.commit().expect("seed commit");

    conn.begin_transaction().expect("tx begin");
    conn.execute("SAVEPOINT sp1").expect("sp1");
    conn.execute("INSERT INTO ledger (id, code, amt) VALUES (2000, 'temp', 100)")
        .expect("ins 2000");
    conn.execute("UPDATE ledger SET code = 'changed' WHERE id = 5").expect("upd 5");
    conn.execute("SAVEPOINT sp2").expect("sp2");
    conn.execute("DELETE FROM ledger WHERE id = 10").expect("del 10");
    // Trigger 25P02 aborted-tx state via duplicate PK.
    assert!(conn.execute("INSERT INTO ledger (id, code, amt) VALUES (1, 'dup', 0)").is_err());
    assert!(conn.query("SELECT COUNT(*) FROM ledger").is_err());
    conn.execute("ROLLBACK TO SAVEPOINT sp2").expect("rollback sp2");
    assert_eq!(rows(&mut conn, "SELECT COUNT(*) FROM ledger"), vec![vec![Value::Integer(2_001)]]);
    conn.execute("RELEASE SAVEPOINT sp2").expect("release sp2");
    conn.execute("ROLLBACK TO SAVEPOINT sp1").expect("rollback sp1");
    assert_eq!(rows(&mut conn, "SELECT COUNT(*) FROM ledger"), vec![vec![Value::Integer(2_000)]]);
    assert_eq!(
        rows(&mut conn, "SELECT code FROM ledger WHERE id = 5"),
        vec![vec![Value::Text("c5".into())]]
    );
    assert_eq!(
        rows(&mut conn, "SELECT id FROM ledger WHERE code = 'temp'"),
        Vec::<Vec<Value>>::new()
    );
    conn.commit().expect("tx commit");
    drop(conn);

    let mut reopened = Connection::open_sql_transactional(&profile).expect("reopen");
    assert_eq!(
        rows(&mut reopened, "SELECT COUNT(*) FROM ledger"),
        vec![vec![Value::Integer(2_000)]]
    );
    assert_eq!(
        rows(&mut reopened, "SELECT code FROM ledger WHERE id = 5"),
        vec![vec![Value::Text("c5".into())]]
    );
}
