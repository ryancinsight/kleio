use kleio::core::common::types::{Decimal, DecimalError, DecimalType};
use kleio::core::query::sql::ast::{AggregateFunction, SelectColumn, Statement};
use kleio::core::query::sql::parser::SqlParser;
use kleio::core::query::sql::tokenizer::{Token, Tokenizer};
use kleio::{Connection, OxidbError, QueryResult, Value};

fn parse_sql(sql: &str) -> Result<Statement, String> {
    let mut tokenizer = Tokenizer::new(sql);
    let tokens = tokenizer.tokenize().map_err(|e| e.to_string())?;
    let mut parser = SqlParser::new(tokens);
    parser.parse().map_err(|e| e.to_string())
}

fn row_ids(db: &mut Connection, sql: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = db
        .query_all(sql)
        .unwrap()
        .into_iter()
        .map(|row| match row.values.first() {
            Some(Value::Integer(id)) => *id,
            other => panic!("expected integer id, got {other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn issue_138_transactional_preflight_rejections_preserve_active_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_transactional(dir.path().join("v1")).unwrap();
    db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, note TEXT)")
        .unwrap();
    db.execute("INSERT INTO items VALUES (1, 'seed', 'ok')").unwrap();

    // Every one of the five preflight rejections must leave BEGIN intact so
    // subsequent work and an explicit ROLLBACK still operate on the active tx.
    let bad_statements = [
        "SELECT unknowncol FROM items",
        "INSERT INTO items (id, note) VALUES (2, 'omitted not null')",
        "INSERT INTO items VALUES (2, NULL, 'explicit null')",
        "UPDATE items SET name = NULL WHERE id = 1",
        "UPDATE items SET name = 'a', name = 'b' WHERE id = 1",
        "UPDATE items SET name = 'a', name = 'b' WHERE id = 999",
        "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)",
    ];

    for bad_sql in bad_statements {
        db.execute("BEGIN").unwrap();
        db.execute("INSERT INTO items VALUES (10, 'staged', 'tx')").unwrap();
        assert!(db.execute(bad_sql).is_err(), "expected preflight error for: {bad_sql}");
        // Transaction must still be active: a second write + ROLLBACK must undo both.
        db.execute("INSERT INTO items VALUES (11, 'after', 'tx')").unwrap();
        db.execute("ROLLBACK").unwrap();
        assert_eq!(
            row_ids(&mut db, "SELECT id FROM items"),
            vec![1],
            "active tx was dropped to autocommit after: {bad_sql}"
        );
    }

    // Verify bound NULL into NOT NULL column also preserves the active tx,
    // and that COMMIT still succeeds after a preflight rejection.
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO items VALUES (2, 'kept', NULL)").unwrap();
    assert!(db
        .execute_with_params("UPDATE items SET name = ? WHERE id = 2", &[Value::Null])
        .is_err());
    assert!(matches!(
        db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)"),
        Err(OxidbError::AlreadyExists { .. })
    ));
    db.execute("COMMIT").unwrap();
    assert_eq!(row_ids(&mut db, "SELECT id FROM items"), vec![1, 2]);

    // Verify v2 decimal profile also preserves active transactions on all 5 preflight rejections.
    let mut v2 = Connection::open_decimal_transactional(dir.path().join("v2")).unwrap();
    v2.execute("CREATE TABLE d (id INTEGER PRIMARY KEY, amt DECIMAL(10, 2) NOT NULL)").unwrap();
    v2.execute("INSERT INTO d VALUES (1, 1.00)").unwrap();
    for bad_sql in [
        "SELECT missing FROM d",
        "INSERT INTO d (id) VALUES (2)",
        "INSERT INTO d VALUES (2, NULL)",
        "UPDATE d SET amt = NULL WHERE id = 1",
        "UPDATE d SET amt = 2.00, amt = 3.00 WHERE id = 1",
        "CREATE TABLE d (id INTEGER PRIMARY KEY, amt DECIMAL(10, 2) NOT NULL)",
    ] {
        v2.execute("BEGIN").unwrap();
        v2.execute("INSERT INTO d VALUES (9, 9.00)").unwrap();
        assert!(v2.execute(bad_sql).is_err(), "v2 preflight should fail: {bad_sql}");
        v2.execute("ROLLBACK").unwrap();
        assert_eq!(row_ids(&mut v2, "SELECT id FROM d"), vec![1]);
    }
}

#[test]
fn issue_138_missing_tables_return_table_not_found_across_v1_v2_v3() {
    let dir = tempfile::tempdir().unwrap();
    let mut conns = [
        Connection::open_transactional(dir.path().join("v1")).unwrap(),
        Connection::open_decimal_transactional(dir.path().join("v2")).unwrap(),
        Connection::open_indexed_decimal_transactional(dir.path().join("v3")).unwrap(),
    ];
    for (idx, db) in conns.iter_mut().enumerate() {
        db.execute("CREATE TABLE real (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
        db.execute("BEGIN").unwrap();
        db.execute("INSERT INTO real VALUES (1, 'staged')").unwrap();
        for sql in [
            "SELECT * FROM ghost",
            "INSERT INTO ghost VALUES (1, 'a')",
            "UPDATE ghost SET name = 'b' WHERE id = 1",
            "DELETE FROM ghost WHERE id = 1",
        ] {
            let err = db.execute(sql).expect_err(sql);
            assert!(
                matches!(err, OxidbError::TableNotFound(ref name) if name == "ghost"),
                "profile {idx} `{sql}` expected TableNotFound, got {err:?}"
            );
        }
        // Active transaction must remain intact after TableNotFound rejections.
        db.execute("ROLLBACK").unwrap();
        assert!(row_ids(db, "SELECT id FROM real").is_empty());
    }
}

#[test]
fn issue_138_update_validates_assignments_before_zero_match_short_circuit() {
    let dir = tempfile::tempdir().unwrap();
    let mut legacy = Connection::open(dir.path().join("legacy.db")).unwrap();
    legacy
        .execute("CREATE TABLE items (id INTEGER PRIMARY KEY, count INTEGER, name TEXT)")
        .unwrap();
    legacy.execute("INSERT INTO items VALUES (1, 10, 'alpha')").unwrap();

    for sql in [
        "UPDATE items SET absent = 'x' WHERE id = 999",
        "UPDATE items SET name = 'a', name = 'b' WHERE id = 999",
        "UPDATE items SET count = 'not_an_int' WHERE id = 999",
        "UPDATE items SET name = 42 WHERE id = 999",
    ] {
        assert!(legacy.execute(sql).is_err(), "legacy zero-match UPDATE must fail: {sql}");
    }
    assert_eq!(legacy.execute_update("UPDATE items SET name = 'ok' WHERE id = 999").unwrap(), 0);

    let mut tx = Connection::open_transactional(dir.path().join("v1")).unwrap();
    tx.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, count INTEGER, name TEXT)").unwrap();
    tx.execute("INSERT INTO items VALUES (1, 10, 'alpha')").unwrap();
    for sql in [
        "UPDATE items SET absent = 'x' WHERE id = 999",
        "UPDATE items SET name = 'a', name = 'b' WHERE id = 999",
        "UPDATE items SET count = 'not_an_int' WHERE id = 999",
    ] {
        assert!(tx.execute(sql).is_err(), "transactional zero-match UPDATE must fail: {sql}");
    }
    assert_eq!(tx.execute_update("UPDATE items SET name = 'ok' WHERE id = 999").unwrap(), 0);
}

#[test]
fn issue_143_select_star_comma_aggregates_aliases_and_stoplist() {
    // 1. SELECT *, col parses cleanly; trailing comma still fails; execution still rejects (#86).
    let Statement::Select(sel) = parse_sql("SELECT *, id, name FROM users").unwrap() else {
        panic!("expected SELECT");
    };
    assert_eq!(
        sel.columns,
        vec![
            SelectColumn::Asterisk,
            SelectColumn::ColumnName("id".into()),
            SelectColumn::ColumnName("name".into()),
        ]
    );
    assert!(parse_sql("SELECT *, FROM users").is_err());

    // 2. COUNT(*) AS total parses alias via Token::As.
    let Statement::Select(agg) = parse_sql("SELECT COUNT(*) AS total FROM users").unwrap() else {
        panic!("expected SELECT");
    };
    assert_eq!(
        agg.columns,
        vec![SelectColumn::AggregateFunction {
            function: AggregateFunction::Count,
            column: Box::new(SelectColumn::Asterisk),
            alias: Some("total".into()),
        }]
    );
    let Statement::Select(agg_col) =
        parse_sql("SELECT COUNT(count) AS c, SUM(sum) AS s FROM t").unwrap()
    else {
        panic!("expected SELECT");
    };
    assert_eq!(agg_col.columns.len(), 2);
    assert!(parse_sql("SELECT COUNT(*) AS FROM users").is_err());

    // 3. Stop-list prevents OFFSET/UNION/INTERSECT/EXCEPT from being parsed as table aliases.
    for bad in [
        "SELECT * FROM users OFFSET 5",
        "SELECT * FROM users OFFSET",
        "SELECT * FROM users UNION SELECT * FROM other",
        "SELECT * FROM users UNION",
        "SELECT * FROM users INTERSECT SELECT * FROM other",
        "SELECT * FROM users EXCEPT SELECT * FROM other",
        "SELECT * FROM users CROSS JOIN other OFFSET 5",
        "SELECT * FROM users JOIN other UNION SELECT * FROM more",
    ] {
        assert!(parse_sql(bad).is_err(), "should not parse keyword as alias: {bad}");
    }
    let Statement::Select(aliased) = parse_sql("SELECT * FROM users u").unwrap() else {
        panic!("expected SELECT");
    };
    assert_eq!(aliased.from_clause.alias.as_deref(), Some("u"));

    // 4. Reconciled per #147 (building on #87): adjacent <> tokenizes as a single inequality operator.
    let tokens = Tokenizer::new("a <> b").tokenize().unwrap();
    assert_eq!(tokens.len(), 4);
    assert_eq!(tokens[1], Token::Operator("<>".into()));

    // 5. Reconciled per #148: mixed wildcard and COUNT(*) execute; invalid qualifier still fails.
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open(dir.path().join("legacy.db")).unwrap();
    db.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO users VALUES (1, 'Ada')").unwrap();
    let mixed = db.query_all("SELECT *, name FROM users").unwrap();
    assert_eq!(mixed[0].values.len(), 3);
    assert_eq!(mixed[0].values[2], Value::Text("Ada".into()));
    let cnt = db.query_all("SELECT COUNT(*) AS total FROM users").unwrap();
    assert_eq!(cnt[0].values, vec![Value::Integer(1)]);
    assert!(matches!(db.query("SELECT wrong.* FROM users"), Err(OxidbError::InvalidInput { .. })));
}

#[test]
fn issue_143_aggregate_named_and_table_named_columns_execute_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let mut legacy = Connection::open(dir.path().join("legacy.db")).unwrap();
    legacy
        .execute(
            "CREATE TABLE stats (id INTEGER PRIMARY KEY, count INTEGER, sum INTEGER, avg INTEGER, min INTEGER, max INTEGER, table TEXT)",
        )
        .unwrap();
    legacy.execute("INSERT INTO stats VALUES (1, 2, 3, 4, 5, 6, 'patio')").unwrap();
    let QueryResult::Data(data) =
        legacy.query("SELECT count, sum, avg, min, max, table FROM stats WHERE id = 1").unwrap()
    else {
        panic!("expected data");
    };
    assert_eq!(data.columns, vec!["count", "sum", "avg", "min", "max", "table"]);
    assert_eq!(
        data.rows[0].values,
        vec![
            Value::Integer(2),
            Value::Integer(3),
            Value::Integer(4),
            Value::Integer(5),
            Value::Integer(6),
            Value::Text("patio".into()),
        ]
    );
    legacy.execute("UPDATE stats SET table = 'booth', count = 9 WHERE id = 1").unwrap();
    let row = legacy.query_first("SELECT table, count FROM stats WHERE id = 1").unwrap().unwrap();
    assert_eq!(row.values, vec![Value::Text("booth".into()), Value::Integer(9)]);
    assert!(parse_sql("SELECT table FROM stats ORDER BY table DESC").is_ok());

    let mut v2 = Connection::open_decimal_transactional(dir.path().join("v2")).unwrap();
    v2.execute("CREATE TABLE ledger (id INTEGER PRIMARY KEY, table DECIMAL(10, 2), count INTEGER)")
        .unwrap();
    v2.execute("INSERT INTO ledger VALUES (1, 2.50, 7), (2, 1.25, 8)").unwrap();
    let rows = v2.query_all("SELECT id, table, count FROM ledger ORDER BY table ASC").unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].values[0], Value::Integer(2));
    assert_eq!(rows[1].values[0], Value::Integer(1));
}

#[test]
fn issue_143_varchar_char_validation_and_pk_locator_collision_guards() {
    let dir = tempfile::tempdir().unwrap();
    let mut legacy = Connection::open(dir.path().join("legacy.db")).unwrap();
    legacy
        .execute("CREATE TABLE valid_text (id INTEGER PRIMARY KEY, a VARCHAR, b CHAR, c VARCHAR(32), d CHAR(8))")
        .unwrap();
    legacy.execute("INSERT INTO valid_text VALUES (1, 'a', 'b', 'c', 'd')").unwrap();

    for bad in [
        "CREATE TABLE bad1 (id INTEGER PRIMARY KEY, s VARCHAR())",
        "CREATE TABLE bad2 (id INTEGER PRIMARY KEY, s CHAR())",
        "CREATE TABLE bad3 (id INTEGER PRIMARY KEY, s VARCHAR(garbage))",
        "CREATE TABLE bad4 (id INTEGER PRIMARY KEY, s CHAR(garbage))",
        "CREATE TABLE bad5 (id INTEGER PRIMARY KEY, s VARCHAR(0))",
        "CREATE TABLE bad6 (id INTEGER PRIMARY KEY, s CHAR(0))",
        "CREATE TABLE bad7 (id INTEGER PRIMARY KEY, s VARCHAR(1.5))",
        "CREATE TABLE bad8 (id INTEGER PRIMARY KEY, s VARCHAR(10, 2))",
    ] {
        assert!(legacy.execute(bad).is_err(), "legacy should reject: {bad}");
    }

    // Ambiguous _pk_ boundary identifiers must be rejected up front rather than
    // creating tables whose rows collide or fail validate_primary_locator.
    for bad in [
        "CREATE TABLE items_pk (id INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE items (pk_id INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE items (item_pk INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE items (pk INTEGER PRIMARY KEY, name TEXT)",
    ] {
        assert!(legacy.execute(bad).is_err(), "ambiguous locator name must fail: {bad}");
    }
    // Valid underscore names and non-PK columns named pk/user_pk/pk_ref work end-to-end.
    legacy
        .execute(
            "CREATE TABLE pk_items (item_id INTEGER PRIMARY KEY, user_pk INTEGER, pk_ref TEXT, pk TEXT)",
        )
        .unwrap();
    legacy.execute("INSERT INTO pk_items VALUES (1, 7, 'ref', 'ok')").unwrap();
    legacy.execute("UPDATE pk_items SET pk = 'updated' WHERE item_id = 1").unwrap();
    drop(legacy);
    let mut legacy = Connection::open(dir.path().join("legacy.db")).unwrap();
    assert_eq!(
        legacy
            .query_first("SELECT user_pk, pk_ref, pk FROM pk_items WHERE item_id = 1")
            .unwrap()
            .unwrap()
            .values,
        vec![Value::Integer(7), Value::Text("ref".into()), Value::Text("updated".into())]
    );
    legacy.execute("DELETE FROM pk_items WHERE item_id = 1").unwrap();
    legacy.execute("DROP TABLE pk_items").unwrap();

    let mut v2 = Connection::open_decimal_transactional(dir.path().join("v2")).unwrap();
    assert!(v2.execute("CREATE TABLE bad (id INTEGER PRIMARY KEY, s VARCHAR(+5))").is_err());
    assert!(v2.execute("CREATE TABLE bad (id INTEGER PRIMARY KEY, s VARCHAR(-5))").is_err());
    assert!(v2.execute("CREATE TABLE bad (id INTEGER PRIMARY KEY, s VARCHAR())").is_err());
    assert!(v2.execute("CREATE TABLE bad (pk INTEGER PRIMARY KEY, s TEXT)").is_err());
    v2.execute("CREATE TABLE ok (id INTEGER PRIMARY KEY, pk TEXT)").unwrap();
    v2.execute("INSERT INTO ok VALUES (1, 'nonpk')").unwrap();
    assert_eq!(
        v2.query_first("SELECT pk FROM ok WHERE id = 1").unwrap().unwrap().values,
        vec![Value::Text("nonpk".into())]
    );
}

#[test]
fn issue_145_smallint_bigint_decimal_default_scale_and_leading_dot_literals() {
    // 1. Decimal::parse_literal leading-dot edge cases
    assert_eq!(Decimal::parse_literal(".5").unwrap(), Decimal::parse_literal("0.5").unwrap());
    assert_eq!(Decimal::parse_literal("-.5").unwrap(), Decimal::parse_literal("-0.5").unwrap());
    assert_eq!(Decimal::parse_literal("+.5").unwrap(), Decimal::parse_literal("0.5").unwrap());
    assert_eq!(Decimal::parse_literal("-.00").unwrap().to_string(), "0.00");
    assert_eq!(
        DecimalType::new(10, 2).unwrap().parse_rescaled_exact(".5").unwrap().to_string(),
        "0.50"
    );
    assert_eq!(
        DecimalType::new(10, 2).unwrap().parse_rescaled_exact("-.25").unwrap().to_string(),
        "-0.25"
    );
    for malformed in [".", "+.", "-.", "..5", ".5.", "1.", "-1.", ".5e2"] {
        assert_eq!(Decimal::parse_literal(malformed), Err(DecimalError::InvalidLiteral));
    }
    assert_eq!(
        Decimal::parse_literal(".000000000000000000000000000000000000001"),
        Err(DecimalError::InvalidScale)
    );

    // 2. SMALLINT / BIGINT across legacy, v1, v2, v3
    let dir = tempfile::tempdir().unwrap();
    let mut legacy = Connection::open(dir.path().join("legacy.db")).unwrap();
    legacy.execute("CREATE TABLE ints (id BIGINT PRIMARY KEY, small SMALLINT)").unwrap();
    legacy.execute("INSERT INTO ints VALUES (9007199254740993, 42)").unwrap();
    assert_eq!(
        legacy
            .query_first("SELECT id, small FROM ints WHERE id = 9007199254740993")
            .unwrap()
            .unwrap()
            .values,
        vec![Value::Integer(9_007_199_254_740_993), Value::Integer(42)]
    );

    let mut v1 = Connection::open_transactional(dir.path().join("v1")).unwrap();
    v1.execute("CREATE TABLE ints (id BIGINT PRIMARY KEY, small SMALLINT)").unwrap();
    v1.execute("INSERT INTO ints VALUES (1, 7)").unwrap();
    assert!(v1.execute("CREATE TABLE bad (id INTEGER PRIMARY KEY, n DECIMAL(10))").is_err());
    assert!(v1.execute("CREATE TABLE bad (id INTEGER PRIMARY KEY, n NUMERIC(10))").is_err());

    // 3. DECIMAL(p) / NUMERIC(p) default scale 0 + leading-dot literals in v2 & v3
    let v3_path = dir.path().join("v3");
    let mut v3 = Connection::open_indexed_decimal_transactional(&v3_path).unwrap();
    v3.execute(
        "CREATE TABLE finance (id BIGINT PRIMARY KEY, units DECIMAL(10) NOT NULL, code NUMERIC(18), rate DECIMAL(10, 4), flag SMALLINT)",
    )
    .unwrap();
    v3.execute("CREATE INDEX idxUnits ON finance (units)").unwrap();
    v3.execute("INSERT INTO finance VALUES (1, 100, 999999999999999999, .5, 1)").unwrap();
    v3.execute("INSERT INTO finance VALUES (2, 200.00, 50, -.25, 2)").unwrap();
    v3.execute("INSERT INTO finance VALUES (3, 300, 75, +.75, 3)").unwrap();
    // Fractional digit into scale-0 DECIMAL(10) must fail; overflow must fail.
    assert!(v3.execute("INSERT INTO finance VALUES (4, 1.5, 1, .5, 1)").is_err());
    assert!(v3.execute("INSERT INTO finance VALUES (4, 10000000000, 1, .5, 1)").is_err());
    // Invalid DECIMAL/NUMERIC precision/scale must fail.
    for bad in [
        "CREATE TABLE b1 (id INTEGER PRIMARY KEY, x DECIMAL(0))",
        "CREATE TABLE b2 (id INTEGER PRIMARY KEY, x DECIMAL(39))",
        "CREATE TABLE b3 (id INTEGER PRIMARY KEY, x NUMERIC())",
        "CREATE TABLE b4 (id INTEGER PRIMARY KEY, x DECIMAL(10,))",
        "CREATE TABLE b5 (id INTEGER PRIMARY KEY, x DECIMAL(+10))",
        "CREATE TABLE b6 (id INTEGER PRIMARY KEY, x DECIMAL(-10))",
        "CREATE TABLE b7 (id INTEGER PRIMARY KEY, x DECIMAL(10, +2))",
        "CREATE TABLE b8 (id INTEGER PRIMARY KEY, x DECIMAL(10, 11))",
    ] {
        assert!(v3.execute(bad).is_err(), "should reject: {bad}");
    }
    assert_eq!(row_ids(&mut v3, "SELECT id FROM finance WHERE rate > -.1"), vec![1, 3]);
    assert_eq!(row_ids(&mut v3, "SELECT id FROM finance WHERE rate = -.25"), vec![2]);
    assert_eq!(row_ids(&mut v3, "SELECT id FROM finance WHERE units = 200"), vec![2]);
    v3.execute("UPDATE finance SET rate = -.125 WHERE id = 1").unwrap();
    drop(v3);

    // Reopen v3 and verify persisted scale-0 Decimal and leading-dot values.
    let mut v3 = Connection::open_indexed_decimal_transactional(&v3_path).unwrap();
    let row = v3.query_first("SELECT units, rate FROM finance WHERE id = 1").unwrap().unwrap();
    assert_eq!(
        row.values,
        vec![
            Value::Decimal(Decimal::from_coefficient(100, 0).unwrap()),
            Value::Decimal(Decimal::from_coefficient(-1250, 4).unwrap()),
        ]
    );
}

#[test]
fn issue_145_create_table_if_not_exists_in_legacy_and_transactional_profiles() {
    let dir = tempfile::tempdir().unwrap();

    // Legacy profile
    let mut legacy = Connection::open(dir.path().join("legacy.db")).unwrap();
    legacy.execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)").unwrap();
    legacy.execute("INSERT INTO notes VALUES (1, 'hello')").unwrap();
    // Re-running with different columns must succeed as a no-op and preserve schema + rows.
    legacy
        .execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, other INTEGER)")
        .unwrap();
    assert_eq!(
        legacy.query_first("SELECT id, body FROM notes WHERE id = 1").unwrap().unwrap().values,
        vec![Value::Integer(1), Value::Text("hello".into())]
    );
    assert!(legacy.execute("CREATE TABLE IF EXISTS notes (id INTEGER PRIMARY KEY)").is_err());
    legacy.execute("CREATE TABLE if (id INTEGER PRIMARY KEY)").unwrap();
    legacy.execute("CREATE TABLE IF NOT EXISTS if (id INTEGER PRIMARY KEY)").unwrap();

    // Transactional v1 profile (idle autocommit + active explicit tx)
    let v1_path = dir.path().join("v1");
    let mut v1 = Connection::open_transactional(&v1_path).unwrap();
    v1.execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)").unwrap();
    v1.execute("INSERT INTO notes VALUES (1, 'first')").unwrap();
    let wal = v1_path.join("rows.db.wal");
    let wal_before = std::fs::read(&wal).unwrap();
    v1.execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)").unwrap();
    assert_eq!(std::fs::read(&wal).unwrap(), wal_before, "no-op IF NOT EXISTS must not grow WAL");

    // Inside explicit transaction: existing table no-op and newly created table no-op + rollback.
    v1.execute("BEGIN").unwrap();
    v1.execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)").unwrap();
    v1.execute("INSERT INTO notes VALUES (2, 'second')").unwrap();
    v1.execute("COMMIT").unwrap();
    assert_eq!(row_ids(&mut v1, "SELECT id FROM notes"), vec![1, 2]);

    v1.execute("BEGIN").unwrap();
    v1.execute("CREATE TABLE IF NOT EXISTS temp (id INTEGER PRIMARY KEY)").unwrap();
    v1.execute("CREATE TABLE IF NOT EXISTS temp (id INTEGER PRIMARY KEY)").unwrap();
    v1.execute("INSERT INTO temp VALUES (1)").unwrap();
    v1.execute("ROLLBACK").unwrap();
    assert!(matches!(v1.query("SELECT * FROM temp"), Err(OxidbError::TableNotFound(_))));

    // Transactional v2 profile
    let mut v2 = Connection::open_decimal_transactional(dir.path().join("v2")).unwrap();
    v2.execute("CREATE TABLE IF NOT EXISTS ledger (id INTEGER PRIMARY KEY, amt DECIMAL(10))")
        .unwrap();
    v2.execute("INSERT INTO ledger VALUES (1, 50)").unwrap();
    v2.execute("CREATE TABLE IF NOT EXISTS ledger (id INTEGER PRIMARY KEY, amt DECIMAL(10))")
        .unwrap();
    assert_eq!(row_ids(&mut v2, "SELECT id FROM ledger"), vec![1]);

    // Legacy explicit tx still rejects DDL cleanly without breaking active tx.
    legacy.execute("BEGIN").unwrap();
    legacy.execute("INSERT INTO notes VALUES (2, 'staged')").unwrap();
    assert!(matches!(
        legacy.execute("CREATE TABLE IF NOT EXISTS extra (id INTEGER PRIMARY KEY)"),
        Err(OxidbError::NotImplemented { .. })
    ));
    legacy.execute("ROLLBACK").unwrap();
    assert_eq!(row_ids(&mut legacy, "SELECT id FROM notes"), vec![1]);
}
