use kleio::{Connection, QueryResult, Value};

fn assert_row(conn: &mut Connection, sql: &str, names: &[&str], expected: &[Value]) {
    let QueryResult::Data(data) = conn.query(sql).unwrap() else { panic!("expected rows") };
    assert_eq!(data.columns, names);
    assert_eq!(data.rows.len(), 1);
    assert_eq!(data.rows[0].values, expected);
}

#[test]
fn simple_and_relational_select_preserve_projection_and_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let mut connections = [
        Connection::open(dir.path().join("legacy.db")).unwrap(),
        Connection::open_sql_transactional(dir.path().join("v4")).unwrap(),
    ];
    for conn in &mut connections {
        conn.execute("CREATE TABLE Records (id INTEGER PRIMARY KEY, memo TEXT)").unwrap();
        conn.execute("INSERT INTO Records VALUES (1,NULL)").unwrap();
        let values = [Value::Null, Value::Integer(1), Value::Null];
        assert_row(
            conn,
            "SELECT memo,id,memo FROM Records WHERE id=1",
            &["memo", "id", "memo"],
            &values,
        );
        assert_row(
            conn,
            "SELECT memo AS item,id,memo AS item FROM Records WHERE id=1 ORDER BY id",
            &["item", "id", "item"],
            &values,
        );
        for (sql, names) in [
            ("SELECT memo,id,memo FROM Records WHERE id=2", ["memo", "id", "memo"]),
            (
                "SELECT memo AS item,id,memo AS item FROM Records WHERE id=2 ORDER BY id",
                ["item", "id", "item"],
            ),
        ] {
            let QueryResult::Data(data) = conn.query(sql).unwrap() else { panic!("expected data") };
            assert_eq!(data.columns, names);
            assert!(data.rows.is_empty());
        }
    }
}
