use kleio::{Connection, QueryResult, Value};

#[test]
fn inserted_owned_values_survive_indexing_and_reopen() {
    let scratch = tempfile::tempdir().expect("scratch");
    let db = scratch.path().join("insert.db");
    let text = "beta-β".repeat(192);
    for create in [true, false] {
        let mut conn = Connection::open(&db).expect("open");
        if create {
            conn.execute(
                "CREATE TABLE sample (id INTEGER PRIMARY KEY, name TEXT UNIQUE, note TEXT)",
            )
            .expect("schema");
            conn.execute(&format!("INSERT INTO sample VALUES (7, '{text}', NULL)"))
                .expect("insert owned text");
        }
        for sql in
            ["SELECT id, name, note FROM sample", "SELECT id, name, note FROM sample WHERE id = 7"]
        {
            let QueryResult::Data(data) = conn.query(sql).expect("read inserted row") else {
                panic!("expected typed data");
            };
            assert_eq!(data.columns, ["id", "name", "note"]);
            assert_eq!(data.rows.len(), 1);
            assert!(matches!(
                data.rows[0].values.as_slice(),
                [Value::Integer(7), Value::Text(value), Value::Null] if *value == text
            ));
        }
    }
}
