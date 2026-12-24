use kleio::{Connection, QueryResult, Value};

fn seed(db: &mut Connection) {
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,age INTEGER,note TEXT UNIQUE,note_copy TEXT,marker TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES (1,24,'x','x','old'),(2,25,'y','y','old'),(3,NULL,NULL,NULL,'old'),(4,25,NULL,NULL,'old'),(5,26,'z','z','old')").unwrap();
}
fn ids(db: &mut Connection, sql: &str) -> Result<Vec<i64>, kleio::OxidbError> {
    let mut ids = db
        .query_all(sql)?
        .into_iter()
        .map(|row| match row.values[0] {
            Value::Integer(id) => id,
            _ => panic!("expected id"),
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    Ok(ids)
}
#[test]
fn null_predicates_select_only_true_rows_and_index_scan_agree() {
    let mut db = Connection::open_in_memory().unwrap();
    seed(&mut db);
    let mut failures = Vec::new();
    for (predicate, expected) in [
        ("age != 25", vec![1, 5]),
        ("age = NULL", vec![]),
        ("age != NULL", vec![]),
        ("age < 25", vec![1]),
        ("age >= 25", vec![2, 4, 5]),
        ("age IS NULL", vec![3]),
        ("age IS NOT NULL", vec![1, 2, 4, 5]),
        ("age = age", vec![1, 2, 4, 5]),
        ("note = NULL", vec![]),
        ("note_copy = NULL", vec![]),
        ("note IS NULL", vec![3, 4]),
        ("note_copy IS NULL", vec![3, 4]),
        ("note = 'y'", vec![2]),
        ("note_copy = 'y'", vec![2]),
        ("id = NULL", vec![]),
        ("id IS NULL", vec![]),
        ("id IS NOT NULL", vec![1, 2, 3, 4, 5]),
    ] {
        let sql = format!("SELECT id FROM records WHERE {predicate}");
        match ids(&mut db, &sql) {
            Ok(actual) if actual == expected => {}
            other => {
                println!("{predicate}: {other:?}, expected {expected:?}");
                failures.push(predicate);
            }
        }
    }
    assert!(failures.is_empty(), "incorrect SQL NULL predicates: {failures:?}");
    for column in ["id", "note", "note_copy"] {
        let result = db
            .execute_with_params(
                &format!("SELECT id FROM records WHERE {column} = ?"),
                &[Value::Null],
            )
            .unwrap();
        assert_eq!(result.row_count(), 0);
    }
}
#[test]
fn update_and_delete_do_not_mutate_rows_selected_only_by_unknown_predicates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("records.db");
    let mut db = Connection::open(&path).unwrap();
    seed(&mut db);
    db.execute("BEGIN").unwrap();
    let updated = db.execute("UPDATE records SET marker='pending' WHERE age != 25").unwrap();
    let modified = ids(&mut db, "SELECT id FROM records WHERE marker='pending'").unwrap();
    println!("UPDATE != selected={modified:?}; affected={:?}", updated.row_count());
    db.execute("ROLLBACK").unwrap();
    assert!(ids(&mut db, "SELECT id FROM records WHERE marker='pending'").unwrap().is_empty());
    assert_eq!(modified, vec![1, 5]);
    assert_eq!(updated, QueryResult::RowsAffected(2));
    let deleted = db.execute("DELETE FROM records WHERE age = NULL").unwrap();
    assert_eq!(deleted, QueryResult::RowsAffected(0));
    assert_eq!(
        db.execute("DELETE FROM records WHERE note_copy != NULL").unwrap(),
        QueryResult::RowsAffected(0)
    );
    assert_eq!(ids(&mut db, "SELECT id FROM records").unwrap(), vec![1, 2, 3, 4, 5]);
    assert_eq!(
        db.execute_with_params("DELETE FROM records WHERE note = ?", &[Value::Null]).unwrap(),
        QueryResult::RowsAffected(0)
    );
    assert_eq!(
        db.execute_with_params(
            "UPDATE records SET marker='wrong' WHERE note_copy = ?",
            &[Value::Null]
        )
        .unwrap(),
        QueryResult::RowsAffected(0)
    );
    db.execute("BEGIN").unwrap();
    assert_eq!(
        db.execute("DELETE FROM records WHERE age IS NULL").unwrap(),
        QueryResult::RowsAffected(1)
    );
    assert_eq!(ids(&mut db, "SELECT id FROM records").unwrap(), vec![1, 2, 4, 5]);
    db.execute("ROLLBACK").unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM records").unwrap(), vec![1, 2, 3, 4, 5]);
    assert_eq!(
        db.execute("UPDATE records SET marker='changed' WHERE age != 25").unwrap(),
        QueryResult::RowsAffected(2)
    );
    assert_eq!(
        db.execute("DELETE FROM records WHERE age IS NULL").unwrap(),
        QueryResult::RowsAffected(1)
    );
    drop(db);
    let mut db = Connection::open(&path).unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM records").unwrap(), vec![1, 2, 4, 5]);
    assert_eq!(ids(&mut db, "SELECT id FROM records WHERE marker='changed'").unwrap(), vec![1, 5]);
    assert_eq!(ids(&mut db, "SELECT id FROM records WHERE note IS NULL").unwrap(), vec![4]);
}

#[test]
fn delete_with_null_comparison_must_never_consume_unknown_rows() {
    let mut wrong = Vec::new();
    for predicate in ["age = NULL", "note_copy != NULL"] {
        let mut db = Connection::open_in_memory().unwrap();
        seed(&mut db);
        let affected = db.execute(&format!("DELETE FROM records WHERE {predicate}")).unwrap();
        let remaining = ids(&mut db, "SELECT id FROM records").unwrap();
        println!("DELETE {predicate}: affected={affected:?}, remaining={remaining:?}");
        if affected != QueryResult::RowsAffected(0) || remaining != vec![1, 2, 3, 4, 5] {
            wrong.push(predicate);
        }
    }
    assert!(wrong.is_empty(), "DELETE selected UNKNOWN rows: {wrong:?}");
}

#[test]
fn malformed_or_unsupported_direct_comparisons_are_not_masked_by_null() {
    use kleio::core::query::commands::{
        Command, ConditionValue, SelectColumnSpec, SqlConditionTree, SqlSimpleCondition,
    };
    use kleio::core::query::executor::QueryExecutor;
    use kleio::core::query::parser::parse_query;
    use kleio::core::storage::engine::InMemoryKvStore;
    use kleio::core::types::DataType;
    use kleio::core::wal::{
        log_manager::LogManager,
        writer::{WalWriter, WalWriterConfig},
    };
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let mut ex = QueryExecutor::new(
        InMemoryKvStore::new(),
        dir.path().join("indexes"),
        WalWriter::new(dir.path().join("logical.wal"), WalWriterConfig::default()),
        Arc::new(LogManager::new()),
    )
    .unwrap();
    for sql in [
        "CREATE TABLE records (id INTEGER PRIMARY KEY,age INTEGER)",
        "INSERT INTO records VALUES (1,NULL)",
    ] {
        ex.execute_command(parse_query(sql).unwrap()).unwrap();
    }
    for (op, value) in [
        ("IS NULL", DataType::Integer(5)),
        ("IS NOT NULL", DataType::Integer(5)),
        ("UNSUPPORTED", DataType::Null),
    ] {
        let cmd = Command::Select {
            columns: SelectColumnSpec::Specific(vec!["id".into()]),
            source: "records".into(),
            condition: Some(SqlConditionTree::Comparison(SqlSimpleCondition {
                column: "age".into(),
                operator: op.into(),
                value: ConditionValue::Literal(value),
            })),
            order_by: None,
            limit: None,
        };
        assert!(
            ex.execute_command(cmd).is_err(),
            "invalid operator/RHS was silently filtered: {op}"
        );
    }
    // General value equality remains distinct from SQL predicate truth.
    assert_eq!(DataType::Null, DataType::Null);
}

#[test]
fn leased_profile_still_rejects_null_key_predicates() {
    let root = tempfile::tempdir().unwrap();
    let mut db = Connection::open_transactional(root.path().join("profile")).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES (1,NULL)").unwrap();
    let wal = root.path().join("profile/rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    assert!(matches!(
        db.execute_with_params("SELECT id FROM records WHERE id = ?", &[Value::Null]),
        Err(kleio::OxidbError::NotImplemented { .. })
    ));
    assert!(matches!(
        db.execute_with_params("DELETE FROM records WHERE id = ?", &[Value::Null]),
        Err(kleio::OxidbError::NotImplemented { .. })
    ));
    assert_eq!(std::fs::read(wal).unwrap(), before);
    assert_eq!(ids(&mut db, "SELECT id FROM records").unwrap(), vec![1]);
}
