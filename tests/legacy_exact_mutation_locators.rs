use kleio::{Connection, Value};

fn read(db: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut rows = db.query_all(sql).unwrap().into_iter().map(|row| row.values).collect::<Vec<_>>();
    rows.sort_by_key(|row| match row.first() {
        Some(Value::Integer(id)) => *id,
        _ => 0,
    });
    rows
}

#[test]
fn integer_and_string_tokens_never_redirect_scan_or_index_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    for table in
        ["IntegerRecords", "Records", "StringRecords", "IntegerRecords_archive", "integerRecords"]
    {
        db.execute(&format!(
            "CREATE TABLE {table} (IntegerId INTEGER PRIMARY KEY,name TEXT UNIQUE)"
        ))
        .unwrap();
        db.execute(&format!("INSERT INTO {table} VALUES (1,'source'),(2,'other')")).unwrap();
    }
    db.execute("UPDATE IntegerRecords SET name='changed' WHERE name='source'").unwrap();
    db.execute("UPDATE StringRecords SET name='scan'").unwrap_err(); // duplicate UNIQUE across 2 rows
    db.execute("UPDATE StringRecords SET name='scan' WHERE IntegerId > 1").unwrap();
    assert_eq!(
        read(&mut db, "SELECT IntegerId,name FROM IntegerRecords"),
        vec![
            vec![Value::Integer(1), Value::Text("changed".into())],
            vec![Value::Integer(2), Value::Text("other".into())]
        ]
    );
    assert_eq!(
        read(&mut db, "SELECT IntegerId,name FROM StringRecords WHERE IntegerId=2"),
        vec![vec![Value::Integer(2), Value::Text("scan".into())]]
    );
    for table in ["Records", "IntegerRecords_archive", "integerRecords"] {
        assert_eq!(
            read(&mut db, &format!("SELECT IntegerId,name FROM {table}")),
            vec![
                vec![Value::Integer(1), Value::Text("source".into())],
                vec![Value::Integer(2), Value::Text("other".into())]
            ]
        );
    }
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE IntegerRecords SET name='pending' WHERE IntegerId > 0").unwrap_err();
    assert!(db.execute("COMMIT").is_err());
    let before = read(&mut db, "SELECT IntegerId,name FROM IntegerRecords");
    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM IntegerRecords WHERE IntegerId=1").unwrap();
    assert_eq!(read(&mut db, "SELECT IntegerId,name FROM IntegerRecords").len(), 1);
    db.execute("ROLLBACK").unwrap();
    assert_eq!(read(&mut db, "SELECT IntegerId,name FROM IntegerRecords"), before);
    assert_eq!(
        read(&mut db, "SELECT IntegerId,name FROM IntegerRecords WHERE name='changed'").len(),
        1
    );
    db.execute("DELETE FROM IntegerRecords WHERE IntegerId > 1").unwrap();
    assert_eq!(read(&mut db, "SELECT IntegerId,name FROM IntegerRecords").len(), 1);
    assert_eq!(read(&mut db, "SELECT IntegerId,name FROM Records").len(), 2);
    drop(db);
    let mut db = Connection::open(&path).unwrap();
    assert_eq!(
        read(&mut db, "SELECT IntegerId,name FROM IntegerRecords"),
        vec![vec![Value::Integer(1), Value::Text("changed".into())]]
    );
    assert_eq!(read(&mut db, "SELECT IntegerId,name FROM Records").len(), 2);
    assert_eq!(read(&mut db, "SELECT IntegerId,name FROM IntegerRecords_archive").len(), 2);
}

#[test]
fn text_primary_delete_uses_legacy_canonical_key_not_raw_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open(dir.path().join("legacy.db")).unwrap();
    db.execute("CREATE TABLE StringRecords (StringCode TEXT PRIMARY KEY, note TEXT)").unwrap();
    db.execute("CREATE TABLE Records (StringCode TEXT PRIMARY KEY,note TEXT)").unwrap();
    for table in ["StringRecords", "Records"] {
        db.execute(&format!("INSERT INTO {table} VALUES ('String(value)','original')")).unwrap();
    }
    assert!(db.execute("INSERT INTO StringRecords VALUES ('bad_pk_raw','unsafe')").is_err());
    db.execute("UPDATE StringRecords SET note='scan'").unwrap();
    assert_eq!(
        read(&mut db, "SELECT note FROM StringRecords WHERE StringCode='String(value)'"),
        vec![vec![Value::Text("scan".into())]]
    );
    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM StringRecords WHERE StringCode='String(value)'").unwrap();
    assert!(read(&mut db, "SELECT note FROM StringRecords").is_empty());
    db.execute("ROLLBACK").unwrap();
    assert_eq!(
        read(&mut db, "SELECT note FROM StringRecords"),
        vec![vec![Value::Text("scan".into())]]
    );
    db.execute("DELETE FROM StringRecords").unwrap();
    assert!(read(&mut db, "SELECT note FROM StringRecords").is_empty());
    assert_eq!(
        read(&mut db, "SELECT note FROM Records"),
        vec![vec![Value::Text("original".into())]]
    );
}

#[test]
fn drop_table_preserves_sibling_rows_and_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    for table in ["IntegerRecords", "IntegerRecords_archive"] {
        db.execute(&format!("CREATE TABLE {table} (customId INTEGER PRIMARY KEY,name TEXT)"))
            .unwrap();
        db.execute(&format!("INSERT INTO {table} VALUES (1,'row')")).unwrap();
    }
    db.execute("BEGIN").unwrap();
    assert!(db.execute("DROP TABLE IntegerRecords").is_err());
    db.execute("ROLLBACK").unwrap();
    assert_eq!(read(&mut db, "SELECT customId,name FROM IntegerRecords").len(), 1);
    db.execute("DROP TABLE IntegerRecords").unwrap();
    assert!(db.query_all("SELECT customId FROM IntegerRecords").is_err());
    assert_eq!(
        read(&mut db, "SELECT customId,name FROM IntegerRecords_archive WHERE customId=1").len(),
        1
    );
    drop(db);
    let mut db = Connection::open(&path).unwrap();
    assert_eq!(
        read(&mut db, "SELECT customId,name FROM IntegerRecords_archive WHERE customId=1").len(),
        1
    );
}

#[test]
fn exact_original_single_row_nonindexed_update_never_touches_other_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE IntegerRecords (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("CREATE TABLE Records (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO IntegerRecords VALUES (1,'source')").unwrap();
    db.execute("INSERT INTO Records VALUES (1,'other')").unwrap();
    assert_eq!(db.execute("UPDATE IntegerRecords SET name='new'").unwrap().row_count(), 1);
    for (table, expected) in [("IntegerRecords", "new"), ("Records", "other")] {
        assert_eq!(
            read(&mut db, &format!("SELECT id,name FROM {table}")),
            vec![vec![Value::Integer(1), Value::Text(expected.into())]]
        );
    }
}
