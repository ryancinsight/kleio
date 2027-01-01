//! Integration tests for issues #91, #128, #133, and monomorphized vector/RAG paths.

use kleio::core::common::types::ColumnType;
use kleio::core::graph::InMemoryGraphStore;
use kleio::core::query::commands::{
    Command, ConditionValue, SelectColumnSpec, SqlAssignment, SqlConditionTree, SqlSimpleCondition,
};
use kleio::core::query::executor::processors::CommandProcessor;
use kleio::core::query::executor::QueryExecutor;
use kleio::core::rag::document::Document;
use kleio::core::rag::embedder::SemanticEmbedder;
use kleio::core::rag::graphrag::{
    GraphRAGConfig, GraphRAGContext, GraphRAGEngine, GraphRAGEngineBuilder, GraphRAGEngineImpl,
};
use kleio::core::rag::hybrid::HybridRAGEngineBuilder;
use kleio::core::rag::retriever::{InMemoryRetriever, Retriever, SimilarityMetric};
use kleio::core::storage::engine::implementations::file_storage::SimpleFileKvStore;
use kleio::core::types::schema::ColumnDef;
use kleio::core::types::{DataType, VectorData};
use kleio::core::vector::storage::{InMemoryVectorStore, VectorEntry, VectorStore};
use kleio::core::vector::transaction::VectorTransactionManager;
use kleio::core::wal::{LogManager, WalWriter, WalWriterConfig};
use kleio::{Connection, QueryResult, Value};
use std::sync::{Arc, Mutex};

fn data_rows(res: QueryResult) -> Vec<Vec<Value>> {
    match res {
        QueryResult::Data(data) => data.rows.into_iter().map(|r| r.values).collect(),
        other => panic!("expected Data, got {other:?}"),
    }
}

// ============================================================================
// Issue #133: SQL text negative numbers and doubled quotes
// ============================================================================

#[test]
fn issue_133_negative_numbers_and_doubled_quotes_legacy_and_transactional() {
    let dir = tempfile::tempdir().unwrap();
    let cases: Vec<(&str, Connection)> = vec![
        ("legacy", Connection::open_in_memory().unwrap()),
        ("transactional_v1", Connection::open_transactional(dir.path().join("v1")).unwrap()),
        ("sql_v4", Connection::open_sql_transactional(dir.path().join("v4")).unwrap()),
    ];

    for (label, mut db) in cases {
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, s TEXT)").unwrap();

        // VALUES with negative numbers and doubled quotes
        db.execute("INSERT INTO t VALUES (-1, -1, 'it''s')").unwrap();
        db.execute("INSERT INTO t VALUES (-9223372036854775808, -9223372036854775808, 'a''b''c')")
            .unwrap();
        db.execute("INSERT INTO t VALUES (3, 0, '''')").unwrap();

        // Compare against bound-parameter equivalents
        db.execute_with_params(
            "INSERT INTO t VALUES (?, ?, ?)",
            &[Value::Integer(4), Value::Integer(-1), Value::Text("it's".into())],
        )
        .unwrap();

        // Primary-key WHERE works in all profiles (including v1).
        let pk_neg = data_rows(db.query("SELECT id, n, s FROM t WHERE id = -1").unwrap());
        assert_eq!(
            pk_neg,
            vec![vec![Value::Integer(-1), Value::Integer(-1), Value::Text("it's".into())]],
            "{label}: negative PK literal must match"
        );

        let min_row =
            data_rows(db.query("SELECT id, n, s FROM t WHERE id = -9223372036854775808").unwrap());
        assert_eq!(
            min_row,
            vec![vec![
                Value::Integer(i64::MIN),
                Value::Integer(i64::MIN),
                Value::Text("a'b'c".into()),
            ]],
            "{label}: i64::MIN literal must round-trip cleanly"
        );

        let single_quote_row = data_rows(db.query("SELECT id, s FROM t WHERE id = 3").unwrap());
        assert_eq!(
            single_quote_row,
            vec![vec![Value::Integer(3), Value::Text("'".into())]],
            "{label}: doubled quote alone must yield single quote"
        );

        // UPDATE SET and WHERE with negative numbers and doubled quotes
        db.execute("UPDATE t SET n = -42, s = 'can''t' WHERE id = -1").unwrap();
        let updated = data_rows(db.query("SELECT n, s FROM t WHERE id = -1").unwrap());
        assert_eq!(
            updated,
            vec![vec![Value::Integer(-42), Value::Text("can't".into())]],
            "{label}: UPDATE SET/WHERE with negative number and doubled quote"
        );

        // Non-PK WHERE predicates (supported by legacy and v4 profiles)
        if label != "transactional_v1" {
            let matched_n = data_rows(db.query("SELECT id, n, s FROM t WHERE n = -1").unwrap());
            assert_eq!(
                matched_n,
                vec![vec![Value::Integer(4), Value::Integer(-1), Value::Text("it's".into())]],
                "{label}: non-PK negative integer WHERE must match bound row"
            );
            let matched_s = data_rows(db.query("SELECT id, s FROM t WHERE s = 'can''t'").unwrap());
            assert_eq!(
                matched_s,
                vec![vec![Value::Integer(-1), Value::Text("can't".into())]],
                "{label}: non-PK doubled-quote WHERE must match updated row"
            );
        }

        // Unterminated strings remain errors
        assert!(db.execute("INSERT INTO t VALUES (99, 1, 'unterminated)").is_err(), "{label}");
        assert!(db.execute("INSERT INTO t VALUES (99, 1, 'unterminated'')").is_err(), "{label}");
    }
}

#[test]
fn issue_133_below_i64_min_is_rejected_not_wrapped() {
    let mut legacy = Connection::open_in_memory().unwrap();
    legacy.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)").unwrap();
    assert!(legacy.execute("INSERT INTO t VALUES (1, -9223372036854775809)").is_err());

    let dir = tempfile::tempdir().unwrap();
    let mut tx = Connection::open_transactional(dir.path().join("v1")).unwrap();
    tx.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)").unwrap();
    assert!(tx.execute("INSERT INTO t VALUES (1, -9223372036854775809)").is_err());
}

#[test]
fn issue_133_i64_min_postfix_casts_leading_zeros_and_signed_floats() {
    let dir = tempfile::tempdir().unwrap();
    let mut v4 = Connection::open_sql_transactional(dir.path().join("v4_expr")).unwrap();

    // Postfix cast (`::`) binds tighter than unary `-` in SQL:
    // `-9223372036854775808::DECIMAL` must NOT fail with a parse error.
    let cast_dec = data_rows(v4.query("SELECT -9223372036854775808::DECIMAL").unwrap());
    assert_eq!(
        cast_dec,
        vec![vec![Value::Decimal(
            kleio::core::common::types::Decimal::parse_literal("-9223372036854775808").unwrap()
        )]]
    );
    let cast_float = data_rows(v4.query("SELECT -9223372036854775808::FLOAT").unwrap());
    assert_eq!(cast_float, vec![vec![Value::Float(-9_223_372_036_854_775_808.0)]]);
    let paren_cast_text = data_rows(v4.query("SELECT (-9223372036854775808)::TEXT").unwrap());
    assert_eq!(paren_cast_text, vec![vec![Value::Text("-9223372036854775808".into())]]);
    let leading_zero = data_rows(v4.query("SELECT -09223372036854775808").unwrap());
    assert_eq!(leading_zero, vec![vec![Value::Integer(i64::MIN)]]);

    // Unary `+`, `+.5`, `-.5`, and `-0.0` in legacy and v4 SQL.
    let mut legacy = Connection::open_in_memory().unwrap();
    legacy.execute("CREATE TABLE nums (id INTEGER PRIMARY KEY, f FLOAT)").unwrap();
    legacy.execute("INSERT INTO nums VALUES (+1, +.5)").unwrap();
    legacy.execute("INSERT INTO nums VALUES (-2, -.5)").unwrap();
    legacy.execute("INSERT INTO nums VALUES (3, -0.0)").unwrap();
    assert_eq!(
        data_rows(legacy.query("SELECT f FROM nums WHERE id = +1").unwrap()),
        vec![vec![Value::Float(0.5)]]
    );
    assert_eq!(
        data_rows(legacy.query("SELECT id FROM nums WHERE f = -.5").unwrap()),
        vec![vec![Value::Integer(-2)]]
    );
    assert_eq!(
        data_rows(v4.query("SELECT -.5, +.5, .5e2").unwrap()),
        vec![vec![
            Value::Decimal(kleio::core::common::types::Decimal::parse_literal("-0.5").unwrap()),
            Value::Decimal(kleio::core::common::types::Decimal::parse_literal("0.5").unwrap()),
            Value::Float(50.0),
        ]]
    );
}

// ============================================================================
// Issue #128: FLOAT NaN/Infinity storage round-trip & integer/float comparisons
// ============================================================================

#[test]
fn issue_128_float_nan_infinity_round_trip_and_comparisons() {
    let dir = tempfile::tempdir().unwrap();
    let legacy_path = dir.path().join("float_legacy.db");
    {
        let mut db = Connection::open(&legacy_path).unwrap();
        db.execute("CREATE TABLE floats (id INTEGER PRIMARY KEY, x FLOAT)").unwrap();
        let seed: &[(i64, f64)] = &[
            (1, f64::NEG_INFINITY),
            (2, -0.0),
            (3, 0.0),
            (4, 1.5),
            (5, 2.0),
            (6, 9_007_199_254_740_992.0), // 2^53
            (7, f64::INFINITY),
            (8, f64::NAN),
        ];
        for &(id, x) in seed {
            db.execute_with_params(
                "INSERT INTO floats VALUES (?, ?)",
                &[Value::Integer(id), Value::Float(x)],
            )
            .unwrap();
        }
    }

    // Reopen from disk to prove on-disk JSON round-trip of NaN and +/-Infinity.
    let mut db = Connection::open(&legacy_path).unwrap();
    let all = data_rows(db.query("SELECT id, x FROM floats").unwrap());
    assert_eq!(all.len(), 8);
    let nan_row = all.iter().find(|r| r[0] == Value::Integer(8)).unwrap();
    assert!(matches!(nan_row[1], Value::Float(v) if v.is_nan()));
    let pos_inf = all.iter().find(|r| r[0] == Value::Integer(7)).unwrap();
    assert_eq!(pos_inf[1], Value::Float(f64::INFINITY));
    let neg_inf = all.iter().find(|r| r[0] == Value::Integer(1)).unwrap();
    assert_eq!(neg_inf[1], Value::Float(f64::NEG_INFINITY));

    let query_ids = |db: &mut Connection, sql: &str| -> Vec<i64> {
        let mut ids: Vec<i64> = data_rows(db.query(sql).unwrap())
            .into_iter()
            .map(|r| match r[0] {
                Value::Integer(id) => id,
                _ => panic!("expected integer id"),
            })
            .collect();
        ids.sort_unstable();
        ids
    };

    // Whole-number comparisons over INTEGER and FLOAT literals (including both zeros)
    assert_eq!(query_ids(&mut db, "SELECT id FROM floats WHERE x = 0"), vec![2, 3]);
    assert_eq!(query_ids(&mut db, "SELECT id FROM floats WHERE x = 0.0"), vec![2, 3]);
    assert_eq!(query_ids(&mut db, "SELECT id FROM floats WHERE x = -0.0"), vec![2, 3]);
    assert_eq!(query_ids(&mut db, "SELECT id FROM floats WHERE x = 2"), vec![5]);
    assert_eq!(query_ids(&mut db, "SELECT id FROM floats WHERE x = 2.0"), vec![5]);
    assert_eq!(query_ids(&mut db, "SELECT id FROM floats WHERE x = 1.5"), vec![4]);
    assert_eq!(query_ids(&mut db, "SELECT id FROM floats WHERE x < 2"), vec![1, 2, 3, 4]);
    assert_eq!(query_ids(&mut db, "SELECT id FROM floats WHERE x <= 2"), vec![1, 2, 3, 4, 5]);
    assert_eq!(query_ids(&mut db, "SELECT id FROM floats WHERE x > 2"), vec![6, 7, 8]);
    assert_eq!(query_ids(&mut db, "SELECT id FROM floats WHERE x >= 2"), vec![5, 6, 7, 8]);
    assert_eq!(query_ids(&mut db, "SELECT id FROM floats WHERE x != 2"), vec![1, 2, 3, 4, 6, 7, 8]);

    // Precision above 2^53: 2^53 + 1 must NOT equal Float(2^53), and Float(2^53) < 2^53 + 1.
    let two_pow_53_plus_1: i64 = (1i64 << 53) + 1;
    let eq_above = data_rows(
        db.execute_with_params(
            "SELECT id FROM floats WHERE x = ?",
            &[Value::Integer(two_pow_53_plus_1)],
        )
        .unwrap(),
    );
    assert!(eq_above.is_empty(), "2^53 + 1 must not equal Float(2^53)");

    let lt_above: Vec<i64> = {
        let mut v: Vec<i64> = data_rows(
            db.execute_with_params(
                "SELECT id FROM floats WHERE x < ?",
                &[Value::Integer(two_pow_53_plus_1)],
            )
            .unwrap(),
        )
        .into_iter()
        .map(|r| match r[0] {
            Value::Integer(id) => id,
            _ => panic!("expected id"),
        })
        .collect();
        v.sort_unstable();
        v
    };
    assert_eq!(lt_above, vec![1, 2, 3, 4, 5, 6]);
}

#[test]
fn issue_128_v4_sql_float_comparisons_with_decimal_and_integer_literals() {
    let dir = tempfile::tempdir().unwrap();
    let v4_path = dir.path().join("float_v4");
    {
        let mut db = Connection::open_sql_transactional(&v4_path).unwrap();
        db.execute("CREATE TABLE floats (id INTEGER PRIMARY KEY, x FLOAT)").unwrap();
        for (id, x) in [
            (1, f64::NEG_INFINITY),
            (2, -0.0),
            (3, 0.0),
            (4, 1.5),
            (5, 2.0),
            (6, 9_007_199_254_740_992.0),
            (7, f64::INFINITY),
            (8, f64::NAN),
        ] {
            db.execute_with_params(
                "INSERT INTO floats VALUES (?, ?)",
                &[Value::Integer(id), Value::Float(x)],
            )
            .unwrap();
        }
    }

    // Reopen v4 from disk to verify NaN and +/-Infinity survive persistence.
    let mut db = Connection::open_sql_transactional(&v4_path).unwrap();
    assert_eq!(
        data_rows(db.query("SELECT id FROM floats WHERE x = 0.0 ORDER BY id").unwrap()),
        vec![vec![Value::Integer(2)], vec![Value::Integer(3)]]
    );
    assert_eq!(
        data_rows(db.query("SELECT id FROM floats WHERE x = 2 ORDER BY id").unwrap()),
        vec![vec![Value::Integer(5)]]
    );
    assert_eq!(
        data_rows(db.query("SELECT id FROM floats WHERE x = 1.5 ORDER BY id").unwrap()),
        vec![vec![Value::Integer(4)]]
    );
    // 2^53 + 1 written as a decimal literal must stay strictly greater than Float(2^53).
    assert_eq!(
        data_rows(
            db.query("SELECT id FROM floats WHERE x = 9007199254740993.0 ORDER BY id").unwrap()
        ),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        data_rows(
            db.query("SELECT id FROM floats WHERE x < 9007199254740993.0 ORDER BY id").unwrap()
        )
        .len(),
        6
    );
    // Parameterized comparisons against NaN and +/-Infinity in v4 SQL
    assert_eq!(
        data_rows(
            db.execute_with_params(
                "SELECT id FROM floats WHERE x = ? ORDER BY id",
                &[Value::Float(f64::NAN)],
            )
            .unwrap(),
        ),
        vec![vec![Value::Integer(8)]]
    );
    assert_eq!(
        data_rows(
            db.execute_with_params(
                "SELECT id FROM floats WHERE x > ? ORDER BY id",
                &[Value::Float(f64::INFINITY)],
            )
            .unwrap(),
        ),
        vec![vec![Value::Integer(8)]]
    );
    assert_eq!(
        data_rows(
            db.execute_with_params(
                "SELECT id FROM floats WHERE x = ? ORDER BY id",
                &[Value::Float(f64::NEG_INFINITY)],
            )
            .unwrap(),
        ),
        vec![vec![Value::Integer(1)]]
    );
}

// ============================================================================
// Issue #91: Reject malformed direct SQL predicate commands before tx / WAL
// ============================================================================

#[test]
fn issue_91_malformed_direct_predicates_rejected_before_tx_and_wal() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("pred91.db");
    let logical_wal_path = dir.path().join("pred91_logical.wal");

    let store = SimpleFileKvStore::new(&db_path).unwrap();
    let wal_writer = WalWriter::new(logical_wal_path.clone(), WalWriterConfig::default());
    let log_manager = Arc::new(LogManager::new());
    let mut executor =
        QueryExecutor::new(store, dir.path().to_path_buf(), wal_writer, log_manager).unwrap();

    executor
        .execute_command(Command::CreateTable {
            table_name: "items".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    data_type: ColumnType::Integer,
                    is_primary_key: true,
                    is_unique: true,
                    is_nullable: false,
                    is_auto_increment: false,
                    default_expr: None,
                    check_expr: None,
                    sequence: None,
                },
                ColumnDef {
                    name: "val".into(),
                    data_type: ColumnType::Integer,
                    is_primary_key: false,
                    is_unique: false,
                    is_nullable: true,
                    is_auto_increment: false,
                    default_expr: None,
                    check_expr: None,
                    sequence: None,
                },
            ],
            if_not_exists: false,
        })
        .unwrap();

    let malformed_conditions = vec![
        SqlConditionTree::Comparison(SqlSimpleCondition {
            column: "val".into(),
            operator: "IS NULL".into(),
            value: ConditionValue::Literal(DataType::Integer(7)),
        }),
        SqlConditionTree::Comparison(SqlSimpleCondition {
            column: "val".into(),
            operator: "IS NOT NULL".into(),
            value: ConditionValue::Column("id".into()),
        }),
        SqlConditionTree::Comparison(SqlSimpleCondition {
            column: "val".into(),
            operator: "BOGUS_OP".into(),
            value: ConditionValue::Literal(DataType::Integer(1)),
        }),
        SqlConditionTree::And(
            Box::new(SqlConditionTree::Comparison(SqlSimpleCondition {
                column: "id".into(),
                operator: "=".into(),
                value: ConditionValue::Literal(DataType::Integer(1)),
            })),
            Box::new(SqlConditionTree::Not(Box::new(SqlConditionTree::Comparison(
                SqlSimpleCondition {
                    column: "val".into(),
                    operator: "IS NULL".into(),
                    value: ConditionValue::Literal(DataType::String("nope".into())),
                },
            )))),
        ),
        SqlConditionTree::InList {
            column: "val".into(),
            values: vec![ConditionValue::Literal(DataType::Map(kleio::core::types::JsonSafeMap(
                std::collections::HashMap::new(),
            )))],
            negated: false,
        },
        SqlConditionTree::Between {
            column: "val".into(),
            low: ConditionValue::Literal(DataType::Integer(1)),
            high: ConditionValue::Literal(DataType::Map(kleio::core::types::JsonSafeMap(
                std::collections::HashMap::new(),
            ))),
            negated: false,
        },
    ];

    let physical_wal_path = db_path.with_extension("db.wal");
    let wal_lens = || {
        (
            std::fs::metadata(&logical_wal_path).map(|m| m.len()).unwrap_or(0),
            std::fs::metadata(&physical_wal_path).map(|m| m.len()).unwrap_or(0),
        )
    };

    // Check against BOTH empty table and populated table, across BOTH entry points.
    for populated in [false, true] {
        if populated {
            let mut batch = kleio::core::query::row_batch::RowBatch::new();
            batch.push_row([DataType::Integer(1), DataType::Integer(10)]);
            executor
                .execute_command(Command::SqlInsert {
                    table_name: "items".into(),
                    columns: None,
                    values: batch,
                })
                .unwrap();
        }

        let wal_before = wal_lens();
        for cond in &malformed_conditions {
            let cmds = vec![
                Command::Select {
                    columns: SelectColumnSpec::All,
                    source: "items".into(),
                    condition: Some(cond.clone()),
                    order_by: None,
                    limit: None,
                },
                Command::Update {
                    source: "items".into(),
                    assignments: vec![SqlAssignment {
                        column: "val".into(),
                        value: DataType::Integer(99),
                    }],
                    condition: Some(cond.clone()),
                },
                Command::SqlDelete { table_name: "items".into(), condition: Some(cond.clone()) },
            ];

            for cmd in cmds {
                assert!(
                    executor.execute_command(cmd.clone()).is_err(),
                    "execute_command must reject malformed predicate (populated={populated}): {cmd:?}"
                );
                assert!(
                    cmd.process(&mut executor).is_err(),
                    "CommandProcessor::process must reject malformed predicate (populated={populated}): {cmd:?}"
                );
                assert_eq!(
                    wal_lens(),
                    wal_before,
                    "malformed predicate must not append to WAL (populated={populated})"
                );
            }
        }
    }
}

// ============================================================================
// Monomorphization & RAG / Vector completeness
// ============================================================================

#[test]
fn monomorphized_vector_tx_manager_and_rag_stack() {
    // 1. Concrete VectorTransactionManager<InMemoryVectorStore> (no Box<dyn VectorStore>)
    let tx_mgr: VectorTransactionManager<InMemoryVectorStore> =
        VectorTransactionManager::with_store(InMemoryVectorStore::new());
    let tx1 = tx_mgr.begin_transaction().unwrap();
    tx_mgr
        .transactional_store(
            tx1,
            VectorEntry::new("v1".into(), VectorData::new(3, vec![1.0, 0.0, 0.0]).unwrap()),
        )
        .unwrap();
    tx_mgr.commit_transaction(tx1).unwrap();

    let tx2 = tx_mgr.begin_transaction().unwrap();
    tx_mgr
        .transactional_store(
            tx2,
            VectorEntry::new("v2".into(), VectorData::new(3, vec![0.0, 1.0, 0.0]).unwrap()),
        )
        .unwrap();
    tx_mgr.rollback_transaction(tx2).unwrap();
    assert_eq!(tx_mgr.active_transaction_count().unwrap(), 0);

    // Confirm Box<dyn VectorStore> blanket impl works too
    let mut boxed: Box<dyn VectorStore> = Box::new(InMemoryVectorStore::new());
    boxed
        .store(VectorEntry::new("b1".into(), VectorData::new(2, vec![1.0, 2.0]).unwrap()))
        .unwrap();
    assert!(boxed.exists("b1").unwrap());

    // 2. Concrete monomorphized GraphRAGEngineImpl<SemanticEmbedder>, InMemoryRetriever (Euclidean),
    //    and HybridRAGEngine<SemanticEmbedder, InMemoryRetriever, GraphRAGEngineImpl<SemanticEmbedder>>
    moirai_executor::block_on(async {
        use kleio::core::rag::document::Embedding;

        let embedder = Arc::new(SemanticEmbedder::new(64));
        let mut far = vec![0.0; 64];
        far[0] = 10.0;
        let mut closest = vec![0.0; 64];
        closest[0] = 1.0;
        closest[1] = 1.0;
        let mut mid = vec![0.0; 64];
        mid[0] = 3.0;
        mid[1] = 1.0;
        let docs = vec![
            Document::new("d1".into(), "far".into()).with_embedding(Embedding::from(far)),
            Document::new("d2".into(), "closest".into()).with_embedding(Embedding::from(closest)),
            Document::new("d3".into(), "mid".into()).with_embedding(Embedding::from(mid)),
        ];
        let retriever = Arc::new(InMemoryRetriever::new(docs));
        let mut q_vec = vec![0.0; 64];
        q_vec[0] = 1.0;
        q_vec[1] = 1.1;
        let q = Embedding::from(q_vec);
        let l2_hits = retriever.retrieve(&q, 2, SimilarityMetric::Euclidean).await.unwrap();
        assert_eq!(l2_hits.len(), 2);
        assert_eq!(l2_hits[0].id, "d2");
        assert_eq!(l2_hits[1].id, "d3");

        let mut graph_engine = GraphRAGEngineImpl::with_embedder(
            Arc::new(Mutex::new(Box::new(InMemoryGraphStore::new()))),
            embedder.clone(),
            GraphRAGConfig::default(),
        );
        let n1 = graph_engine
            .add_document(&Document::new("g1".into(), "alpha node".into()))
            .await
            .unwrap();
        let n2 = graph_engine
            .add_document(&Document::new("g2".into(), "beta node".into()))
            .await
            .unwrap();
        let n3 = graph_engine
            .add_document(&Document::new("g3".into(), "gamma node".into()))
            .await
            .unwrap();
        graph_engine.add_relationship(n1, n2, "LINKS", 0.9).await.unwrap();
        graph_engine.add_relationship(n2, n3, "FOLLOWS", 0.5).await.unwrap();

        let paths = graph_engine.get_reasoning_paths(n1, n3, 3).await.unwrap();
        assert_eq!(paths.len(), 1);
        assert!(paths[0].description.contains("alpha node --[LINKS]--> beta node"));
        assert!(paths[0].description.contains("beta node --[FOLLOWS]--> gamma node"));
        // Real average weight = (0.9 + 0.5)/2 = 0.7; length penalty = 1/sqrt(2)
        let expected_score = 0.7 / 2.0_f64.sqrt();
        assert!((paths[0].score - expected_score).abs() < 1e-6);

        // Fully monomorphized GraphRAGEngineImpl<SemanticEmbedder, InMemoryGraphStore>
        // over a pre-populated store (and reused across clear()) must adopt real store NodeIds.
        let mut pre_store = InMemoryGraphStore::new();
        use kleio::core::graph::{GraphData, GraphOperations};
        let pre_existing_id = pre_store.add_node(GraphData::new("seed".into())).unwrap();
        let mut mono_graph: GraphRAGEngineImpl<SemanticEmbedder, InMemoryGraphStore> =
            GraphRAGEngineImpl::with_store_and_embedder(
                Arc::new(Mutex::new(pre_store)),
                embedder.clone(),
                GraphRAGConfig::default(),
            );
        let m1 =
            mono_graph.add_document(&Document::new("m1".into(), "first".into())).await.unwrap();
        let m2 =
            mono_graph.add_document(&Document::new("m2".into(), "second".into())).await.unwrap();
        assert!(m1 > pre_existing_id);
        assert!(m2 > m1);
        mono_graph.add_relationship(m1, m2, "NEXT", 0.8).await.unwrap();
        let m_paths = mono_graph.get_reasoning_paths(m1, m2, 2).await.unwrap();
        assert_eq!(m_paths.len(), 1);
        assert!(m_paths[0].description.contains("first --[NEXT]--> second"));

        mono_graph.clear().await.unwrap();
        let m3 =
            mono_graph.add_document(&Document::new("m3".into(), "third".into())).await.unwrap();
        let m4 =
            mono_graph.add_document(&Document::new("m4".into(), "fourth".into())).await.unwrap();
        assert!(m3 > m2);
        mono_graph.add_relationship(m3, m4, "AFTER_CLEAR", 0.6).await.unwrap();
        assert_eq!(mono_graph.get_reasoning_paths(m3, m4, 2).await.unwrap().len(), 1);

        let top_graph = graph_engine
            .query(&GraphRAGContext {
                query: "alpha node".into(),
                max_results: 1,
                similarity_threshold: -1.0,
                max_depth: 2,
                parameters: Default::default(),
            })
            .await
            .unwrap();
        assert_eq!(top_graph.documents.len(), 1);

        // Fully monomorphized HybridRAGEngine via builder (no dyn Retriever / dyn GraphRAGEngine)
        let hybrid = HybridRAGEngineBuilder::new()
            .with_vector_retriever(retriever)
            .with_graph_engine(Arc::new(graph_engine))
            .with_embedding_model(embedder.clone())
            .with_vector_weight(0.6)
            .build()
            .unwrap();

        let results = hybrid.query("vector similarity", None).await.unwrap();
        assert!(!results.is_empty());

        // Fully monomorphized GraphRAGEngineBuilder (no Box<dyn GraphStore> / dyn EmbeddingModel)
        let mut built_mono: GraphRAGEngineImpl<SemanticEmbedder, InMemoryGraphStore> =
            GraphRAGEngineBuilder::new()
                .with_graph_store(InMemoryGraphStore::new())
                .with_embedder(embedder)
                .with_max_depth(3)
                .with_similarity_threshold(-1.0)
                .build()
                .unwrap();
        let b1 = built_mono
            .add_document(&Document::new("b1".into(), "builder node one".into()))
            .await
            .unwrap();
        let b2 = built_mono
            .add_document(&Document::new("b2".into(), "builder node two".into()))
            .await
            .unwrap();
        built_mono.add_relationship(b1, b2, "BUILT_TO", 0.75).await.unwrap();
        let built_paths = built_mono.get_reasoning_paths(b1, b2, 2).await.unwrap();
        assert_eq!(built_paths.len(), 1);
        assert!(built_paths[0]
            .description
            .contains("builder node one --[BUILT_TO]--> builder node two"));
    });
}

#[test]
fn issue_91_deeply_nested_programmatic_predicate_rejected_before_wal_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let kv_path = dir.path().join("kv.db");
    let wal_path = dir.path().join("wal.log");
    let store = SimpleFileKvStore::new(&kv_path).unwrap();
    let wal_writer = WalWriter::new(wal_path.clone(), WalWriterConfig::default());
    let log_manager = Arc::new(LogManager::new());
    let mut executor =
        QueryExecutor::new(store, dir.path().to_path_buf(), wal_writer, log_manager).unwrap();

    Command::CreateTable {
        table_name: "deep_tbl".into(),
        columns: vec![ColumnDef {
            name: "id".into(),
            data_type: ColumnType::Integer,
            is_primary_key: true,
            is_unique: true,
            is_nullable: false,
            is_auto_increment: false,
            default_expr: None,
            check_expr: None,
            sequence: None,
        }],
        if_not_exists: false,
    }
    .process(&mut executor)
    .unwrap();

    let wal_before = std::fs::read(&wal_path).unwrap_or_default();

    // Construct a deeply nested tree exceeding MAX_DEPTH (256) — must fail cleanly
    // without overflowing the stack or mutating WAL.
    let mut deep = SqlConditionTree::Comparison(SqlSimpleCondition {
        column: "id".into(),
        operator: "=".into(),
        value: ConditionValue::Literal(DataType::Integer(1)),
    });
    for _ in 0..300 {
        deep = SqlConditionTree::Not(Box::new(deep));
    }

    let err = Command::Select {
        columns: SelectColumnSpec::All,
        source: "deep_tbl".into(),
        condition: Some(deep),
        order_by: None,
        limit: None,
    }
    .process(&mut executor)
    .unwrap_err();
    assert!(err.to_string().contains("nesting depth"), "expected nesting depth error, got {err:?}");
    assert_eq!(std::fs::read(&wal_path).unwrap_or_default(), wal_before);

    // A nested tree within the limit (depth 32) executes cleanly on empty table.
    let mut ok_tree = SqlConditionTree::Comparison(SqlSimpleCondition {
        column: "id".into(),
        operator: "=".into(),
        value: ConditionValue::Literal(DataType::Integer(1)),
    });
    for _ in 0..32 {
        ok_tree = SqlConditionTree::Not(Box::new(ok_tree));
    }
    Command::Select {
        columns: SelectColumnSpec::All,
        source: "deep_tbl".into(),
        condition: Some(ok_tree),
        order_by: None,
        limit: None,
    }
    .process(&mut executor)
    .unwrap();
}

#[test]
fn issue_128_vector_column_nonfinite_f32_roundtrips_without_corrupting_scans() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute("CREATE TABLE vecs (id INTEGER PRIMARY KEY, emb VECTOR[4])").unwrap();
    db.execute_with_params(
        "INSERT INTO vecs VALUES (?, ?)",
        &[Value::Integer(1), Value::Vector(vec![1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY])],
    )
    .unwrap();
    db.execute_with_params(
        "INSERT INTO vecs VALUES (?, ?)",
        &[Value::Integer(2), Value::Vector(vec![0.5, -0.25, 3.0, 4.0])],
    )
    .unwrap();

    let rows = data_rows(db.execute("SELECT id, emb FROM vecs").unwrap());
    assert_eq!(rows.len(), 2);
    let mut saw_nonfinite = false;
    let mut saw_finite = false;
    for row in rows {
        match (&row[0], &row[1]) {
            (Value::Integer(1), Value::Vector(v)) => {
                assert_eq!(v.len(), 4);
                assert_eq!(v[0], 1.0);
                assert!(v[1].is_nan());
                assert!(v[2].is_infinite() && v[2].is_sign_positive());
                assert!(v[3].is_infinite() && v[3].is_sign_negative());
                saw_nonfinite = true;
            }
            (Value::Integer(2), Value::Vector(v)) => {
                assert_eq!(v, &vec![0.5, -0.25, 3.0, 4.0]);
                saw_finite = true;
            }
            other => panic!("unexpected row: {other:?}"),
        }
    }
    assert!(saw_nonfinite && saw_finite);
}

#[test]
fn issue_128_hash_join_float_decimal_nan_and_on_disk_vector_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let v4_path = dir.path().join("join_v4");
    {
        let mut db = Connection::open_sql_transactional(&v4_path).unwrap();
        db.execute("CREATE TABLE f (id INTEGER PRIMARY KEY, x FLOAT)").unwrap();
        db.execute("CREATE TABLE d (id INTEGER PRIMARY KEY, y DECIMAL(38, 38))").unwrap();
        db.execute("CREATE TABLE dwide (id INTEGER PRIMARY KEY, y DECIMAL(20, 2))").unwrap();
        db.execute("CREATE TABLE f2 (id INTEGER PRIMARY KEY, x FLOAT)").unwrap();

        db.execute_with_params(
            "INSERT INTO f VALUES (?, ?)",
            &[Value::Integer(1), Value::Float(1.5)],
        )
        .unwrap();
        db.execute_with_params(
            "INSERT INTO f VALUES (?, ?)",
            &[Value::Integer(2), Value::Float(f64::NAN)],
        )
        .unwrap();
        db.execute_with_params(
            "INSERT INTO f VALUES (?, ?)",
            &[Value::Integer(3), Value::Float(-0.0)],
        )
        .unwrap();
        db.execute_with_params(
            "INSERT INTO f VALUES (?, ?)",
            &[Value::Integer(4), Value::Float(2.0_f64.powi(-38))],
        )
        .unwrap();
        db.execute_with_params(
            "INSERT INTO f VALUES (?, ?)",
            &[Value::Integer(5), Value::Float((1u64 << 53) as f64)],
        )
        .unwrap();

        db.execute("INSERT INTO dwide VALUES (10, 1.50)").unwrap();
        db.execute("INSERT INTO dwide VALUES (20, 0.00)").unwrap();
        db.execute("INSERT INTO dwide VALUES (30, 9007199254740992.00)").unwrap();
        db.execute("INSERT INTO dwide VALUES (31, 9007199254740993.00)").unwrap();

        // Exact 2^-38 = 5^38 * 10^-38 at max Decimal scale=38
        db.execute("INSERT INTO d VALUES (40, 0.00000000000363797880709171295166015625)").unwrap();

        db.execute_with_params(
            "INSERT INTO f2 VALUES (?, ?)",
            &[Value::Integer(100), Value::Float(f64::NAN)],
        )
        .unwrap();
    }

    // Reopen v4 from disk to verify persistence and confirm hash INNER JOIN agrees with CROSS JOIN + WHERE.
    let mut db = Connection::open_sql_transactional(&v4_path).unwrap();
    let cross_fd = data_rows(
        db.query("SELECT f.id, dwide.id FROM f CROSS JOIN dwide WHERE f.x = dwide.y ORDER BY f.id")
            .unwrap(),
    );
    let inner_fd = data_rows(
        db.query("SELECT f.id, dwide.id FROM f INNER JOIN dwide ON f.x = dwide.y ORDER BY f.id")
            .unwrap(),
    );
    assert_eq!(
        inner_fd,
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(3), Value::Integer(20)],
            vec![Value::Integer(5), Value::Integer(30)],
        ]
    );
    assert_eq!(inner_fd, cross_fd, "INNER JOIN FLOAT=DECIMAL must match CROSS JOIN+WHERE");

    let inner_dyadic = data_rows(
        db.query("SELECT f.id, d.id FROM f INNER JOIN d ON f.x = d.y ORDER BY f.id").unwrap(),
    );
    assert_eq!(inner_dyadic, vec![vec![Value::Integer(4), Value::Integer(40)]]);

    let cross_nan =
        data_rows(db.query("SELECT f.id, f2.id FROM f CROSS JOIN f2 WHERE f.x = f2.x").unwrap());
    let inner_nan =
        data_rows(db.query("SELECT f.id, f2.id FROM f INNER JOIN f2 ON f.x = f2.x").unwrap());
    assert_eq!(inner_nan, vec![vec![Value::Integer(2), Value::Integer(100)]]);
    assert_eq!(inner_nan, cross_nan);

    // On-disk VECTOR[4] round-trip across close + reopen with NaN / +/-Infinity.
    let vec_path = dir.path().join("vecs_disk.db");
    {
        let mut vdb = Connection::open(&vec_path).unwrap();
        vdb.execute("CREATE TABLE vecs (id INTEGER PRIMARY KEY, emb VECTOR[4])").unwrap();
        vdb.execute_with_params(
            "INSERT INTO vecs VALUES (?, ?)",
            &[
                Value::Integer(1),
                Value::Vector(vec![1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY]),
            ],
        )
        .unwrap();
    }
    let mut vdb = Connection::open(&vec_path).unwrap();
    let vec_rows = data_rows(vdb.query("SELECT id, emb FROM vecs").unwrap());
    assert_eq!(vec_rows.len(), 1);
    match &vec_rows[0][1] {
        Value::Vector(v) => {
            assert_eq!(v.len(), 4);
            assert_eq!(v[0], 1.0);
            assert!(v[1].is_nan());
            assert!(v[2].is_infinite() && v[2].is_sign_positive());
            assert!(v[3].is_infinite() && v[3].is_sign_negative());
        }
        other => panic!("expected vector after reopen, got {other:?}"),
    }
}

#[test]
fn issue_128_hash_join_float_decimal_pow2_126_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path().join("join_pow2_126")).unwrap();
    db.execute("CREATE TABLE f (id INTEGER PRIMARY KEY, x FLOAT)").unwrap();
    db.execute("CREATE TABLE f2 (id INTEGER PRIMARY KEY, x FLOAT)").unwrap();
    db.execute("CREATE TABLE d (id INTEGER PRIMARY KEY, y DECIMAL(38, 0))").unwrap();

    // 2^126 = 85070591730234615865843651857942052864 < 10^38
    // Largest exact f64 < 10^38: 5293955920339377 * 2^74 = 99999999999999997748809823456034029568
    // Largest exact f64 < 2^127: (2^53 - 1) * 2^74 = 2^127 - 2^74
    let two_126 = 2.0_f64.powi(126);
    let max_dec_f64 = 5_293_955_920_339_377.0_f64 * 2.0_f64.powi(74);
    let max_lt_two_127 = ((1u64 << 53) - 1) as f64 * 2.0_f64.powi(74);
    let two_127 = 2.0_f64.powi(127);

    let float_rows: &[(i64, f64)] = &[
        (1, two_126),
        (2, -two_126),
        (3, max_dec_f64),
        (4, -max_dec_f64),
        (5, max_lt_two_127),
        (6, -max_lt_two_127),
        (7, two_127),
        (8, -two_127),
        (9, f64::MAX),
        (10, -f64::MAX),
    ];
    for &(id, val) in float_rows {
        db.execute_with_params(
            "INSERT INTO f VALUES (?, ?)",
            &[Value::Integer(id), Value::Float(val)],
        )
        .unwrap();
        db.execute_with_params(
            "INSERT INTO f2 VALUES (?, ?)",
            &[Value::Integer(id + 100), Value::Float(val)],
        )
        .unwrap();
    }

    let dec_rows: &[(i64, &str)] = &[
        (10, "85070591730234615865843651857942052864"), // +2^126
        (11, "-85070591730234615865843651857942052864"), // -2^126
        (12, "85070591730234615865843651857942052865"), // +2^126 + 1 (must not match)
        (13, "-85070591730234615865843651857942052865"), // -2^126 - 1 (must not match)
        (14, "99999999999999997748809823456034029568"), // +max exact f64 < 10^38
        (15, "-99999999999999997748809823456034029568"), // -max exact f64 < 10^38
        (16, "99999999999999999999999999999999999999"), // 10^38 - 1 (must not match)
        (17, "-99999999999999999999999999999999999999"), // -(10^38 - 1) (must not match)
    ];
    for &(id, lit) in dec_rows {
        let dec = kleio::core::common::types::Decimal::parse_literal(lit).unwrap();
        db.execute_with_params(
            "INSERT INTO d VALUES (?, ?)",
            &[Value::Integer(id), Value::Decimal(dec)],
        )
        .unwrap();
    }

    let expected = vec![
        vec![Value::Integer(1), Value::Integer(10)],
        vec![Value::Integer(2), Value::Integer(11)],
        vec![Value::Integer(3), Value::Integer(14)],
        vec![Value::Integer(4), Value::Integer(15)],
    ];

    let cross = data_rows(
        db.query("SELECT f.id, d.id FROM f CROSS JOIN d WHERE f.x = d.y ORDER BY f.id").unwrap(),
    );
    let inner_fd = data_rows(
        db.query("SELECT f.id, d.id FROM f INNER JOIN d ON f.x = d.y ORDER BY f.id").unwrap(),
    );
    let inner_df = data_rows(
        db.query("SELECT f.id, d.id FROM d INNER JOIN f ON d.y = f.x ORDER BY f.id").unwrap(),
    );
    assert_eq!(cross, expected);
    assert_eq!(
        inner_fd, cross,
        "INNER JOIN f.x = d.y must match CROSS JOIN + WHERE for +/-2^126 and [2^126, 10^38)"
    );
    assert_eq!(
        inner_df, cross,
        "INNER JOIN d.y = f.x must match CROSS JOIN + WHERE for +/-2^126 and [2^126, 10^38)"
    );

    // Self-join across the entire boundary table (including +/- (2^127 - 2^74), +/- 2^127, +/- f64::MAX).
    let cross_ff = data_rows(
        db.query("SELECT f.id, f2.id FROM f CROSS JOIN f2 WHERE f.x = f2.x ORDER BY f.id").unwrap(),
    );
    let inner_ff = data_rows(
        db.query("SELECT f.id, f2.id FROM f INNER JOIN f2 ON f.x = f2.x ORDER BY f.id").unwrap(),
    );
    assert_eq!(inner_ff.len(), float_rows.len());
    assert_eq!(inner_ff, cross_ff);

    // LEFT / RIGHT / FULL OUTER JOIN on FLOAT = DECIMAL across +/-2^126 and [2^126, 10^38).
    let left_fd = data_rows(
        db.query("SELECT f.id, d.id FROM f LEFT JOIN d ON f.x = d.y ORDER BY f.id").unwrap(),
    );
    assert_eq!(
        left_fd,
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(11)],
            vec![Value::Integer(3), Value::Integer(14)],
            vec![Value::Integer(4), Value::Integer(15)],
            vec![Value::Integer(5), Value::Null],
            vec![Value::Integer(6), Value::Null],
            vec![Value::Integer(7), Value::Null],
            vec![Value::Integer(8), Value::Null],
            vec![Value::Integer(9), Value::Null],
            vec![Value::Integer(10), Value::Null],
        ],
        "LEFT JOIN f.x = d.y must match +/-2^126 and preserve unmatched boundary floats"
    );

    let right_fd = data_rows(
        db.query("SELECT f.id, d.id FROM f RIGHT JOIN d ON f.x = d.y ORDER BY d.id").unwrap(),
    );
    assert_eq!(
        right_fd,
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(11)],
            vec![Value::Null, Value::Integer(12)],
            vec![Value::Null, Value::Integer(13)],
            vec![Value::Integer(3), Value::Integer(14)],
            vec![Value::Integer(4), Value::Integer(15)],
            vec![Value::Null, Value::Integer(16)],
            vec![Value::Null, Value::Integer(17)],
        ],
        "RIGHT JOIN f.x = d.y must match +/-2^126 and preserve unmatched Decimal neighbors"
    );

    let full_fd = data_rows(
        db.query("SELECT f.id, d.id FROM f FULL OUTER JOIN d ON f.x = d.y ORDER BY f.id, d.id")
            .unwrap(),
    );
    assert_eq!(full_fd.len(), 14, "FULL OUTER JOIN: 4 matched + 6 left-only + 4 right-only");

    // USING and NATURAL JOIN (join_keys.rs) across FLOAT and DECIMAL(38, 0) at +/-2^126.
    db.execute("CREATE TABLE fnat (fid INTEGER PRIMARY KEY, k FLOAT)").unwrap();
    db.execute("CREATE TABLE dnat (did INTEGER PRIMARY KEY, k DECIMAL(38, 0))").unwrap();
    for &(id, val) in float_rows {
        db.execute_with_params(
            "INSERT INTO fnat VALUES (?, ?)",
            &[Value::Integer(id), Value::Float(val)],
        )
        .unwrap();
    }
    for &(id, lit) in dec_rows {
        let dec = kleio::core::common::types::Decimal::parse_literal(lit).unwrap();
        db.execute_with_params(
            "INSERT INTO dnat VALUES (?, ?)",
            &[Value::Integer(id), Value::Decimal(dec)],
        )
        .unwrap();
    }
    let using_inner = data_rows(
        db.query("SELECT fnat.fid, dnat.did FROM fnat INNER JOIN dnat USING (k) ORDER BY fnat.fid")
            .unwrap(),
    );
    assert_eq!(using_inner, expected, "INNER JOIN USING (k) must match +/-2^126");
    let natural_inner = data_rows(
        db.query("SELECT fnat.fid, dnat.did FROM fnat NATURAL JOIN dnat ORDER BY fnat.fid")
            .unwrap(),
    );
    assert_eq!(natural_inner, expected, "NATURAL JOIN must match +/-2^126");
    let using_full = data_rows(
        db.query(
            "SELECT fnat.fid, dnat.did FROM fnat FULL OUTER JOIN dnat USING (k) ORDER BY fnat.fid, dnat.did",
        )
        .unwrap(),
    );
    assert_eq!(using_full.len(), 14, "FULL OUTER JOIN USING (k) row count mismatch");

    // Hash join vs CROSS JOIN + WHERE on VECTOR[4] values (including NaN, -0.0/+0.0, +/-Inf).
    let vec_params = [
        Value::Vector(vec![-0.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY]),
        Value::Vector(vec![1.0, 2.0, 3.0, 4.0]),
        Value::Vector(vec![0.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY]),
        Value::Vector(vec![1.0, 2.0, 3.0, 5.0]),
    ];
    let vec_cte = "WITH v1(id, emb) AS (SELECT 1, ? UNION ALL SELECT 2, ?), \
                   v2(id, emb) AS (SELECT 10, ? UNION ALL SELECT 20, ?) ";
    let cross_vec = data_rows(
        db.execute_with_params(
            &format!("{vec_cte} SELECT v1.id, v2.id FROM v1 CROSS JOIN v2 WHERE v1.emb = v2.emb ORDER BY v1.id"),
            &vec_params,
        )
        .unwrap(),
    );
    let inner_vec = data_rows(
        db.execute_with_params(
            &format!("{vec_cte} SELECT v1.id, v2.id FROM v1 INNER JOIN v2 ON v1.emb = v2.emb ORDER BY v1.id"),
            &vec_params,
        )
        .unwrap(),
    );
    let using_vec = data_rows(
        db.execute_with_params(
            &format!(
                "{vec_cte} SELECT v1.id, v2.id FROM v1 INNER JOIN v2 USING (emb) ORDER BY v1.id"
            ),
            &vec_params,
        )
        .unwrap(),
    );
    assert_eq!(cross_vec, vec![vec![Value::Integer(1), Value::Integer(10)]]);
    assert_eq!(inner_vec, cross_vec, "INNER JOIN on VECTOR column must match CROSS JOIN + WHERE");
    assert_eq!(
        using_vec, cross_vec,
        "INNER JOIN USING on VECTOR column must match CROSS JOIN + WHERE"
    );
}

#[test]
fn issue_133_all_five_profiles_bounds_unicode_and_v4_unary_arithmetic() {
    let dir = tempfile::tempdir().unwrap();
    let profiles: Vec<(&str, Connection)> = vec![
        ("legacy", Connection::open_in_memory().unwrap()),
        ("v1", Connection::open_transactional(dir.path().join("v1")).unwrap()),
        ("v2", Connection::open_decimal_transactional(dir.path().join("v2")).unwrap()),
        ("v3", Connection::open_indexed_decimal_transactional(dir.path().join("v3")).unwrap()),
        ("v4", Connection::open_sql_transactional(dir.path().join("v4")).unwrap()),
    ];

    for (label, mut db) in profiles {
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, s TEXT)").unwrap();
        db.execute("INSERT INTO t VALUES (1, -9223372036854775808, 'café''s 日本語')").unwrap();
        db.execute("INSERT INTO t VALUES (2, 9223372036854775807, '')").unwrap();

        // Below i64::MIN and above i64::MAX must be rejected without mutating rows.
        assert!(
            db.execute("INSERT INTO t VALUES (3, -9223372036854775809, 'bad')").is_err(),
            "{label}: MIN-1 must be rejected"
        );
        assert!(
            db.execute("INSERT INTO t VALUES (4, 9223372036854775808, 'bad')").is_err(),
            "{label}: MAX+1 must be rejected"
        );
        assert!(
            db.execute("UPDATE t SET n = -9223372036854775809 WHERE id = 1").is_err(),
            "{label}: UPDATE MIN-1 must be rejected"
        );

        let r1 = data_rows(db.query("SELECT id, n, s FROM t WHERE id = 1").unwrap());
        assert_eq!(
            r1,
            vec![vec![
                Value::Integer(1),
                Value::Integer(i64::MIN),
                Value::Text("café's 日本語".into()),
            ]],
            "{label}: row 1 must be preserved after rejected mutations"
        );
        let r2 = data_rows(db.query("SELECT id, n, s FROM t WHERE id = 2").unwrap());
        assert_eq!(
            r2,
            vec![vec![Value::Integer(2), Value::Integer(i64::MAX), Value::Text(String::new())]],
            "{label}: empty string row must match"
        );
    }

    // Verify v4 unary arithmetic stays distinct from signed literal scanning.
    let mut v4 = Connection::open_sql_transactional(dir.path().join("v4_arith")).unwrap();
    assert_eq!(
        data_rows(
            v4.query("SELECT 10-3, 10 - 3, 10 - -3, -(-1), -9223372036854775808 + 0").unwrap()
        ),
        vec![vec![
            Value::Integer(7),
            Value::Integer(7),
            Value::Integer(13),
            Value::Integer(1),
            Value::Integer(i64::MIN),
        ]]
    );
    assert!(v4.query("SELECT -9223372036854775808 - 1").is_err());
    assert!(v4.query("SELECT -(-9223372036854775808)").is_err());
}

#[test]
fn issue_91_depth_256_populated_boundary_and_explicit_tx_preservation() {
    let dir = tempfile::tempdir().unwrap();
    let kv_path = dir.path().join("kv_exp.db");
    let wal_path = dir.path().join("wal_exp.log");
    let store = SimpleFileKvStore::new(&kv_path).unwrap();
    let wal_writer = WalWriter::new(wal_path.clone(), WalWriterConfig::default());
    let log_manager = Arc::new(LogManager::new());
    let mut executor =
        QueryExecutor::new(store, dir.path().to_path_buf(), wal_writer, log_manager).unwrap();

    Command::CreateTable {
        table_name: "t".into(),
        columns: vec![ColumnDef {
            name: "id".into(),
            data_type: ColumnType::Integer,
            is_primary_key: true,
            is_unique: true,
            is_nullable: false,
            is_auto_increment: false,
            default_expr: None,
            check_expr: None,
            sequence: None,
        }],
        if_not_exists: false,
    }
    .process(&mut executor)
    .unwrap();

    let mut batch = kleio::core::query::row_batch::RowBatch::new();
    batch.push_row([DataType::Integer(1)]);
    executor
        .execute_command(Command::SqlInsert {
            table_name: "t".into(),
            columns: None,
            values: batch,
        })
        .unwrap();

    // Exact MAX_DEPTH (256) executes cleanly on a populated table without stack overflow.
    let mut tree_256 = SqlConditionTree::Comparison(SqlSimpleCondition {
        column: "id".into(),
        operator: "=".into(),
        value: ConditionValue::Literal(DataType::Integer(1)),
    });
    for _ in 0..256 {
        tree_256 = SqlConditionTree::Not(Box::new(tree_256));
    }
    Command::Select {
        columns: SelectColumnSpec::All,
        source: "t".into(),
        condition: Some(tree_256.clone()),
        order_by: None,
        limit: None,
    }
    .process(&mut executor)
    .unwrap();

    // Depth 257 is rejected before execution.
    let tree_257 = SqlConditionTree::Not(Box::new(tree_256));
    assert!(Command::Select {
        columns: SelectColumnSpec::All,
        source: "t".into(),
        condition: Some(tree_257),
        order_by: None,
        limit: None,
    }
    .process(&mut executor)
    .is_err());

    // Explicit transaction control: malformed predicates must not roll back active tx or mutate WAL.
    executor.execute_command(Command::BeginTransaction).unwrap();
    let mut batch2 = kleio::core::query::row_batch::RowBatch::new();
    batch2.push_row([DataType::Integer(2)]);
    executor
        .execute_command(Command::SqlInsert {
            table_name: "t".into(),
            columns: None,
            values: batch2,
        })
        .unwrap();
    let wal_before = std::fs::read(&wal_path).unwrap_or_default();
    let bad = SqlConditionTree::Comparison(SqlSimpleCondition {
        column: "id".into(),
        operator: "IS NULL".into(),
        value: ConditionValue::Literal(DataType::Integer(7)),
    });
    for cmd in [
        Command::Select {
            columns: SelectColumnSpec::All,
            source: "t".into(),
            condition: Some(bad.clone()),
            order_by: None,
            limit: None,
        },
        Command::Update {
            source: "t".into(),
            assignments: vec![SqlAssignment { column: "id".into(), value: DataType::Integer(9) }],
            condition: Some(bad.clone()),
        },
        Command::SqlDelete { table_name: "t".into(), condition: Some(bad) },
    ] {
        assert!(executor.execute_command(cmd.clone()).is_err());
        assert!(cmd.process(&mut executor).is_err());
    }
    assert_eq!(std::fs::read(&wal_path).unwrap_or_default(), wal_before);
    executor.execute_command(Command::CommitTransaction).unwrap();
}

#[test]
fn iterative_predicate_pipeline_runs_depth_256_on_512kib_stack_and_multicolumn_hash_join() {
    // 1. Depth-256 mixed AND/OR/NOT tree must execute cleanly even on a 512 KiB thread stack
    //    (the default macOS pthread stack size).
    let handle = std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(|| {
            let dir = tempfile::tempdir().unwrap();
            let store = SimpleFileKvStore::new(dir.path().join("kv.db")).unwrap();
            let wal_writer = WalWriter::new(dir.path().join("wal.log"), WalWriterConfig::default());
            let mut executor = QueryExecutor::new(
                store,
                dir.path().to_path_buf(),
                wal_writer,
                Arc::new(LogManager::new()),
            )
            .unwrap();

            Command::CreateTable {
                table_name: "t".into(),
                columns: vec![ColumnDef {
                    name: "id".into(),
                    data_type: ColumnType::Integer,
                    is_primary_key: true,
                    is_unique: true,
                    is_nullable: false,
                    is_auto_increment: false,
                    default_expr: None,
                    check_expr: None,
                    sequence: None,
                }],
                if_not_exists: false,
            }
            .process(&mut executor)
            .unwrap();

            let mut batch = kleio::core::query::row_batch::RowBatch::new();
            batch.push_row([DataType::Integer(1)]);
            batch.push_row([DataType::Integer(2)]);
            executor
                .execute_command(Command::SqlInsert {
                    table_name: "t".into(),
                    columns: None,
                    values: batch,
                })
                .unwrap();

            let leaf = SqlConditionTree::Comparison(SqlSimpleCondition {
                column: "id".into(),
                operator: "=".into(),
                value: ConditionValue::Literal(DataType::Integer(1)),
            });
            let mut tree = leaf.clone();
            for depth in 0..256 {
                tree = match depth % 3 {
                    0 => SqlConditionTree::Not(Box::new(tree)),
                    1 => SqlConditionTree::And(
                        Box::new(tree),
                        Box::new(SqlConditionTree::BooleanLiteral(true)),
                    ),
                    _ => SqlConditionTree::Or(
                        Box::new(SqlConditionTree::BooleanLiteral(false)),
                        Box::new(tree),
                    ),
                };
            }
            // Depth 0..256 has 86 NOT layers (even -> same truth value as `id = 1`).
            let res = Command::Select {
                columns: SelectColumnSpec::All,
                source: "t".into(),
                condition: Some(tree),
                order_by: None,
                limit: None,
            }
            .process(&mut executor)
            .unwrap();
            let kleio::core::query::executor::ExecutionResult::Query { rows, .. } = res else {
                panic!("expected Query result");
            };
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].as_ref(), &[DataType::Integer(1)]);
        })
        .unwrap();
    handle.join().unwrap();

    // 2. Single-key and multi-key hash joins with duplicate keys and outer join kinds
    //    must match CROSS JOIN + WHERE and preserve unmatched NULL rows.
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path().join("mjoin")).unwrap();
    db.execute("CREATE TABLE a (id INTEGER PRIMARY KEY, k1 INTEGER, k2 TEXT, v INTEGER)").unwrap();
    db.execute("CREATE TABLE b (id INTEGER PRIMARY KEY, k1 INTEGER, k2 TEXT, w INTEGER)").unwrap();
    db.execute(
        "INSERT INTO a VALUES (1, 10, 'x', 100), (2, 10, 'x', 200), (3, 20, 'y', 300), (4, NULL, 'z', 400)",
    )
    .unwrap();
    db.execute(
        "INSERT INTO b VALUES (10, 10, 'x', 1), (11, 10, 'x', 2), (12, 30, 'w', 3), (13, NULL, 'z', 4)",
    )
    .unwrap();

    let inner_multi = data_rows(
        db.query(
            "SELECT a.id, b.id FROM a INNER JOIN b ON a.k1 = b.k1 AND a.k2 = b.k2 ORDER BY a.id, b.id",
        )
        .unwrap(),
    );
    let cross_multi = data_rows(
        db.query(
            "SELECT a.id, b.id FROM a CROSS JOIN b WHERE a.k1 = b.k1 AND a.k2 = b.k2 ORDER BY a.id, b.id",
        )
        .unwrap(),
    );
    assert_eq!(inner_multi, cross_multi);
    assert_eq!(
        inner_multi,
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(1), Value::Integer(11)],
            vec![Value::Integer(2), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(11)],
        ]
    );

    let full_multi = data_rows(
        db.query(
            "SELECT a.id, b.id FROM a FULL OUTER JOIN b ON a.k1 = b.k1 AND a.k2 = b.k2 ORDER BY a.id, b.id",
        )
        .unwrap(),
    );
    assert_eq!(full_multi.len(), 8); // 4 matched + 2 left-only (a.3, a.4) + 2 right-only (b.12, b.13)
}

#[test]
fn issue_160_226_json_signed_zero_hash_eq_and_hash_join_parity() {
    use kleio::core::types::{JsonSafeMap, JsonValue};
    use std::collections::hash_map::DefaultHasher;
    use std::collections::HashMap;
    use std::hash::{Hash, Hasher};

    let hash_of = |v: &JsonValue| {
        let mut h = DefaultHasher::new();
        v.hash(&mut h);
        h.finish()
    };

    let neg_zero = JsonValue(serde_json::json!(-0.0));
    let pos_zero = JsonValue(serde_json::json!(0.0));
    assert_eq!(neg_zero, pos_zero);
    assert_eq!(
        hash_of(&neg_zero),
        hash_of(&pos_zero),
        "equal JsonValue(-0.0) and JsonValue(0.0) must hash identically"
    );

    let nested_neg = JsonValue(serde_json::json!({"a": [-0.0], "b": 1}));
    let nested_pos = JsonValue(serde_json::json!({"b": 1, "a": [0.0]}));
    assert_eq!(nested_neg, nested_pos);
    assert_eq!(
        hash_of(&nested_neg),
        hash_of(&nested_pos),
        "equal nested JsonValues with -0.0 and 0.0 must hash identically"
    );

    // DataType::Map containing JsonBlob(-0.0) vs JsonBlob(0.0) must also hash identically.
    let mut m1 = HashMap::new();
    m1.insert(b"k".to_vec(), DataType::JsonBlob(nested_neg));
    let mut m2 = HashMap::new();
    m2.insert(b"k".to_vec(), DataType::JsonBlob(nested_pos));
    let jm1 = JsonSafeMap(m1);
    let jm2 = JsonSafeMap(m2);
    assert_eq!(jm1, jm2);
    let (mut h1, mut h2) = (DefaultHasher::new(), DefaultHasher::new());
    jm1.hash(&mut h1);
    jm2.hash(&mut h2);
    assert_eq!(h1.finish(), h2.finish());

    // Deeply nested JSON hashing must run iteratively without stack overflow on a 512 KiB stack.
    let handle = std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(|| {
            let mut v = serde_json::json!(-0.0);
            for _ in 0..2_000 {
                v = serde_json::Value::Array(vec![v]);
            }
            let jv = JsonValue(v);
            let mut h = DefaultHasher::new();
            jv.hash(&mut h);
            let _ = h.finish();
            // Drop iteratively via manual unwrap to keep test safe even on small stack.
            let mut cur = jv.0;
            while let serde_json::Value::Array(mut arr) = cur {
                if let Some(inner) = arr.pop() {
                    cur = inner;
                } else {
                    break;
                }
            }
        })
        .unwrap();
    handle.join().unwrap();

    // End-to-end SQL hash join on JSONB columns containing -0.0 vs 0.0 must match CROSS JOIN + WHERE.
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path().join("json_join")).unwrap();
    db.execute("CREATE TABLE jl (id INTEGER PRIMARY KEY, doc JSONB)").unwrap();
    db.execute("CREATE TABLE jr (id INTEGER PRIMARY KEY, doc JSONB)").unwrap();
    db.execute("INSERT INTO jl VALUES (1, '{\"v\": -0.0}'), (2, '[-0.0]')").unwrap();
    db.execute("INSERT INTO jr VALUES (10, '{\"v\": 0.0}'), (20, '[0.0]')").unwrap();

    let hash_join_rows = data_rows(
        db.query("SELECT jl.id, jr.id FROM jl INNER JOIN jr ON jl.doc = jr.doc ORDER BY jl.id")
            .unwrap(),
    );
    let cross_join_rows = data_rows(
        db.query("SELECT jl.id, jr.id FROM jl CROSS JOIN jr WHERE jl.doc = jr.doc ORDER BY jl.id")
            .unwrap(),
    );
    assert_eq!(
        hash_join_rows, cross_join_rows,
        "hash join on JSONB with -0.0 vs 0.0 must match CROSS JOIN + WHERE"
    );
    assert_eq!(
        hash_join_rows,
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(20)],
        ]
    );
}

#[test]
fn hash_join_empty_side_and_mixed_column_expr_key_parity() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path().join("empty_join")).unwrap();
    db.execute("CREATE TABLE el (id INTEGER PRIMARY KEY, k INTEGER)").unwrap();
    db.execute("CREATE TABLE zr (id INTEGER PRIMARY KEY, k INTEGER)").unwrap();
    db.execute("INSERT INTO zr VALUES (1, 0)").unwrap();

    // Empty left INNER JOIN non-empty right with dividing right key expression:
    // CROSS JOIN + WHERE evaluates 0 pairs and returns 0 rows without DivisionByZero.
    let cross_lr = data_rows(
        db.query("SELECT el.id, zr.id FROM el CROSS JOIN zr WHERE el.k = 1 / zr.k").unwrap(),
    );
    let hash_lr = data_rows(
        db.query("SELECT el.id, zr.id FROM el INNER JOIN zr ON el.k = 1 / zr.k").unwrap(),
    );
    assert_eq!(hash_lr, cross_lr);

    // Non-empty left LEFT JOIN empty right with dividing left key expression:
    // must preserve left rows padded with NULL without evaluating 1 / 0.
    let hash_rl_left =
        data_rows(db.query("SELECT zr.id, el.id FROM zr LEFT JOIN el ON 1 / zr.k = el.k").unwrap());
    assert_eq!(hash_rl_left, vec![vec![Value::Integer(1), Value::Null]]);

    // Multi-key empty-side join must behave identically.
    let hash_multi_empty = data_rows(
        db.query("SELECT el.id, zr.id FROM el RIGHT JOIN zr ON el.k = 1 / zr.k AND el.id = zr.id")
            .unwrap(),
    );
    assert_eq!(hash_multi_empty, vec![vec![Value::Null, Value::Integer(1)]]);

    // Mixed KeySource::Column + KeySource::Expr in multi-column hash join must match CROSS JOIN + WHERE.
    db.execute("CREATE TABLE ma (id INTEGER PRIMARY KEY, k TEXT)").unwrap();
    db.execute("CREATE TABLE mb (id INTEGER PRIMARY KEY, k TEXT)").unwrap();
    db.execute("INSERT INTO ma VALUES (1, 'p'), (2, 'q'), (3, 'p')").unwrap();
    db.execute("INSERT INTO mb VALUES (2, 'p'), (3, 'q'), (9, 'p')").unwrap();

    let mixed_hash = data_rows(
        db.query(
            "SELECT ma.id, mb.id FROM ma INNER JOIN mb ON ma.id + 1 = mb.id AND ma.k = mb.k ORDER BY ma.id",
        )
        .unwrap(),
    );
    let mixed_cross = data_rows(
        db.query(
            "SELECT ma.id, mb.id FROM ma CROSS JOIN mb WHERE ma.id + 1 = mb.id AND ma.k = mb.k ORDER BY ma.id",
        )
        .unwrap(),
    );
    assert_eq!(mixed_hash, mixed_cross);
    assert_eq!(
        mixed_hash,
        vec![
            vec![Value::Integer(1), Value::Integer(2)],
            vec![Value::Integer(2), Value::Integer(3)],
        ]
    );
}

#[test]
fn sql_parsers_bound_flat_operator_chains_and_edge_cases() {
    // 1. Legacy SQL parser: flat chain of > 256 ANDs must be bounded at parse time
    //    (cannot construct a 10,000-deep left-skewed AST that crashes on Drop).
    let mut legacy_sql = String::from("SELECT * FROM t WHERE ");
    for i in 0..500 {
        if i > 0 {
            legacy_sql.push_str(" AND ");
        }
        legacy_sql.push_str("a = 1");
    }
    let tokens =
        kleio::core::query::sql::tokenizer::Tokenizer::new(&legacy_sql).tokenize().unwrap();
    let parsed = kleio::core::query::sql::parser::SqlParser::new(tokens).parse();
    assert!(parsed.is_err(), "flat AND chain exceeding MAX_DEPTH must be rejected by SqlParser");

    // 2. V4 relational SQL parser: flat chains of AND / + / || / :: exceeding bound
    //    must be rejected cleanly instead of building deep trees that overflow eval_expr/Drop.
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path().join("chain_v4")).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)").unwrap();
    db.execute("INSERT INTO t VALUES (1)").unwrap();

    let mut v4_and = String::from("SELECT id FROM t WHERE ");
    let mut v4_add = String::from("SELECT ");
    for i in 0..200 {
        if i > 0 {
            v4_and.push_str(" AND ");
            v4_add.push_str(" + ");
        }
        v4_and.push_str("id = 1");
        v4_add.push('1');
    }
    v4_add.push_str(" FROM t");
    assert!(
        db.query(&v4_and).is_err(),
        "flat AND chain exceeding depth bound in relational expr parser must return Err"
    );
    assert!(
        db.query(&v4_add).is_err(),
        "flat + chain exceeding depth bound in relational expr parser must return Err"
    );

    // 3. SemanticEmbedder truncation (dimension < feature_count) and dimension == 0.
    use kleio::core::rag::embedder::{ContentFeatureExtractor, EmbeddingModel, SemanticEmbedder};
    moirai_executor::block_on(async {
        let truncated = SemanticEmbedder::with_extractor(3, ContentFeatureExtractor);
        let emb = truncated.embed("Hello world. Testing truncation!").await.unwrap();
        assert_eq!(emb.vector.len(), 3);
        let norm: f32 = emb.vector.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5);

        let zero_dim = SemanticEmbedder::new(0);
        let empty = zero_dim.embed("Hello world.").await.unwrap();
        assert!(empty.vector.is_empty());
    });

    // 4. Iterative 3VL short-circuiting and deep ExpressionEvaluator folding.
    use kleio::core::optimizer::rules::expression_evaluator::ExpressionEvaluator;
    use kleio::core::optimizer::OptimizationRule;
    use kleio::core::query::sql::ast::{
        AstExpressionValue, AstLiteralValue, Condition, ConditionTree,
    };

    let leaf = ConditionTree::Comparison(Condition {
        column: "x".into(),
        operator: "=".into(),
        value: AstExpressionValue::Literal(AstLiteralValue::Number("1".into())),
    });
    let mut tree = leaf.clone();
    for _ in 0..256 {
        tree = ConditionTree::Not(Box::new(tree));
    }
    let folded = ExpressionEvaluator.apply(&tree).unwrap();
    assert_eq!(folded, leaf, "256 nested NOTs must fold back to the original comparison");

    let mut odd_tree = leaf.clone();
    for _ in 0..255 {
        odd_tree = ConditionTree::Not(Box::new(odd_tree));
    }
    let folded_odd = ExpressionEvaluator.apply(&odd_tree).unwrap();
    assert_eq!(
        folded_odd,
        ConditionTree::Not(Box::new(leaf)),
        "255 nested NOTs must fold to a single NOT"
    );
}
