//! Integration tests for Moirai parallel execution and zero-Tokio AsyncConnection (#194).

use kleio::core::scheduler::{Priority, Scheduler, TaskStatus};
use kleio::core::vector::similarity::{batch_similarity, SimilarityMetric};
use kleio::{AsyncConnection, Connection, OxidbError, QueryResult, Value};

#[test]
fn async_connection_runs_on_moirai_without_tokio() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("async_v4");

    moirai_executor::block_on(async {
        let conn = AsyncConnection::open_sql_transactional(&profile).expect("open async v4");
        conn.execute("CREATE TABLE events (id INTEGER PRIMARY KEY, score INTEGER, tag TEXT)")
            .await
            .expect("create");
        conn.begin_transaction().await.expect("begin");
        for i in 0..50_i64 {
            conn.execute_with_params(
                "INSERT INTO events (id, score, tag) VALUES ($1, $2, $3)",
                &[Value::Integer(i), Value::Integer(i * 10), Value::Text(format!("t{}", i % 3))],
            )
            .await
            .expect("insert");
        }
        conn.commit().await.expect("commit");

        let reader = conn.snapshot_reader().await.expect("snapshot reader");
        let snap_res =
            reader.query("SELECT COUNT(*) FROM events WHERE score >= 250").expect("snap");
        let QueryResult::Data(snap_data) = snap_res else {
            panic!("expected Data, got {snap_res:?}");
        };
        assert_eq!(snap_data.rows[0].values, vec![Value::Integer(25)]);
        drop(reader);

        let receipt = conn.checkpoint().await.expect("checkpoint");
        assert!(receipt.live_entries >= 50);
    });

    let mut reopened = Connection::open_sql_transactional(&profile).expect("reopen");
    let QueryResult::Data(data) = reopened
        .query("SELECT COUNT(*) FROM events WHERE tag = 't0' AND score >= 200")
        .expect("reopen query")
    else {
        panic!("expected Data");
    };
    assert_eq!(data.rows[0].values, vec![Value::Integer(10)]);
}

#[test]
fn parallel_v4_where_filter_preserves_order_and_three_valued_logic() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("parallel_where_v4");
    let mut conn = Connection::open_sql_transactional(&profile).expect("open v4");
    conn.execute("CREATE TABLE metrics (id INTEGER PRIMARY KEY, val INTEGER, note TEXT)")
        .expect("create");

    conn.begin_transaction().expect("begin");
    for i in 0..5_000_i64 {
        if i % 10 == 0 {
            conn.execute(&format!("INSERT INTO metrics (id, val, note) VALUES ({i}, NULL, 'nil')"))
                .expect("insert null");
        } else {
            conn.execute(&format!(
                "INSERT INTO metrics (id, val, note) VALUES ({i}, {}, 'ok')",
                i * 2
            ))
            .expect("insert val");
        }
    }
    conn.commit().expect("commit");

    let QueryResult::Data(data) = conn
        .query("SELECT id FROM metrics WHERE val >= 5000 AND note = 'ok' ORDER BY id ASC")
        .expect("parallel filter query")
    else {
        panic!("expected Data");
    };
    let expected: Vec<i64> = (2_500..5_000).filter(|i| i % 10 != 0).collect();
    let actual: Vec<i64> = data
        .rows
        .iter()
        .map(|row| match &row.values[0] {
            Value::Integer(v) => *v,
            other => panic!("expected Integer, got {other:?}"),
        })
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn batch_similarity_matches_scalar_metrics_and_propagates_errors() {
    let dim = 32;
    let query: Vec<f32> = (0..dim).map(|i| (i as f32 + 1.0) * 0.1).collect();
    let candidates: Vec<Vec<f32>> = (0..2_048)
        .map(|r| (0..dim).map(|i| ((r * 7 + i * 13) % 97) as f32 * 0.05 + 0.1).collect())
        .collect();

    for metric in
        [SimilarityMetric::Cosine, SimilarityMetric::DotProduct, SimilarityMetric::Euclidean]
    {
        let got = batch_similarity(metric, &query, &candidates).expect("batch similarity");
        assert_eq!(got.len(), candidates.len());
        for (idx, (score, cand)) in got.iter().zip(&candidates).enumerate() {
            let expected = metric.calculate(&query, cand).expect("scalar similarity");
            assert!(
                (*score - expected).abs() <= 1e-6,
                "metric {metric:?} mismatch at {idx}: {score} vs {expected}"
            );
        }
    }

    let bad = vec![vec![1.0_f32; dim], vec![1.0_f32; dim + 1]];
    let err = batch_similarity(SimilarityMetric::Cosine, &query, &bad)
        .expect_err("dimension mismatch must error");
    assert!(matches!(err, OxidbError::VectorDimensionMismatch { dim1: 32, dim2: 33 }));
}

#[test]
fn scheduler_executes_sync_and_async_tasks_on_moirai() {
    let scheduler = Scheduler::new();

    let val = scheduler
        .run_task("compute", Priority::High, || Ok(40_i64 + 2))
        .expect("run_task should succeed");
    assert_eq!(val, 42);

    let async_val = scheduler
        .run_async_task("async-compute", Priority::Normal, async { Ok("moirai".to_owned()) })
        .expect("run_async_task should succeed");
    assert_eq!(async_val, "moirai");

    let err = scheduler
        .run_task::<_, ()>("failing", Priority::Low, || Err("boom".to_owned()))
        .expect_err("failing task should return Err");
    assert_eq!(err, "boom");

    let stats = scheduler.get_stats().expect("stats");
    assert_eq!(stats.total_tasks, 3);
    assert_eq!(stats.completed_tasks, 2);
    assert_eq!(stats.failed_tasks, 1);
    assert_eq!(stats.running_tasks, 0);
    let failed = scheduler.get_tasks_by_status(TaskStatus::Failed(String::new())).expect("failed");
    assert_eq!(failed.len(), 1);
}

#[test]
fn async_snapshot_reader_isolates_reads_while_writer_commits_on_moirai() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("async_snap_v4");

    moirai_executor::block_on(async {
        let conn = AsyncConnection::open_sql_transactional(&profile).expect("open async v4");
        conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, qty INTEGER NOT NULL)")
            .await
            .expect("create");
        conn.execute("INSERT INTO items (id, qty) VALUES (1, 10), (2, 20)").await.expect("seed");

        let reader = conn.async_snapshot_reader().await.expect("async snapshot reader");

        // Writer commits a new row and updates an existing row after snapshot capture.
        conn.execute("INSERT INTO items (id, qty) VALUES (3, 30)").await.expect("insert 3");
        conn.execute("UPDATE items SET qty = 99 WHERE id = 1").await.expect("update 1");

        // Frozen AsyncSnapshotReader still observes the pre-mutation state on Moirai.
        let snap_res = reader
            .query_with_params("SELECT SUM(qty) FROM items WHERE id <= $1", &[Value::Integer(10)])
            .await
            .expect("snapshot query");
        let QueryResult::Data(snap_data) = snap_res else {
            panic!("expected Data, got {snap_res:?}");
        };
        assert_eq!(snap_data.rows[0].values, vec![Value::Integer(30)]);

        // Writer connection sees the newly committed state.
        let live_res = conn.query("SELECT SUM(qty) FROM items").await.expect("live query");
        let QueryResult::Data(live_data) = live_res else {
            panic!("expected Data, got {live_res:?}");
        };
        assert_eq!(live_data.rows[0].values, vec![Value::Integer(149)]);
    });
}
