use kleio::{Connection, OxidbError, Value};
#[test]
fn unsupported_unbound_sql_select_shapes_must_not_silently_execute_different_query() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open(dir.path().join("records.db")).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT,age INTEGER)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'zeta',30),(2,'alpha',NULL),(3,'zeta',25)").unwrap();
    db.execute("CREATE TABLE other (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO other VALUES (1,'one'),(2,'two')").unwrap();
    let logical = dir.path().join("oxidb.wal");
    let physical = dir.path().join("records.db.wal");
    let logical_before = std::fs::read(&logical).unwrap();
    let physical_before = std::fs::read(&physical).unwrap();
    let mut silently_accepted = Vec::new();
    for sql in [
        "SELECT COUNT(*) FROM records",
        "SELECT AVG(age) FROM records",
        "SELECT name FROM records GROUP BY name",
        "SELECT name FROM records GROUP BY name HAVING name = 'zeta'",
        "SELECT name FROM records ORDER BY name ASC",
        "SELECT name FROM records ORDER BY name DESC",
        "SELECT id FROM records LIMIT 1",
        "SELECT * FROM records CROSS JOIN other",
        "SELECT *, name FROM records",
        "SELECT wrong.* FROM records",
        "SELECT name FROM records WHERE age BETWEEN 25 AND 30",
    ] {
        match db.query_all(sql) {
            Ok(rows) => {
                println!("UNEXPECTED SUCCESS {sql}: {:?}", rows);
                silently_accepted.push(sql);
            }
            Err(error) => {
                println!("rejected {sql}: {error}");
                let syntax_rejection = sql.contains("BETWEEN") || sql.contains("*, name");
                assert!(
                    matches!(error, OxidbError::NotImplemented { .. })
                        || (syntax_rejection && matches!(error, OxidbError::SqlParsing(_))),
                    "unexpected failure: {error}"
                );
                assert!(db.execute(sql).is_err());
            }
        }
    }
    assert!(
        silently_accepted.is_empty(),
        "unsupported queries executed with discarded clauses: {silently_accepted:?}"
    );
    assert_eq!(std::fs::read(&logical).unwrap(), logical_before);
    assert_eq!(std::fs::read(&physical).unwrap(), physical_before);
    let supported = db.query_all("SELECT name FROM records WHERE id=3").unwrap();
    assert_eq!(supported[0].values, vec![Value::Text("zeta".into())]);
    let mut actual = db
        .query_all("SELECT id,name,age FROM records")
        .unwrap()
        .into_iter()
        .map(|row| row.values)
        .collect::<Vec<_>>();
    actual.sort_by_key(|row| match row[0] {
        Value::Integer(id) => id,
        _ => 0,
    });
    assert_eq!(
        actual,
        vec![
            vec![Value::Integer(1), Value::Text("zeta".into()), Value::Integer(30)],
            vec![Value::Integer(2), Value::Text("alpha".into()), Value::Null],
            vec![Value::Integer(3), Value::Text("zeta".into()), Value::Integer(25)]
        ]
    );
}

#[test]
fn direct_select_command_with_order_or_limit_is_rejected_before_transactions() {
    use kleio::core::query::commands::{
        Command, SelectColumnSpec, SqlOrderByExpr, SqlOrderDirection,
    };
    use kleio::core::query::executor::processors::CommandProcessor;
    use kleio::core::query::executor::{ExecutionResult, QueryExecutor};
    use kleio::core::query::parser::parse_query;
    use kleio::core::storage::engine::InMemoryKvStore;
    use kleio::core::wal::{
        log_manager::LogManager,
        writer::{WalWriter, WalWriterConfig},
    };
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let wal_path = dir.path().join("logical.wal");
    let log = Arc::new(LogManager::new());
    let mut exec = QueryExecutor::new(
        InMemoryKvStore::new(),
        dir.path().join("indexes"),
        WalWriter::new(wal_path.clone(), WalWriterConfig::default()),
        log,
    )
    .unwrap();
    for sql in [
        "CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT)",
        "INSERT INTO records VALUES (1,'first'),(2,'second')",
    ] {
        exec.execute_command(parse_query(sql).unwrap()).unwrap();
    }
    let before = std::fs::read(&wal_path).unwrap();
    let order = Some(vec![SqlOrderByExpr {
        expression: "name".into(),
        direction: Some(SqlOrderDirection::Desc),
    }]);
    for (order_by, limit) in [(order, None), (None, Some(1))] {
        let command = Command::Select {
            columns: SelectColumnSpec::Specific(vec!["name".into()]),
            source: "records".into(),
            condition: None,
            order_by,
            limit,
        };
        assert!(matches!(
            exec.execute_command(command.clone()),
            Err(OxidbError::NotImplemented { .. })
        ));
        assert!(matches!(command.process(&mut exec), Err(OxidbError::NotImplemented { .. })));
    }
    assert_eq!(std::fs::read(&wal_path).unwrap(), before);
    assert_eq!(
        exec.execute_command(parse_query("SELECT name FROM records WHERE id=1").unwrap()).unwrap(),
        ExecutionResult::Query {
            columns: vec!["name".into()],
            rows: vec![
                vec![kleio::core::types::DataType::String("first".into())].into_boxed_slice()
            ],
        }
    );
}

#[test]
fn empty_public_select_ast_is_not_reinterpreted_as_wildcard() {
    use kleio::core::query::commands::{Command, SelectColumnSpec};
    use kleio::core::query::sql::ast::{SelectColumn, SelectStatement, Statement, TableReference};
    use kleio::core::query::sql::translator::translate_ast_to_command;
    let ast = SelectStatement {
        columns: Vec::new(),
        from_clause: TableReference { name: "records".into(), alias: None },
        joins: Vec::new(),
        condition: None,
        group_by: None,
        having: None,
        order_by: None,
        limit: None,
    };
    assert!(matches!(
        translate_ast_to_command(Statement::Select(ast.clone())),
        Err(OxidbError::NotImplemented { .. })
    ));
    let wildcard = SelectStatement { columns: vec![SelectColumn::Asterisk], ..ast };
    assert!(matches!(
        translate_ast_to_command(Statement::Select(wildcard)),
        Ok(Command::Select { columns: SelectColumnSpec::All, .. })
    ));
}
