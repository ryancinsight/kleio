use kleio::{Connection, QueryResult, Value};

#[test]
fn typed_projection_order_and_metadata() {
    let scratch = tempfile::tempdir().expect("temp dir");
    let mut connection = Connection::open(scratch.path().join("projection.db")).expect("open");
    connection
        .execute("CREATE TABLE sample (id INTEGER PRIMARY KEY, name TEXT, note TEXT)")
        .expect("create");
    connection.execute("INSERT INTO sample VALUES (7, 'seven', NULL)").expect("insert");
    for (sql, columns) in [
        ("SELECT * FROM sample", ["id", "name", "note"]),
        ("SELECT id, name, note FROM sample WHERE id = 7", ["id", "name", "note"]),
        ("SELECT id, name, note FROM sample WHERE name = 'seven'", ["id", "name", "note"]),
    ] {
        let QueryResult::Data(data) = connection.query(sql).expect(sql) else {
            panic!("expected data");
        };
        assert_eq!(data.columns, columns);
        assert_eq!(data.rows.len(), 1);
        assert!(matches!(data.rows[0].values.as_slice(),
            [Value::Integer(7), Value::Text(name), Value::Null] if name == "seven"));
    }
    let QueryResult::Data(data) =
        connection.query("SELECT name, id, name FROM sample").expect("reorder")
    else {
        panic!("expected data");
    };
    assert_eq!(data.columns, ["name", "id", "name"]);
    assert!(matches!(data.rows[0].values.as_slice(),
        [Value::Text(first), Value::Integer(7), Value::Text(last)] if first == "seven" && last == "seven"));
    let QueryResult::Data(empty) =
        connection.query("SELECT name, id FROM sample WHERE id = 999").expect("empty")
    else {
        panic!("expected data");
    };
    assert_eq!(empty.columns, ["name", "id"]);
    assert!(empty.rows.is_empty());
}

#[test]
fn index_mutation_locator_keeps_raw_key_and_row() {
    use kleio::core::common::serialization::serialize_data_type;
    use kleio::core::common::types::TransactionId;
    use kleio::core::execution::{operators::IndexScanOperator, ExecutionOperator};
    use kleio::core::indexing::manager::IndexManager;
    use kleio::core::storage::engine::{implementations::InMemoryKvStore, traits::KeyValueStore};
    use kleio::core::transaction::Transaction;
    use kleio::core::types::DataType;
    use std::sync::{Arc, RwLock};

    let scratch = tempfile::tempdir().expect("temp dir");
    let key = b"sample_pk_id_7".to_vec();
    let row = DataType::Integer(7);
    let value = serialize_data_type(&row).expect("serialize");
    let mut store = InMemoryKvStore::new();
    store.put(key.clone(), value.clone(), &Transaction::new(TransactionId(0)), 0).expect("store");
    let mut manager = IndexManager::new(scratch.path().to_owned()).expect("indexes");
    manager.create_index("id".to_owned(), "hash").expect("create index");
    manager.insert_into_index("id", &value, &key).expect("index row");
    let mut scan = IndexScanOperator::new(
        Arc::new(RwLock::new(store)),
        Arc::new(RwLock::new(manager)),
        "id".to_owned(),
        value,
        0,
        Arc::default(),
    );
    let rows = scan.execute().expect("scan").collect::<Result<Vec<_>, _>>().expect("row");
    assert_eq!(rows, vec![vec![DataType::RawBytes(key), row]]);
}

#[test]
fn empty_indexed_query_does_not_hide_binding_errors() {
    use kleio::OxidbError;

    let scratch = tempfile::tempdir().expect("temp dir");
    let mut connection = Connection::open(scratch.path().join("binding.db")).expect("open");
    connection.execute("CREATE TABLE sample (id INTEGER PRIMARY KEY)").expect("create");

    let err = connection
        .query("SELECT absent FROM sample WHERE id = 999")
        .expect_err("binding must fail before reading an empty index");
    assert!(matches!(err, OxidbError::SqlParsing(message) if message.contains("absent")));
    let err = connection
        .query("SELECT id FROM missing WHERE id = 999")
        .expect_err("missing table must not yield an empty result");
    assert!(matches!(err, OxidbError::TableNotFound(table) if table == "missing"));
}

#[test]
fn primary_key_and_nonindexed_filters_choose_distinct_scan_plans() {
    use kleio::core::indexing::manager::IndexManager;
    use kleio::core::optimizer::Expression;
    use kleio::core::optimizer::{Optimizer, QueryPlanNode};
    use kleio::core::types::DataType;
    use std::sync::{Arc, RwLock};

    let scratch = tempfile::tempdir().expect("temp dir");
    let mut indexes = IndexManager::new(scratch.path().to_owned()).expect("indexes");
    indexes.create_index("idx_sample_id".to_owned(), "hash").expect("primary key index");
    let indexes = Arc::new(RwLock::new(indexes));
    let optimizer = Optimizer::new();
    let plan = |column: &str, value| QueryPlanNode::Project {
        input: Box::new(QueryPlanNode::Filter {
            input: Box::new(QueryPlanNode::TableScan {
                table_name: "sample".to_owned(),
                alias: None,
            }),
            predicate: Expression::CompareOp {
                left: Box::new(Expression::Column(column.to_owned())),
                op: "=".to_owned(),
                right: Box::new(Expression::Literal(value)),
            },
        }),
        columns: vec!["name".to_owned(), "id".to_owned()],
    };

    let indexed = optimizer
        .optimize_with_indexes(plan("id", DataType::Integer(7)), &indexes)
        .expect("indexed plan");
    let QueryPlanNode::Project { input, .. } = indexed else {
        panic!("expected projection");
    };
    assert!(matches!(*input, QueryPlanNode::IndexScan { index_name, table_name, .. }
        if index_name == "idx_sample_id" && table_name == "sample"));

    let scanned = optimizer
        .optimize_with_indexes(plan("name", DataType::String("seven".to_owned())), &indexes)
        .expect("nonindexed plan");
    let QueryPlanNode::Project { input, .. } = scanned else {
        panic!("expected projection");
    };
    let QueryPlanNode::Filter { input, .. } = *input else {
        panic!("expected filter");
    };
    assert!(
        matches!(*input, QueryPlanNode::TableScan { table_name, .. } if table_name == "sample")
    );
}
