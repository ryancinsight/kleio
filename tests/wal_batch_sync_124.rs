//! Integration tests for issue #124: persistent WAL handle and decision-only fsync.

use kleio::{Connection, QueryResult, Value};

#[test]
fn explicit_v4_batch_commit_checkpoint_and_reopen_preserves_all_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("wal_batch_v4");

    {
        let mut conn = Connection::open_sql_transactional(&profile).expect("open v4");
        conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
            .expect("create table");
        conn.begin_transaction().expect("begin");
        for i in 0..500_i64 {
            conn.execute(&format!("INSERT INTO items (id, label) VALUES ({i}, 'row-{i}')"))
                .expect("insert");
        }
        conn.commit().expect("commit");
        conn.checkpoint().expect("checkpoint");
    }

    let mut reopened = Connection::open_sql_transactional(&profile).expect("reopen v4");
    let result =
        reopened.query("SELECT COUNT(*), MIN(id), MAX(id) FROM items").expect("aggregate query");
    let QueryResult::Data(data) = result else {
        panic!("expected Data, got {result:?}");
    };
    assert_eq!(data.rows.len(), 1);
    assert_eq!(
        data.rows[0].values,
        vec![Value::Integer(500), Value::Integer(0), Value::Integer(499)]
    );

    let point = reopened.query("SELECT label FROM items WHERE id = 499").expect("point query");
    let QueryResult::Data(point_data) = point else {
        panic!("expected Data, got {point:?}");
    };
    assert_eq!(point_data.rows[0].values, vec![Value::Text("row-499".into())]);
}
