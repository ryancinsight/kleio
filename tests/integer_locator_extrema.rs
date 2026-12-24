use kleio::{Connection, QueryResult, Value};
use std::path::Path;

fn opened(mode: u8, path: &Path) -> Connection {
    match mode {
        0 => Connection::open(path.join("rows.db")),
        1 => Connection::open_transactional(path),
        2 => Connection::open_decimal_transactional(path),
        3 => Connection::open_indexed_decimal_transactional(path),
        _ => unreachable!(),
    }
    .unwrap()
}
fn memo(db: &mut Connection, table: &str, id: i64) -> Option<String> {
    let QueryResult::Data(result) = db
        .execute_with_params(
            &format!("SELECT memo FROM {table} WHERE IntegerKey=?"),
            &[Value::Integer(id)],
        )
        .unwrap()
    else {
        panic!("expected typed SQL result")
    };
    if result.rows.is_empty() {
        return None;
    }
    assert_eq!(result.rows.len(), 1);
    let [Value::Text(value)] = result.rows[0].values.as_slice() else { panic!("expected text") };
    Some(value.clone())
}
#[test]
fn signed_integer_locator_mutations_and_recovery_agree_across_legacy_and_leased_modes() {
    for mode in 0..=3 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile");
        if mode == 0 {
            std::fs::create_dir(&path).unwrap();
        }
        let mut db = opened(mode, &path);
        for table in ["IntegerRecords", "StringRecords", "Records"] {
            db.execute(&format!("CREATE TABLE {table} (IntegerKey INTEGER PRIMARY KEY,memo TEXT)"))
                .unwrap();
            for id in [i64::MIN, -1, 0, i64::MAX] {
                db.execute_with_params(
                    &format!("INSERT INTO {table} VALUES (?,?)"),
                    &[Value::Integer(id), Value::Text(format!("{table}:{id}"))],
                )
                .unwrap();
                assert_eq!(memo(&mut db, table, id), Some(format!("{table}:{id}")));
            }
        }
        db.begin_transaction().unwrap();
        db.execute_with_params(
            "UPDATE IntegerRecords SET memo=? WHERE IntegerKey=?",
            &[Value::Text("temporary".into()), Value::Integer(i64::MIN)],
        )
        .unwrap();
        db.execute_with_params(
            "DELETE FROM StringRecords WHERE IntegerKey=?",
            &[Value::Integer(i64::MAX)],
        )
        .unwrap();
        assert_eq!(memo(&mut db, "IntegerRecords", i64::MIN), Some("temporary".into()));
        assert_eq!(memo(&mut db, "StringRecords", i64::MAX), None);
        db.rollback().unwrap();
        assert_eq!(
            memo(&mut db, "IntegerRecords", i64::MIN),
            Some(format!("IntegerRecords:{}", i64::MIN))
        );
        assert_eq!(
            memo(&mut db, "StringRecords", i64::MAX),
            Some(format!("StringRecords:{}", i64::MAX))
        );
        db.begin_transaction().unwrap();
        db.execute_with_params(
            "UPDATE IntegerRecords SET memo=? WHERE IntegerKey=?",
            &[Value::Text("committed".into()), Value::Integer(i64::MAX)],
        )
        .unwrap();
        db.execute_with_params(
            "DELETE FROM StringRecords WHERE IntegerKey=?",
            &[Value::Integer(i64::MIN)],
        )
        .unwrap();
        db.commit().unwrap();
        drop(db);
        let mut db = opened(mode, &path);
        assert_eq!(memo(&mut db, "IntegerRecords", i64::MAX), Some("committed".into()));
        assert_eq!(memo(&mut db, "StringRecords", i64::MIN), None);
        assert_eq!(memo(&mut db, "IntegerRecords", 0), Some("IntegerRecords:0".into()));
        for id in [i64::MIN, -1, 0, i64::MAX] {
            assert_eq!(memo(&mut db, "Records", id), Some(format!("Records:{id}")));
        }
        if mode == 3 {
            db.execute("CREATE TABLE amounts (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))")
                .unwrap();
            for (id, amount) in
                [(i64::MIN, "1.0000"), (i64::MAX, "1.0000"), (0, "2.0000"), (-1, "2.0000")]
            {
                db.execute_with_params(
                    "INSERT INTO amounts VALUES (?,?)",
                    &[
                        Value::Integer(id),
                        Value::Decimal(
                            kleio::core::common::types::Decimal::parse_literal(amount).unwrap(),
                        ),
                    ],
                )
                .unwrap();
            }
            db.execute("CREATE INDEX AmountIndex ON amounts (amount)").unwrap();
            let ids = |db: &mut Connection| {
                db.query_all("SELECT id,amount FROM amounts WHERE amount=1 ORDER BY amount,id")
                    .unwrap()
                    .into_iter()
                    .map(|row| row.values[0].clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(ids(&mut db), [Value::Integer(i64::MIN), Value::Integer(i64::MAX)]);
            drop(db);
            let mut db = opened(mode, &path);
            assert_eq!(ids(&mut db), [Value::Integer(i64::MIN), Value::Integer(i64::MAX)]);
        }
    }
}
