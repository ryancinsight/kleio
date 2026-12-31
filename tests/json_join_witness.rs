use kleio::{Connection, QueryResult, Value};

fn query_rows(connection: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Data(data) = connection.query(sql).expect(sql) else {
        panic!("expected row results: {sql}");
    };
    data.rows.into_iter().map(|row| row.values).collect()
}

#[test]
fn signed_zero_json_equijoin_agrees_with_nested_predicate() {
    let dir = tempfile::tempdir().unwrap();
    let mut connection = Connection::open_sql_transactional(dir.path().join("json")).unwrap();
    connection.execute("CREATE TABLE l (lid INTEGER PRIMARY KEY, k JSONB)").unwrap();
    connection.execute("CREATE TABLE r (rid INTEGER PRIMARY KEY, k JSONB)").unwrap();
    connection
        .execute("INSERT INTO l VALUES (1, '{\"a\":[0.0]}'), (2, '{\"a\":[1.0]}'), (3, NULL)")
        .unwrap();
    connection
        .execute("INSERT INTO r VALUES (10, '{\"a\":[-0.0]}'), (20, '{\"a\":[1.0]}'), (30, NULL)")
        .unwrap();
    let positive: serde_json::Value = serde_json::from_str(r#"{"a":[0.0]}"#).unwrap();
    let negative: serde_json::Value = serde_json::from_str(r#"{"a":[-0.0]}"#).unwrap();
    let mut expected = vec![];
    if positive == negative {
        expected.push(vec![Value::Integer(1), Value::Integer(10)]);
    }
    expected.push(vec![Value::Integer(2), Value::Integer(20)]);
    let nested = query_rows(
        &mut connection,
        "SELECT l.lid, r.rid FROM l JOIN r ON l.k = r.k OR FALSE ORDER BY l.lid",
    );
    let hash = query_rows(
        &mut connection,
        "SELECT l.lid, r.rid FROM l JOIN r ON l.k = r.k ORDER BY l.lid",
    );
    let using =
        query_rows(&mut connection, "SELECT l.lid, r.rid FROM l JOIN r USING (k) ORDER BY l.lid");
    let natural =
        query_rows(&mut connection, "SELECT l.lid, r.rid FROM l NATURAL JOIN r ORDER BY l.lid");
    eprintln!("nested={nested:?} hash={hash:?} using={using:?} natural={natural:?}");
    assert_eq!(nested, expected);
    assert_eq!(hash, expected);
    assert_eq!(using, expected);
    assert_eq!(natural, expected);
}

#[test]
fn json_join_canonical_object_keys_and_owned_expressions() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open_sql_transactional(dir.path().join("keys")).unwrap();
    conn.execute("CREATE TABLE l (lid INTEGER PRIMARY KEY, k JSONB)").unwrap();
    conn.execute("CREATE TABLE r (rid INTEGER PRIMARY KEY, k JSONB)").unwrap();
    conn.execute(r#"INSERT INTO l VALUES (1, '{"z":0,"a":[1,2]}'), (2, '[1]'), (3, NULL)"#)
        .unwrap();
    conn.execute(r#"INSERT INTO r VALUES (10, '{"a":[1,2],"z":0}'), (11, '{"z":0,"a":[1,2]}'), (20, '[1.0]'), (30, NULL)"#).unwrap();
    let matched = vec![
        vec![Value::Integer(1), Value::Integer(10)],
        vec![Value::Integer(1), Value::Integer(11)],
    ];
    for predicate in [
        "l.k = r.k",
        "CAST(l.k AS JSONB) = r.k",
        "l.k = CAST(r.k AS JSONB)",
        "CAST(l.k AS JSONB) = CAST(r.k AS JSONB)",
        "l.k = r.k OR FALSE",
    ] {
        assert_eq!(
            query_rows(
                &mut conn,
                &format!("SELECT l.lid, r.rid FROM l JOIN r ON {predicate} ORDER BY l.lid, r.rid")
            ),
            matched,
            "{predicate}"
        );
    }
    for kind in ["LEFT", "RIGHT", "FULL"] {
        let result = query_rows(
            &mut conn,
            &format!("SELECT l.lid, r.rid FROM l {kind} JOIN r ON l.k = r.k"),
        );
        assert!(matched.iter().all(|row| result.contains(row)));
        assert!(!result.contains(&vec![Value::Integer(2), Value::Integer(20)]));
        assert!(!result.contains(&vec![Value::Integer(3), Value::Integer(30)]));
        if kind != "RIGHT" {
            assert!(result.contains(&vec![Value::Integer(2), Value::Null]));
            assert!(result.contains(&vec![Value::Integer(3), Value::Null]));
        }
        if kind != "LEFT" {
            assert!(result.contains(&vec![Value::Null, Value::Integer(20)]));
            assert!(result.contains(&vec![Value::Null, Value::Integer(30)]));
        }
        assert_eq!(result.len(), if kind == "FULL" { 6 } else { 4 });
    }
}
