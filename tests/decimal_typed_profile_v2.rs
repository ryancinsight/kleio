use kleio::core::common::types::{ColumnType, Decimal, DecimalType};
use kleio::{Connection, Value};

fn decimal(text: &str) -> Decimal {
    DecimalType::new(20, 4).unwrap().parse_exact(text).unwrap()
}
fn amount(db: &mut Connection, id: i64) -> Option<Decimal> {
    let row = db.query_first(&format!("SELECT amount FROM measures WHERE id={id}")).unwrap()?;
    let [Value::Decimal(value)] = row.values.as_slice() else {
        panic!("expected typed Decimal: {:?}", row.values);
    };
    Some(*value)
}
fn create(db: &mut Connection) {
    db.execute(
        "CREATE TABLE measures (id INTEGER PRIMARY KEY, amount DECIMAL(20,4) NOT NULL, memo TEXT)",
    )
    .unwrap();
}

#[test]
fn typed_decimal_literals_and_parameters_keep_adjacent_high_values_exact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    create(&mut db);
    db.execute("INSERT INTO measures VALUES (1,9999999999999999.9999,'high')").unwrap();
    db.execute_with_params(
        "INSERT INTO measures (memo,amount,id) VALUES (?,?,?)",
        &[
            Value::Text("adjacent".into()),
            Value::Decimal(decimal("9999999999999999.9998")),
            Value::Integer(2),
        ],
    )
    .unwrap();
    assert_eq!(amount(&mut db, 1).unwrap().coefficient(), 99_999_999_999_999_999_999);
    assert_eq!(amount(&mut db, 2).unwrap().coefficient(), 99_999_999_999_999_999_998);
    assert!(amount(&mut db, 2) < amount(&mut db, 1));
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE measures SET amount=-0.0100 WHERE id=1").unwrap();
    db.execute("ROLLBACK").unwrap();
    assert_eq!(amount(&mut db, 1), Some(decimal("9999999999999999.9999")));
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE measures SET amount=-0.01 WHERE id=1").unwrap();
    db.execute("COMMIT").unwrap();
    assert_eq!(amount(&mut db, 1).unwrap().scale(), 4);
    drop(db);
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    assert_eq!(amount(&mut db, 1), Some(decimal("-0.0100")));
    assert_eq!(amount(&mut db, 2), Some(decimal("9999999999999999.9998")));
    assert_eq!(amount(&mut db, 2).unwrap().scale(), 4);
}

#[test]
fn v2_rejects_unqualified_decimal_semantics_and_bad_batches_before_wal_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    create(&mut db);
    db.execute("INSERT INTO measures VALUES (1,1.0000,'original')").unwrap();
    let wal = path.join("rows.db.wal");
    let original = std::fs::read(&wal).unwrap();
    for sql in [
        "CREATE TABLE invalid (id INTEGER PRIMARY KEY,x DECIMAL(39,4))",
        "CREATE TABLE invalid (id INTEGER PRIMARY KEY,x DECIMAL(20,21))",
        "CREATE TABLE invalid (id INTEGER PRIMARY KEY,x DECIMAL())",
        "CREATE TABLE invalid (id INTEGER PRIMARY KEY,x DECIMAL(0))",
        "CREATE TABLE invalid (id INTEGER PRIMARY KEY,x DECIMAL(39))",
        "CREATE TABLE invalid (id DECIMAL(20,4) PRIMARY KEY)",
        "CREATE TABLE invalid (id INTEGER PRIMARY KEY,x DECIMAL(20,4) UNIQUE)",
        "INSERT INTO measures VALUES (2,1.0000,'good'),(3,1.00001,'bad')",
        "INSERT INTO measures VALUES (2,10000000000000000.0000,'overflow')",
        "INSERT INTO measures VALUES (2,'1.0000','text')",
        "UPDATE measures SET amount=1.00001 WHERE id=1",
        "SELECT id FROM measures WHERE amount=id",
        "SELECT id FROM measures WHERE amount=1.0000 AND id=1",
        "SELECT id FROM measures ORDER BY amount",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    assert!(db
        .execute_with_params("UPDATE measures SET amount=? WHERE id=1", &[Value::Float(1.0)])
        .is_err());
    assert!(db
        .execute_with_params("UPDATE measures SET amount=? WHERE id=1", &[Value::Integer(1)])
        .is_err());
    assert_eq!(std::fs::read(&wal).unwrap(), original);
    assert_eq!(amount(&mut db, 1), Some(decimal("1.0000")));
    assert!(amount(&mut db, 2).is_none());
}

#[test]
fn manifest_gate_does_not_rewrite_v1_or_v2_and_legacy_ddl_rejects() {
    let dir = tempfile::tempdir().unwrap();
    let v1 = dir.path().join("v1");
    let v2 = dir.path().join("v2");
    let legacy = dir.path().join("legacy").join("rows.db");
    std::fs::create_dir(legacy.parent().unwrap()).unwrap();
    assert!(kleio::core::query::parser::parse_query(
        "CREATE TABLE invalid (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))"
    )
    .is_err());
    let mut old = Connection::open(&legacy).unwrap();
    assert!(old
        .execute("CREATE TABLE invalid (id INTEGER PRIMARY KEY, amount DECIMAL(20,4))")
        .is_err());
    assert!(old.query_all("SELECT id FROM invalid").is_err());
    drop(old);
    let mut first = Connection::open_transactional(&v1).unwrap();
    assert!(first
        .execute("CREATE TABLE invalid (id INTEGER PRIMARY KEY, amount DECIMAL(20,4))")
        .is_err());
    first.execute("CREATE TABLE plain (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    drop(first);
    let mut second = Connection::open_decimal_transactional(&v2).unwrap();
    create(&mut second);
    drop(second);
    for (path, is_v1) in [(&v1, true), (&v2, false)] {
        let manifest = std::fs::read(path.join("manifest")).unwrap();
        let wal = std::fs::read(path.join("rows.db.wal")).unwrap();
        assert!(if is_v1 {
            Connection::open_decimal_transactional(path).is_err()
        } else {
            Connection::open_transactional(path).is_err()
        });
        for name in ["rows.db", "ROWS.DB", "other.db"] {
            assert!(Connection::open(path.join(name)).is_err());
        }
        assert!(!path.join("oxidb.wal").exists());
        assert!(!path.join("other.db").exists());
        assert!(!path.join("other.db.wal").exists());
        assert_eq!(std::fs::read(path.join("manifest")).unwrap(), manifest);
        assert_eq!(std::fs::read(path.join("rows.db.wal")).unwrap(), wal);
    }
    assert!(Connection::open_transactional(&v1).is_ok());
    assert!(Connection::open_decimal_transactional(&v2).is_ok());
}

#[test]
fn typed_adapter_wire_appends_tag_without_changing_legacy_bytes() {
    eprintln!(
        "layout Value={} DataType={} ColumnType={} ValueView={}",
        std::mem::size_of::<Value>(),
        std::mem::size_of::<kleio::core::types::DataType>(),
        std::mem::size_of::<ColumnType>(),
        std::mem::size_of::<kleio::core::zero_cost::views::value_view::ValueView>()
    );
    use kleio::core::common::bincode_compat::{Deserialize, Serialize};
    let value = Value::Decimal(decimal("9999999999999999.9999"));
    let mut bytes = Vec::new();
    Serialize::serialize(&value, &mut bytes).unwrap();
    assert_eq!(bytes[0], 7);
    assert_eq!(&bytes[1..17], &99_999_999_999_999_999_999_i128.to_le_bytes());
    assert_eq!(bytes[17], 4);
    let restored = Value::deserialize(&mut bytes.as_slice()).unwrap();
    assert_eq!(restored, value);
    let mut old = Vec::new();
    Serialize::serialize(&Value::Integer(9007199254740993), &mut old).unwrap();
    assert_eq!(old[0], 0);
    assert_eq!(&old[1..], &9007199254740993_i64.to_le_bytes());
    assert_eq!(
        serde_json::to_string(&ColumnType::Decimal(DecimalType::new(20, 4).unwrap())).unwrap(),
        r#"{"Decimal":{"precision":20,"scale":4}}"#
    );
}

#[test]
#[ignore = "private guarded subprocess entry point"]
fn decimal_worker() {
    let Some(raw_path) = std::env::var_os("KLEIO_DECIMAL_WORKER_PATH") else {
        return;
    };
    let Ok(mode) = std::env::var("KLEIO_DECIMAL_WORKER_MODE") else {
        return;
    };
    let path = std::path::PathBuf::from(raw_path);
    let (predicate, decision) =
        mode.strip_prefix("predicate-").map_or((false, mode.as_str()), |decision| (true, decision));
    assert!(matches!(decision, "commit" | "rollback" | "abandon"));
    let parent = path.parent().unwrap();
    assert_eq!(path.file_name().unwrap(), "profile");
    assert!(parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("kleio-decimal-crash-")));
    let marker = parent.join("fixture-marker");
    assert!(std::fs::symlink_metadata(&marker).unwrap().file_type().is_file());
    assert_eq!(std::fs::read(&marker).unwrap(), b"synthetic decimal subprocess fixture v1");
    assert!(!path.exists());
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    create(&mut db);
    db.execute("INSERT INTO measures VALUES (1,9999999999999999.9999,'original')").unwrap();
    db.execute("BEGIN").unwrap();
    let update = if predicate {
        "UPDATE measures SET amount=9999999999999999.9998 WHERE amount>9999999999999999.99985"
    } else {
        "UPDATE measures SET amount=9999999999999999.9998 WHERE id=1"
    };
    assert_eq!(db.execute_update(update).unwrap(), 1);
    db.execute("INSERT INTO measures VALUES (2,-0.0100,'signed')").unwrap();
    assert_eq!(amount(&mut db, 1).unwrap().coefficient(), 99_999_999_999_999_999_998);
    assert_eq!(amount(&mut db, 2).unwrap().coefficient(), -100);
    match decision {
        "commit" => {
            db.execute("COMMIT").unwrap();
        }
        "rollback" => {
            db.execute("ROLLBACK").unwrap();
        }
        "abandon" => {}
        _ => unreachable!(),
    }
    // Deliberately bypass destructors; the physical decision must suffice.
    std::process::exit(0);
}

#[test]
fn independent_decimal_commit_rollback_abandon_subprocess_reopen_oracle() {
    for (mode, expected, second) in [
        ("commit", 99_999_999_999_999_999_998_i128, Some(-100_i128)),
        ("rollback", 99_999_999_999_999_999_999_i128, None),
        ("abandon", 99_999_999_999_999_999_999_i128, None),
        ("predicate-commit", 99_999_999_999_999_999_998_i128, Some(-100_i128)),
        ("predicate-rollback", 99_999_999_999_999_999_999_i128, None),
        ("predicate-abandon", 99_999_999_999_999_999_999_i128, None),
    ] {
        let dir = tempfile::Builder::new().prefix("kleio-decimal-crash-").tempdir().unwrap();
        std::fs::write(
            dir.path().join("fixture-marker"),
            b"synthetic decimal subprocess fixture v1",
        )
        .unwrap();
        let path = dir.path().join("profile");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "decimal_worker", "--nocapture"])
            .env("KLEIO_DECIMAL_WORKER_PATH", &path)
            .env("KLEIO_DECIMAL_WORKER_MODE", mode)
            .output()
            .unwrap();
        assert!(output.status.success(), "{mode}: {:?}", output);
        let mut db = Connection::open_decimal_transactional(&path).unwrap();
        let first = amount(&mut db, 1).unwrap();
        assert_eq!((first.coefficient(), first.scale()), (expected, 4));
        assert_eq!(
            amount(&mut db, 2).map(|v| (v.coefficient(), v.scale())),
            second.map(|v| (v, 4))
        );
        assert_eq!(
            db.query_all("SELECT id,amount FROM measures").unwrap().len(),
            if second.is_some() { 2 } else { 1 }
        );
        db.execute("INSERT INTO measures VALUES (3,0.0000,'after reopen')").unwrap();
        assert_eq!(amount(&mut db, 3), Some(decimal("0.0000")));
    }
}

#[test]
fn decimal_schema_rollback_and_nullable_payload_preserve_old_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("CREATE TABLE discarded (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("INSERT INTO discarded VALUES (1,1.0000)").unwrap();
    db.execute("ROLLBACK").unwrap();
    assert!(db.query_all("SELECT * FROM discarded").is_err());
    db.execute("CREATE TABLE nullable (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("INSERT INTO nullable VALUES (1,NULL)").unwrap();
    drop(db);
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    assert!(db.query_all("SELECT * FROM discarded").is_err());
    assert_eq!(
        db.query_first("SELECT amount FROM nullable WHERE id=1").unwrap().unwrap().values,
        vec![Value::Null]
    );
}

#[test]
fn vendor_corpus_is_preserved_as_typed_sql_payloads_after_reopen() {
    use std::collections::BTreeMap;
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/logical-migration/v1/expected.json")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    create(&mut db);
    let mut expected = BTreeMap::new();
    db.execute("BEGIN").unwrap();
    for row in fixture["rows"].as_array().unwrap() {
        let id = row[0].as_str().unwrap().parse::<i64>().unwrap();
        let value = decimal(row[1].as_str().unwrap());
        let memo = row[2].as_str().map_or(Value::Null, |text| Value::Text(text.into()));
        db.execute_with_params(
            "INSERT INTO measures VALUES (?,?,?)",
            &[Value::Integer(id), Value::Decimal(value), memo.clone()],
        )
        .unwrap();
        expected.insert(id, (value.coefficient(), value.scale(), memo));
    }
    db.execute("COMMIT").unwrap();
    drop(db);
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    let actual = db
        .query_all("SELECT id,amount,memo FROM measures")
        .unwrap()
        .into_iter()
        .map(|row| {
            let [Value::Integer(id), Value::Decimal(amount), memo] = row.values.as_slice() else {
                panic!("unexpected typed row")
            };
            (*id, (amount.coefficient(), amount.scale(), memo.clone()))
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(actual, expected);
    for (id, (coefficient, scale, _)) in expected {
        let restored = amount(&mut db, id).unwrap();
        assert_eq!((restored.coefficient(), restored.scale()), (coefficient, scale));
    }
}

#[test]
fn decimal_not_null_admission_preserves_committed_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    create(&mut db);
    db.execute("INSERT INTO measures VALUES (1,1.0000,'original')").unwrap();
    let wal = path.join("rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    for sql in [
        "INSERT INTO measures VALUES (2,NULL,'bad')",
        "INSERT INTO measures (id,memo) VALUES (3,'missing')",
        "UPDATE measures SET amount=NULL WHERE id=1",
        "INSERT INTO measures VALUES (2,2.0000,'candidate'),(3,NULL,'bad')",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
        assert_eq!(amount(&mut db, 1), Some(decimal("1.0000")));
        assert!(amount(&mut db, 2).is_none());
        assert!(amount(&mut db, 3).is_none());
    }
    assert!(db
        .execute_with_params("UPDATE measures SET amount=? WHERE id=1", &[Value::Null])
        .is_err());
    let after = std::fs::read(&wal).unwrap();
    assert!(after.starts_with(&before), "existing WAL bytes changed");
    eprintln!("NOT NULL rejected writes: WAL before={} after={}", before.len(), after.len());
    drop(db);
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    assert_eq!(amount(&mut db, 1), Some(decimal("1.0000")));
    assert!(amount(&mut db, 2).is_none());
    assert!(amount(&mut db, 3).is_none());
}

fn predicate_ids(rows: Vec<kleio::api::types::Row>) -> Vec<i64> {
    let mut ids: Vec<_> = rows
        .into_iter()
        .map(|row| {
            let [Value::Integer(id)] = row.values.as_slice() else {
                panic!("unexpected projection");
            };
            *id
        })
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn leased_decimal_predicates_match_independent_exact_row_oracle() {
    use kleio::api::types::QueryResult;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4),memo TEXT)")
        .unwrap();
    db.execute("INSERT INTO samples VALUES (1,-0.0100,'neg'),(2,0.0000,'zero'),(3,9999999999999999.9998,'low'),(4,9999999999999999.9999,'high'),(5,NULL,'null')").unwrap();
    let cases: [(&str, &[i64]); 15] = [
        ("amount=9999999999999999.9999", &[4]),
        ("amount!=9999999999999999.9999", &[1, 2, 3]),
        ("amount<9999999999999999.99985", &[1, 2, 3]),
        ("amount>9999999999999999.99985", &[4]),
        ("amount<=9999999999999999.9998", &[1, 2, 3]),
        ("amount>=9999999999999999.9998", &[3, 4]),
        ("amount=-0.01", &[1]),
        ("amount>=0", &[2, 3, 4]),
        ("amount<10000000000000000", &[1, 2, 3, 4]),
        ("amount>99999999999999999999999999999999999999", &[]),
        ("amount=NULL", &[]),
        ("amount!=NULL", &[]),
        ("amount<NULL", &[]),
        ("amount IS NULL", &[5]),
        ("amount IS NOT NULL", &[1, 2, 3, 4]),
    ];
    for (pred, expected) in cases {
        let sql = format!("SELECT id FROM samples WHERE {pred}");
        assert_eq!(predicate_ids(db.query_all(&sql).unwrap()), expected, "{pred}");
    }
    let bound_threshold = Decimal::parse_literal("9999999999999999.99985").unwrap();
    let value = Value::Decimal(bound_threshold);
    let QueryResult::Data(data) =
        db.execute_with_params("SELECT id FROM samples WHERE amount>?", &[value]).unwrap()
    else {
        panic!("expected rows");
    };
    assert_eq!(predicate_ids(data.rows), vec![4]);
    let QueryResult::Data(data) =
        db.execute_with_params("SELECT id FROM samples WHERE amount<=?", &[Value::Null]).unwrap()
    else {
        panic!("expected rows");
    };
    assert!(data.rows.is_empty());
    let wal = path.join("rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    for sql in [
        "SELECT id FROM samples WHERE amount=id",
        "SELECT id FROM samples WHERE amount<1 AND id=1",
        "SELECT id FROM samples WHERE NOT amount=0",
        "SELECT id FROM samples WHERE amount='0'",
        "SELECT id FROM samples ORDER BY amount",
        "SELECT id FROM samples WHERE amount>999999999999999999999999999999999999999",
        "UPDATE samples SET memo='bad' WHERE amount=0 OR id=2",
        "DELETE FROM samples WHERE amount=id",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    for value in [Value::Float(0.0), Value::Integer(0), Value::Text("0".into())] {
        assert!(db
            .execute_with_params("SELECT id FROM samples WHERE amount>=?", &[value])
            .is_err());
    }
    assert_eq!(std::fs::read(&wal).unwrap(), before);
    db.execute("BEGIN").unwrap();
    assert_eq!(db.execute_update("UPDATE samples SET memo='changed' WHERE amount>=0").unwrap(), 3);
    assert_eq!(
        db.execute_update("DELETE FROM samples WHERE amount>9999999999999999.99985").unwrap(),
        1
    );
    assert_eq!(
        predicate_ids(db.query_all("SELECT id FROM samples WHERE amount>=0").unwrap()),
        vec![2, 3]
    );
    db.execute("ROLLBACK").unwrap();
    assert_eq!(
        predicate_ids(db.query_all("SELECT id FROM samples WHERE amount>=0").unwrap()),
        vec![2, 3, 4]
    );
    assert_eq!(
        db.query_first("SELECT memo FROM samples WHERE id=4").unwrap().unwrap().values,
        vec![Value::Text("high".into())]
    );
    db.execute("BEGIN").unwrap();
    assert_eq!(
        db.execute_with_params(
            "UPDATE samples SET amount=0.0000 WHERE amount<=?",
            &[Value::Decimal(Decimal::parse_literal("-0.01").unwrap())]
        )
        .unwrap()
        .row_count(),
        1
    );
    assert_eq!(db.execute_update("DELETE FROM samples WHERE amount IS NULL").unwrap(), 1);
    db.execute("COMMIT").unwrap();
    drop(db);
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    assert_eq!(
        predicate_ids(db.query_all("SELECT id FROM samples WHERE amount=0").unwrap()),
        vec![1, 2]
    );
    assert_eq!(
        predicate_ids(
            db.query_all("SELECT id FROM samples WHERE amount>=9999999999999999.9998").unwrap()
        ),
        vec![3, 4]
    );
    assert!(db.query_first("SELECT id FROM samples WHERE id=5").unwrap().is_none());
    assert_eq!(
        db.query_first("SELECT memo FROM samples WHERE id=4").unwrap().unwrap().values,
        vec![Value::Text("high".into())]
    );
}

#[test]
fn signed_38_digit_decimal_bound_predicate_oracle() {
    use kleio::api::types::QueryResult;
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_decimal_transactional(dir.path().join("v2")).unwrap();
    db.execute("CREATE TABLE extreme (id INTEGER PRIMARY KEY,amount DECIMAL(38,0))").unwrap();
    let max = 10_i128.pow(38) - 1;
    let inputs = [-max, -max + 1, -1, 0, 1, max - 1, max];
    for (index, amount) in inputs.iter().copied().enumerate() {
        db.execute_with_params(
            "INSERT INTO extreme VALUES (?,?)",
            &[
                Value::Integer(index as i64),
                Value::Decimal(Decimal::from_coefficient(amount, 0).unwrap()),
            ],
        )
        .unwrap();
    }
    db.execute("INSERT INTO extreme VALUES (7,NULL)").unwrap();
    // Independent integer-order oracle for each sign and neighboring magnitude,
    // since all source coefficients have scale zero.
    for threshold in inputs {
        for op in ["=", "!=", "<", "<=", ">", ">="] {
            let expected: Vec<_> = inputs
                .iter()
                .copied()
                .enumerate()
                .filter_map(|(index, value)| {
                    let matches = match op {
                        "=" => value == threshold,
                        "!=" => value != threshold,
                        "<" => value < threshold,
                        "<=" => value <= threshold,
                        ">" => value > threshold,
                        ">=" => value >= threshold,
                        _ => unreachable!(),
                    };
                    matches.then_some(index as i64)
                })
                .collect();
            let sql = format!("SELECT id FROM extreme WHERE amount{op}?");
            let QueryResult::Data(data) = db
                .execute_with_params(
                    &sql,
                    &[Value::Decimal(Decimal::from_coefficient(threshold, 0).unwrap())],
                )
                .unwrap()
            else {
                panic!("expected typed rows")
            };
            assert_eq!(predicate_ids(data.rows), expected, "{op} {threshold}");
        }
    }
    // A scale-38 threshold cannot be encoded as an integral column value, yet
    // mathematical ordering must still include all negative integers and zero.
    let tiny = Decimal::parse_literal("0.00000000000000000000000000000000000001").unwrap();
    let QueryResult::Data(data) = db
        .execute_with_params("SELECT id FROM extreme WHERE amount<?", &[Value::Decimal(tiny)])
        .unwrap()
    else {
        panic!("expected typed rows")
    };
    assert_eq!(predicate_ids(data.rows), vec![0, 1, 2, 3]);
}

#[test]
fn exact_projected_decimal_order_is_stable_and_matches_postgresql_default_nulls() {
    use kleio::api::types::QueryResult;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.execute("CREATE TABLE sorted (id INTEGER PRIMARY KEY,amount DECIMAL(38,4),memo TEXT)")
        .unwrap();
    // Deliberately shuffled seed order, equal values, two NULLs, adjacent high
    // values and signed coefficients. Oracle lists are independent literals.
    for (id, amount) in [
        (5, "9999999999999999.9999"),
        (2, "-0.0100"),
        (6, "9999999999999999.9998"),
        (4, "1.0000"),
        (1, "-9999999999999999.9999"),
        (7, "1.0000"),
        (3, "0.0000"),
    ] {
        db.execute_with_params(
            "INSERT INTO sorted VALUES (?,?,?)",
            &[
                Value::Integer(id),
                Value::Decimal(Decimal::parse_literal(amount).unwrap()),
                Value::Text(format!("row{id}")),
            ],
        )
        .unwrap();
    }
    db.execute("INSERT INTO sorted VALUES (9,NULL,'nine'),(8,NULL,'eight')").unwrap();
    let check = |db: &mut Connection, sql: &str, expected: &[i64]| {
        let QueryResult::Data(data) = db.query(sql).unwrap() else { panic!("expected row set") };
        assert_eq!(data.columns, vec!["memo", "amount", "id"]);
        let ids: Vec<_> = data
            .rows
            .iter()
            .map(|row| {
                let [Value::Text(_), Value::Decimal(_) | Value::Null, Value::Integer(id)] =
                    row.values.as_slice()
                else {
                    panic!("bad projection shape")
                };
                *id
            })
            .collect();
        assert_eq!(ids, expected, "{sql}");
    };
    check(
        &mut db,
        "SELECT memo,amount,id FROM sorted ORDER BY amount,id",
        &[1, 2, 3, 4, 7, 6, 5, 8, 9],
    );
    check(
        &mut db,
        "SELECT memo,amount,id FROM sorted ORDER BY amount ASC,id DESC",
        &[1, 2, 3, 7, 4, 6, 5, 9, 8],
    );
    check(
        &mut db,
        "SELECT memo,amount,id FROM sorted ORDER BY amount DESC,id ASC",
        &[8, 9, 5, 6, 4, 7, 3, 2, 1],
    );
    check(
        &mut db,
        "SELECT memo,amount,id FROM sorted WHERE amount>=0 ORDER BY amount DESC,id ASC",
        &[5, 6, 4, 7, 3],
    );
    let QueryResult::Data(data) = db
        .execute_with_params(
            "SELECT amount,id FROM sorted WHERE amount>? ORDER BY amount,id",
            &[Value::Decimal(Decimal::parse_literal("9999999999999999.99985").unwrap())],
        )
        .unwrap()
    else {
        panic!("expected row set")
    };
    assert_eq!(data.columns, vec!["amount", "id"]);
    assert_eq!(data.rows.len(), 1);
    assert_eq!(data.rows[0].values[1], Value::Integer(5));
    let plain = db.query_all("SELECT id,amount FROM sorted").unwrap();
    let stable = db.query_all("SELECT id,amount FROM sorted ORDER BY amount").unwrap();
    for target in [Value::Decimal(Decimal::parse_literal("1").unwrap()), Value::Null] {
        let ties = |rows: &Vec<kleio::api::types::Row>| {
            rows.iter()
                .filter(|row| row.values[1] == target)
                .map(|row| row.values[0].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ties(&plain), ties(&stable));
    }
    let wal = path.join("rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    for sql in [
        "SELECT id FROM sorted ORDER BY amount",
        "SELECT amount FROM sorted ORDER BY id",
        "SELECT amount,id FROM sorted ORDER BY amount,memo",
        "SELECT amount,id FROM sorted ORDER BY amount,id,amount",
        "SELECT amount FROM sorted ORDER BY amount LIMIT 1",
        "SELECT amount FROM sorted ORDER BY amount NULLS FIRST",
        "SELECT amount FROM sorted GROUP BY amount ORDER BY amount",
        "SELECT amount FROM sorted ORDER BY absent",
    ] {
        assert!(db.query(sql).is_err(), "{sql}");
    }
    assert_eq!(std::fs::read(&wal).unwrap(), before);
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE sorted SET amount=2.0000 WHERE id=1").unwrap();
    check(
        &mut db,
        "SELECT memo,amount,id FROM sorted ORDER BY amount,id",
        &[2, 3, 4, 7, 1, 6, 5, 8, 9],
    );
    db.execute("ROLLBACK").unwrap();
    drop(db);
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    check(
        &mut db,
        "SELECT memo,amount,id FROM sorted ORDER BY amount DESC,id ASC",
        &[8, 9, 5, 6, 4, 7, 3, 2, 1],
    );

    let v1 = dir.path().join("v1");
    let mut legacy = Connection::open_transactional(&v1).unwrap();
    legacy.execute("CREATE TABLE plain (id INTEGER PRIMARY KEY,amount INTEGER)").unwrap();
    legacy.execute("INSERT INTO plain VALUES (1,2)").unwrap();
    assert!(legacy.query("SELECT amount FROM plain ORDER BY amount").is_err());
}
