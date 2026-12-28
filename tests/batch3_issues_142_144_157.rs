use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kleio::core::common::types::Decimal;
use kleio::core::execution::operators::aggregate::{AggregateOperator, AggregateSpec};
use kleio::core::execution::operators::filter::FilterOperator;
use kleio::core::execution::operators::nested_loop_join::NestedLoopJoinOperator;
use kleio::core::execution::{ExecutionOperator, Tuple};
use kleio::core::graph::storage::InMemoryGraphStore;
use kleio::core::graph::types::{GraphData, Relationship};
use kleio::core::graph::{
    GraphOperations, GraphQuery, GraphTransaction, TraversalDirection, TraversalStrategy,
};
use kleio::core::indexing::btree::tree::BPlusTreeIndex;
use kleio::core::optimizer::rule::OptimizationRule;
use kleio::core::optimizer::rules::{apply_noop_filter_removal_rule, ExpressionEvaluator};
use kleio::core::optimizer::{Expression, JoinPredicate, Optimizer, QueryPlanNode};
use kleio::core::query::sql::ast::{
    AggregateFunction, AstExpressionValue, AstLiteralValue, Condition, ConditionTree,
    DeleteStatement, Statement,
};
use kleio::core::rag::document::{Document, Embedding};
use kleio::core::rag::embedder::EmbeddingModel;
use kleio::core::rag::graphrag::{
    GraphRAGContext, GraphRAGEngine, GraphRAGResult, KnowledgeNode, ReasoningPath,
};
use kleio::core::rag::hybrid::{HybridRAGConfig, HybridRAGEngine};
use kleio::core::rag::retriever::{Retriever, SimilarityMetric};
use kleio::core::types::{DataType, JsonValue, OrderedFloat};
use kleio::core::vector::storage::{InMemoryVectorStore, VectorEntry};
use kleio::core::vector::{VectorFactory, VectorTransactionManager};
use kleio::{Connection, OxidbError, Value};
use serde_json::json;

struct StaticOperator(Vec<Tuple>);
impl ExecutionOperator for StaticOperator {
    fn execute(
        &mut self,
    ) -> Result<Box<dyn Iterator<Item = Result<Tuple, OxidbError>> + Send + Sync>, OxidbError> {
        Ok(Box::new(self.0.clone().into_iter().map(Ok)))
    }
}

fn cmp_expr(left: Expression, op: &str, right: Expression) -> Expression {
    Expression::CompareOp { left: Box::new(left), op: op.into(), right: Box::new(right) }
}

fn table_scan() -> Box<QueryPlanNode> {
    Box::new(QueryPlanNode::TableScan { table_name: "t".into(), alias: None })
}

#[test]
fn issue_142_value_i64_f64_boundary_ordering() {
    let two_pow_63 = 9_223_372_036_854_775_808.0_f64;
    let below_two_pow_63 = 9_223_372_036_854_774_784.0_f64;
    let neg_two_pow_63 = -9_223_372_036_854_775_808.0_f64;
    let cases = [
        (Value::Integer(i64::MAX), Value::Float(two_pow_63), Ordering::Less),
        (Value::Float(two_pow_63), Value::Integer(i64::MAX), Ordering::Greater),
        (Value::Integer(i64::MAX), Value::Float(below_two_pow_63), Ordering::Greater),
        (Value::Integer(i64::MIN), Value::Float(neg_two_pow_63), Ordering::Less),
        (Value::Integer(i64::MIN), Value::Float(neg_two_pow_63 - 2048.0), Ordering::Greater),
        (Value::Integer((1_i64 << 53) + 1), Value::Float((1_i64 << 53) as f64), Ordering::Greater),
        (Value::Float((1_i64 << 53) as f64), Value::Integer((1_i64 << 53) + 1), Ordering::Less),
    ];
    for (a, b, expected) in cases {
        assert_eq!(a.partial_cmp(&b), Some(expected), "{a:?} vs {b:?}");
    }
}

#[test]
fn issue_142_filter_exact_ordering_and_cross_type_ne() {
    let mut op = FilterOperator::new(
        Box::new(StaticOperator(vec![vec![DataType::Integer((1_i64 << 53) + 1)]])),
        cmp_expr(
            Expression::Column("0".into()),
            ">",
            Expression::Literal(DataType::Float(OrderedFloat((1_i64 << 53) as f64))),
        ),
    );
    assert_eq!(op.execute().unwrap().collect::<Result<Vec<_>, _>>().unwrap().len(), 1);

    let mut eq_max = FilterOperator::new(
        Box::new(StaticOperator(vec![vec![DataType::Integer(i64::MAX)]])),
        cmp_expr(
            Expression::Column("0".into()),
            "<",
            Expression::Literal(DataType::Float(OrderedFloat(9_223_372_036_854_775_808.0))),
        ),
    );
    assert_eq!(eq_max.execute().unwrap().collect::<Result<Vec<_>, _>>().unwrap().len(), 1);

    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute("CREATE TABLE people (id INTEGER PRIMARY KEY, age INTEGER)").unwrap();
    assert!(conn.query("SELECT * FROM people WHERE missing = 1").is_err());
    assert!(conn.execute("UPDATE people SET age = 1 WHERE missing = 1").is_err());
    assert!(conn.execute("DELETE FROM people WHERE missing = 1").is_err());
    conn.execute("INSERT INTO people VALUES (1, 30)").unwrap();
    assert!(matches!(
        conn.query("SELECT * FROM people WHERE age != 'abc'"),
        Err(OxidbError::Type(_))
    ));
    assert!(matches!(
        conn.query("SELECT * FROM people WHERE age = 'abc'"),
        Err(OxidbError::Type(_))
    ));
}

#[test]
fn issue_142_sql_rejects_out_of_range_int_and_invalid_optimizer_number() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute("CREATE TABLE nums (id INTEGER PRIMARY KEY, v INTEGER)").unwrap();
    for bad in [
        "INSERT INTO nums VALUES (1, 9223372036854775808)",
        "INSERT INTO nums VALUES (2, -9223372036854775809)",
        "INSERT INTO nums VALUES (3, 1e500)",
        "SELECT * FROM nums WHERE id = 9223372036854775808",
    ] {
        assert!(conn.execute(bad).is_err(), "expected error for: {bad}");
    }
    let stmt = Statement::Delete(DeleteStatement {
        table_name: "nums".into(),
        condition: Some(ConditionTree::Comparison(Condition {
            column: "v".into(),
            operator: "=".into(),
            value: AstExpressionValue::Literal(AstLiteralValue::Number("not_a_number".into())),
        })),
    });
    assert!(Optimizer::new().build_initial_plan(&stmt).is_err());
}

#[test]
fn issue_142_json_value_ord_matches_eq() {
    assert_ne!(JsonValue(json!(1)), JsonValue(json!(1.0)));
    assert_ne!(JsonValue(json!(1)).cmp(&JsonValue(json!(1.0))), Ordering::Equal);
    assert_eq!(
        JsonValue(json!(9_007_199_254_740_992_u64))
            .cmp(&JsonValue(json!(9_007_199_254_740_993_u64))),
        Ordering::Less
    );
    let samples = [
        JsonValue(json!(-1)),
        JsonValue(json!(0)),
        JsonValue(json!(1)),
        JsonValue(json!(1.0)),
        JsonValue(json!(1.5)),
        JsonValue(json!(2)),
        JsonValue(json!(i64::MAX)),
        JsonValue(json!(9_223_372_036_854_775_808.0_f64)),
        JsonValue(json!(u64::MAX)),
    ];
    for a in &samples {
        for b in &samples {
            assert_eq!(a.cmp(b) == Ordering::Equal, a == b, "{a:?} vs {b:?}");
            assert_eq!(a.cmp(b), b.cmp(a).reverse(), "{a:?} vs {b:?}");
        }
    }
}

#[test]
fn issue_144_connection_execute_update_and_performance_report() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.enable_performance_monitoring();
    conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    conn.execute("INSERT INTO items VALUES (1, 'a')").unwrap();
    assert!(conn.execute_update("SELECT * FROM items").is_err());
    assert_eq!(conn.execute_update("VACUUM").unwrap(), 0);
    conn.execute_with_params("SELECT * FROM items WHERE id = ?", &[Value::Integer(1)]).unwrap();
    let report = conn.get_performance_report().unwrap();
    assert!(!report.contains("Total Queries: 0"), "expected recorded queries in:\n{report}");
}

#[test]
fn issue_144_aggregate_sum_null_overflow_and_decimal() {
    let run_sum = |rows: Vec<Tuple>| -> Result<DataType, OxidbError> {
        let spec =
            AggregateSpec { function: AggregateFunction::Sum, column_index: Some(0), alias: None };
        let mut op = AggregateOperator::new(Box::new(StaticOperator(rows)), vec![spec], vec![]);
        Ok(op.execute()?.collect::<Result<Vec<_>, _>>()?[0][0].clone())
    };
    assert_eq!(run_sum(vec![]).unwrap(), DataType::Null);
    assert_eq!(run_sum(vec![vec![DataType::Null], vec![DataType::Null]]).unwrap(), DataType::Null);
    assert!(run_sum(vec![vec![DataType::Integer(i64::MAX)], vec![DataType::Integer(1)]]).is_err());
    assert_eq!(
        run_sum(vec![vec![DataType::Integer(1)], vec![DataType::Float(OrderedFloat(0.0))]])
            .unwrap(),
        DataType::Float(OrderedFloat(1.0))
    );
    let d1 = Decimal::parse_literal("1.25").unwrap();
    let d2 = Decimal::parse_literal("2.5").unwrap();
    assert_eq!(
        run_sum(vec![vec![DataType::Decimal(d1)], vec![DataType::Decimal(d2)]]).unwrap(),
        DataType::Decimal(Decimal::parse_literal("3.75").unwrap())
    );
    assert!(run_sum(vec![vec![DataType::Integer(0)], vec![DataType::Decimal(d1)]]).is_err());
}

#[test]
fn issue_144_nested_loop_join_skips_null_matches() {
    let rows = vec![vec![DataType::Null], vec![DataType::Integer(1)]];
    let mut join = NestedLoopJoinOperator::new(
        Box::new(StaticOperator(rows.clone())),
        Box::new(StaticOperator(rows)),
        Some(JoinPredicate { left_column: "0".into(), right_column: "0".into() }),
    );
    let out: Vec<Tuple> = join.execute().unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(out, vec![vec![DataType::Integer(1), DataType::Integer(1)]]);
}

#[test]
fn issue_144_optimizer_rules_do_not_fold_unsound_predicates() {
    let eval = ExpressionEvaluator;
    let cases = [
        ("col", "=", AstExpressionValue::ColumnIdentifier("col".into())),
        ("true", "=", AstExpressionValue::Literal(AstLiteralValue::Boolean(true))),
        ("null_column", "IS NULL", AstExpressionValue::Literal(AstLiteralValue::Null)),
        ("non_null_column", "IS NOT NULL", AstExpressionValue::Literal(AstLiteralValue::Null)),
    ];
    for (col, op, val) in cases {
        let tree = ConditionTree::Comparison(Condition {
            column: col.into(),
            operator: op.into(),
            value: val,
        });
        assert_eq!(eval.apply(&tree).unwrap(), tree);
    }
    let one = Expression::Literal(DataType::Integer(1));
    let null = Expression::Literal(DataType::Null);
    let removed = apply_noop_filter_removal_rule(QueryPlanNode::Filter {
        input: table_scan(),
        predicate: cmp_expr(one.clone(), "=", one.clone()),
    });
    assert!(matches!(removed, QueryPlanNode::TableScan { .. }));
    let kept_null = apply_noop_filter_removal_rule(QueryPlanNode::Filter {
        input: table_scan(),
        predicate: cmp_expr(null.clone(), "=", null.clone()),
    });
    assert!(matches!(kept_null, QueryPlanNode::Filter { .. }));
    let kept_not_null = apply_noop_filter_removal_rule(QueryPlanNode::Filter {
        input: table_scan(),
        predicate: Expression::UnaryOp {
            op: "NOT".into(),
            expr: Box::new(cmp_expr(null, "=", one)),
        },
    });
    assert!(matches!(kept_not_null, QueryPlanNode::Filter { .. }));
}

#[test]
fn issue_144_graph_transaction_tombstones_and_staged_traversals() {
    let mut g = InMemoryGraphStore::new();
    let n1 = g
        .add_node(GraphData::new("user".into()).with_property("k".into(), Value::Integer(1)))
        .unwrap();
    let n2 = g.add_node(GraphData::new("user".into())).unwrap();
    let knows = Relationship::new("KNOWS".into());
    let e1 = g.add_edge(n1, n2, knows.clone(), None).unwrap();

    g.begin_transaction().unwrap();
    assert!(g.remove_node(n1).unwrap());
    assert!(g.get_node(n1).unwrap().is_none() && g.get_edge(e1).unwrap().is_none());
    assert!(g.find_nodes_by_property("k", &Value::Integer(1)).unwrap().is_empty());
    assert!(g.get_neighbors(n2, TraversalDirection::Both).unwrap().is_empty());
    assert_eq!(g.find_shortest_path(n1, n1).unwrap(), None);
    assert!(g.traverse(n1, TraversalStrategy::BreadthFirst, Some(2)).unwrap().is_empty());
    assert_eq!(g.count_nodes_with_relationship(&knows, TraversalDirection::Both).unwrap(), 0);
    assert!(g.add_edge(n1, n2, Relationship::new("BAD".into()), None).is_err());
    g.rollback_transaction().unwrap();
    assert!(g.get_node(n1).unwrap().is_some() && g.get_edge(e1).unwrap().is_some());

    g.begin_transaction().unwrap();
    let n3 = g.add_node(GraphData::new("user".into())).unwrap();
    g.add_edge(n2, n3, knows, None).unwrap();
    assert_eq!(g.get_neighbors(n2, TraversalDirection::Outgoing).unwrap(), vec![n3]);
    assert_eq!(g.find_shortest_path(n1, n3).unwrap(), Some(vec![n1, n2, n3]));
    assert!(g.traverse(n1, TraversalStrategy::BreadthFirst, Some(3)).unwrap().contains(&n3));
    g.rollback_transaction().unwrap();
    assert!(g.get_node(n3).unwrap().is_none());
    assert!(g.get_neighbors(n2, TraversalDirection::Outgoing).unwrap().is_empty());

    g.begin_transaction().unwrap();
    assert!(g.remove_edge(e1).unwrap());
    g.commit_transaction().unwrap();
    assert!(g.get_edge(e1).unwrap().is_none());
    assert!(g.get_neighbors(n1, TraversalDirection::Both).unwrap().is_empty());
}

#[test]
fn issue_144_vector_transaction_isolation_prevents_lost_update() {
    let mgr = VectorTransactionManager::new(Box::new(InMemoryVectorStore::new()));
    let entry = |id: &str, v: [f32; 2]| {
        VectorEntry::new(id.into(), VectorFactory::create_vector(2, v.to_vec()).unwrap())
    };
    let (tx1, tx2) = (mgr.begin_transaction().unwrap(), mgr.begin_transaction().unwrap());
    mgr.transactional_store(tx1, entry("k", [1.0, 0.0])).unwrap();
    assert!(matches!(
        mgr.transactional_store(tx2, entry("k", [0.0, 1.0])),
        Err(OxidbError::LockConflict { .. })
    ));
    assert!(matches!(mgr.transactional_delete(tx2, "k"), Err(OxidbError::LockConflict { .. })));

    mgr.transactional_store(tx2, entry("other", [0.5, 0.5])).unwrap();
    mgr.commit_transaction(tx2).unwrap();
    mgr.rollback_transaction(tx1).unwrap();
    assert!(mgr.retrieve("k").unwrap().is_none() && mgr.retrieve("other").unwrap().is_some());

    let tx3 = mgr.begin_transaction().unwrap();
    mgr.transactional_store(tx3, entry("k", [0.0, 1.0])).unwrap();
    mgr.commit_transaction(tx3).unwrap();
    assert_eq!(mgr.retrieve("k").unwrap().unwrap().vector.data, vec![0.0, 1.0]);
}

struct ConstEmbedder(Vec<f32>);
#[async_trait]
impl EmbeddingModel for ConstEmbedder {
    async fn embed(&self, _text: &str) -> Result<Embedding, OxidbError> {
        Ok(Embedding { vector: self.0.clone() })
    }
    async fn embed_document(&self, _doc: &Document) -> Result<Embedding, OxidbError> {
        Ok(Embedding { vector: self.0.clone() })
    }
    fn embedding_dimension(&self) -> usize {
        self.0.len()
    }
}

struct StaticRetriever(Vec<Document>);
#[async_trait]
impl Retriever for StaticRetriever {
    async fn retrieve(
        &self,
        _q: &Embedding,
        _k: usize,
        _m: SimilarityMetric,
    ) -> Result<Vec<Document>, OxidbError> {
        Ok(self.0.clone())
    }
}

struct SpyGraphEngine {
    seen: Arc<Mutex<Vec<usize>>>,
    docs: Vec<KnowledgeNode>,
    paths: Vec<ReasoningPath>,
    scores: Vec<f64>,
}
#[async_trait]
impl GraphRAGEngine for SpyGraphEngine {
    async fn add_document(&mut self, _doc: &Document) -> Result<u64, OxidbError> {
        Ok(0)
    }
    async fn add_relationship(
        &mut self,
        _s: u64,
        _t: u64,
        _r: &str,
        _w: f64,
    ) -> Result<(), OxidbError> {
        Ok(())
    }
    async fn query(&self, ctx: &GraphRAGContext) -> Result<GraphRAGResult, OxidbError> {
        self.seen.lock().unwrap().push(ctx.max_results);
        Ok(GraphRAGResult {
            documents: self.docs.clone(),
            reasoning_paths: self.paths.clone(),
            scores: self.scores.clone(),
            metadata: HashMap::new(),
        })
    }
    async fn update_embeddings(&mut self, _id: u64) -> Result<(), OxidbError> {
        Ok(())
    }
    async fn get_reasoning_paths(
        &self,
        _s: u64,
        _t: u64,
        _d: usize,
    ) -> Result<Vec<ReasoningPath>, OxidbError> {
        Ok(vec![])
    }
    async fn clear(&mut self) -> Result<(), OxidbError> {
        Ok(())
    }
}

#[test]
fn issue_144_rag_hybrid_respects_config_scores_and_paths() {
    moirai_executor::block_on(async {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let node = |id, content: &str, v: Vec<f32>| KnowledgeNode {
            id,
            node_type: "doc".into(),
            content: content.into(),
            embedding: Some(Embedding { vector: v }),
            metadata: HashMap::new(),
        };
        let graph = Arc::new(SpyGraphEngine {
            seen: seen.clone(),
            docs: vec![node(10, "g10", vec![1.0, 0.0]), node(20, "g20", vec![0.0, 1.0])],
            paths: vec![
                ReasoningPath {
                    nodes: vec![1, 10],
                    edges: vec![],
                    score: 0.9,
                    description: "p10".into(),
                },
                ReasoningPath {
                    nodes: vec![2, 20],
                    edges: vec![],
                    score: 0.5,
                    description: "p20".into(),
                },
            ],
            scores: vec![0.8, 0.7],
        });
        let retriever = Arc::new(StaticRetriever(vec![
            Document::new("v_low".into(), "low".into())
                .with_embedding(Embedding { vector: vec![0.0, 1.0] }),
            Document::new("v_hi".into(), "hi".into())
                .with_embedding(Embedding { vector: vec![1.0, 0.0] }),
        ]));
        let mut engine = HybridRAGEngine::new(
            retriever,
            graph,
            Arc::new(ConstEmbedder(vec![1.0, 0.0])),
            HybridRAGConfig {
                max_vector_results: 15,
                max_graph_depth: 2,
                min_similarity: 0.5,
                enable_graph_expansion: true,
                enable_vector_filtering: true,
                ..HybridRAGConfig::default()
            },
        );
        let results = engine.query("q", None).await.unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![15]);
        let ids: Vec<_> = results.iter().map(|r| r.document.id.as_str()).collect();
        assert!(
            ids.contains(&"v_hi")
                && ids.contains(&"10")
                && !ids.contains(&"v_low")
                && !ids.contains(&"20")
        );
        assert!(
            (results.iter().find(|r| r.document.id == "v_hi").unwrap().vector_score.unwrap() - 1.0)
                .abs()
                < 1e-5
        );
        let g10 = results.iter().find(|r| r.document.id == "10").unwrap();
        assert_eq!(g10.graph_path.as_deref(), Some(&["1".to_string(), "10".to_string()][..]));
        assert!(!g10.related_entities.contains(&"g20".to_string()));

        let mut cfg = engine.config().clone();
        cfg.enable_graph_expansion = false;
        cfg.enable_vector_filtering = false;
        engine.set_config(cfg.clone());
        let vec_only = engine.query("q", None).await.unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(vec_only.len(), 1);
        cfg.enable_graph_expansion = true;
        engine.set_config(cfg);
        assert!(engine.query("q", None).await.unwrap().iter().any(|r| r.document.id == "20"));
    });
}

#[test]
fn issue_157_btree_lookup_separator_and_multi_level_splits() {
    let dir = tempfile::tempdir().unwrap();
    let mut tree = BPlusTreeIndex::new("t".into(), dir.path().join("idx.bt"), 4).unwrap();
    let keys: Vec<u32> = (0..100).collect();
    for &k in &keys {
        tree.insert(k.to_be_bytes().to_vec(), format!("pk_{k}").into_bytes()).unwrap();
    }
    for &k in &keys {
        assert_eq!(
            tree.find_primary_keys(&k.to_be_bytes().to_vec()).unwrap(),
            Some(vec![format!("pk_{k}").into_bytes()])
        );
    }
    for &k in keys.iter().step_by(2) {
        assert!(tree.delete(&k.to_be_bytes().to_vec(), None).unwrap());
    }
    for &k in &keys {
        let expected = if k % 2 == 0 { None } else { Some(vec![format!("pk_{k}").into_bytes()]) };
        assert_eq!(tree.find_primary_keys(&k.to_be_bytes().to_vec()).unwrap(), expected);
    }
}
