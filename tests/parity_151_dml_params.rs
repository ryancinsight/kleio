use kleio::core::common::types::Decimal;
use kleio::{Connection, OxidbError, QueryResult, Value};

fn dec(s: &str) -> Decimal {
    Decimal::parse_literal(s).expect("valid decimal")
}

fn query_rows(conn: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    match conn.query(sql).expect("query failed") {
        QueryResult::Data(ds) => ds.rows.into_iter().map(|r| r.values).collect(),
        other => panic!("expected Data result for '{sql}', got {other:?}"),
    }
}

#[test]
fn insert_select_on_conflict_on_duplicate_returning_and_truncate() {
    let dir_v4 = tempfile::tempdir().expect("v4 dir");
    let mut conns = [
        Connection::open_in_memory().expect("legacy"),
        Connection::open_sql_transactional(dir_v4.path()).expect("v4"),
    ];
    for conn in &mut conns {
        conn.execute("CREATE TABLE src (id INTEGER PRIMARY KEY, name TEXT, qty INTEGER)")
            .expect("src");
        conn.execute("CREATE TABLE dst (id INTEGER PRIMARY KEY, name TEXT, qty INTEGER)")
            .expect("dst");
        conn.execute("INSERT INTO src VALUES (1, 'a', 10), (2, 'b', 20)").expect("seed src");

        // INSERT ... SELECT ... RETURNING
        let QueryResult::Data(ins_ret) = conn
            .execute(
                "INSERT INTO dst (id, name, qty) SELECT id, name, qty FROM src RETURNING id, name",
            )
            .expect("insert select")
        else {
            panic!("expected returning rows");
        };
        assert_eq!(ins_ret.rows.len(), 2);
        assert_eq!(ins_ret.columns, vec!["id", "name"]);

        // ON CONFLICT DO NOTHING
        let noop = conn
            .execute("INSERT INTO dst VALUES (1, 'ignored', 99) ON CONFLICT (id) DO NOTHING")
            .expect("do nothing");
        assert_eq!(noop.row_count(), 0);
        assert_eq!(
            query_rows(conn, "SELECT qty FROM dst WHERE id = 1"),
            vec![vec![Value::Integer(10)]]
        );

        // ON CONFLICT DO UPDATE with EXCLUDED.* and RETURNING
        let QueryResult::Data(upd_ret) = conn
            .execute(
                "INSERT INTO dst VALUES (1, 'a', 5) \
                 ON CONFLICT (id) DO UPDATE SET qty = dst.qty + EXCLUDED.qty \
                 RETURNING id, qty",
            )
            .expect("on conflict update")
        else {
            panic!("expected returning rows");
        };
        assert_eq!(upd_ret.rows[0].values, vec![Value::Integer(1), Value::Integer(15)]);

        // MariaDB ON DUPLICATE KEY UPDATE VALUES(...)
        conn.execute(
            "INSERT INTO dst VALUES (2, 'b', 7) ON DUPLICATE KEY UPDATE qty = VALUES(qty)",
        )
        .expect("dup key update");
        assert_eq!(
            query_rows(conn, "SELECT qty FROM dst WHERE id = 2"),
            vec![vec![Value::Integer(7)]]
        );

        // TRUNCATE TABLE
        conn.execute("TRUNCATE TABLE dst").expect("truncate");
        assert_eq!(query_rows(conn, "SELECT COUNT(*) FROM dst"), vec![vec![Value::Integer(0)]]);
    }
}

#[test]
fn general_update_delete_without_where_pk_update_and_params() {
    let dir_v4 = tempfile::tempdir().expect("v4 dir");
    let mut conn = Connection::open_sql_transactional(dir_v4.path()).expect("v4");
    conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, grp TEXT, price NUMERIC)")
        .expect("items");
    conn.execute("INSERT INTO items VALUES (1, 'x', 10.00), (2, 'x', 20.00), (3, 'y', 30.00)")
        .expect("seed");

    // Multi-row non-PK UPDATE with $n reusable/reordered params + RETURNING
    let QueryResult::Data(upd) = conn
        .execute_with_params(
            "UPDATE items SET price = price + $2 WHERE grp = $1 RETURNING id, price",
            &[Value::Text("x".into()), Value::Decimal(dec("2.50"))],
        )
        .expect("multi update")
    else {
        panic!("expected returning rows");
    };
    assert_eq!(upd.rows.len(), 2);

    // Update PK column itself
    conn.execute("UPDATE items SET id = 30 WHERE id = 3").expect("pk update");
    assert_eq!(
        query_rows(&mut conn, "SELECT id FROM items ORDER BY id"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)], vec![Value::Integer(30)]]
    );

    // DELETE with ? param and RETURNING
    let QueryResult::Data(del) = conn
        .execute_with_params(
            "DELETE FROM items WHERE grp = ? RETURNING id",
            &[Value::Text("x".into())],
        )
        .expect("multi delete")
    else {
        panic!("expected returning rows");
    };
    assert_eq!(del.rows.len(), 2);

    // DELETE without WHERE in v4
    let wiped = conn.execute("DELETE FROM items").expect("delete all");
    assert_eq!(wiped.row_count(), 1);
    assert_eq!(query_rows(&mut conn, "SELECT COUNT(*) FROM items"), vec![vec![Value::Integer(0)]]);

    // Mixing ? and $1 must fail closed
    assert!(matches!(
        conn.execute_with_params(
            "UPDATE items SET grp = ? WHERE id = $1",
            &[Value::Text("z".into()), Value::Integer(1)],
        ),
        Err(OxidbError::SqlParsing(_))
    ));
}
