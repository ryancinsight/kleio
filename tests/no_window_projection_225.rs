use kleio::{Connection, QueryResult, Value};

#[test]
fn point_and_mixed_window_projections_preserve_full_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE w (id INTEGER PRIMARY KEY, v INTEGER)").unwrap();
    db.execute("INSERT INTO w VALUES (1,10),(2,20),(3,30)").unwrap();
    let QueryResult::Data(point) =
        db.query("SELECT id AS k, v, v+1 AS next FROM w WHERE id=2").unwrap()
    else {
        panic!("expected point result");
    };
    assert_eq!(point.columns, ["k", "v", "next"]);
    assert_eq!(point.rows.len(), 1);
    assert_eq!(point.rows[0].values, [2, 20, 21].map(Value::Integer));

    let QueryResult::Data(mixed) = db
        .query("SELECT 7, w.*, ROW_NUMBER() OVER (ORDER BY id), v+1, RANK() OVER (ORDER BY id), 9 FROM w ORDER BY id")
        .unwrap()
    else {
        panic!("expected mixed result");
    };
    assert_eq!(mixed.rows.len(), 3);
    for (i, row) in mixed.rows.iter().enumerate() {
        let id = i as i64 + 1;
        assert_eq!(row.values, [7, id, 10 * id, id, 10 * id + 1, id, 9].map(Value::Integer));
    }
}
