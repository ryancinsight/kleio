use kleio::core::common::types::Decimal;
use kleio::{Connection, OxidbError, QueryResult, Value};

fn dec(s: &str) -> Decimal {
    Decimal::parse_literal(s).expect("valid decimal")
}

fn query_rows(conn: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    match conn.query(sql).expect("query failed") {
        QueryResult::Data(ds) => ds.rows.into_iter().map(|r| r.values).collect(),
        other => panic!("expected Data result for '{sql}', got {other:?}"),
    }
}

fn seed_pair(conn: &mut Connection) {
    conn.execute("CREATE TABLE dept (id INTEGER PRIMARY KEY, name TEXT)").expect("dept");
    conn.execute(
        "CREATE TABLE emp (id INTEGER PRIMARY KEY, name TEXT, deptid INTEGER, salary NUMERIC, bonus INTEGER, managerid INTEGER)",
    )
    .expect("emp");
    conn.execute("INSERT INTO dept VALUES (10, 'Eng'), (20, 'Sales'), (30, 'Legal')")
        .expect("insert dept");
    conn.execute(
        "INSERT INTO emp VALUES \
         (1, 'Alice', 10, 100.25, 10, NULL), \
         (2, 'Bob', 10, 200.50, NULL, 1), \
         (3, 'Carol', 20, 150.25, 20, 1), \
         (4, 'Dave', NULL, 50.00, 5, 2)",
    )
    .expect("insert emp");
}

#[test]
fn joins_inner_left_right_full_cross_and_self_join_match_oracle() {
    let dir_v4 = tempfile::tempdir().expect("tempdir");
    let mut conns = [
        Connection::open_in_memory().expect("legacy"),
        Connection::open_sql_transactional(dir_v4.path()).expect("v4"),
    ];
    for conn in &mut conns {
        seed_pair(conn);

        assert_eq!(
            query_rows(
                conn,
                "SELECT e.name, d.name FROM emp e INNER JOIN dept d ON e.deptid = d.id ORDER BY e.id",
            ),
            vec![
                vec![Value::Text("Alice".into()), Value::Text("Eng".into())],
                vec![Value::Text("Bob".into()), Value::Text("Eng".into())],
                vec![Value::Text("Carol".into()), Value::Text("Sales".into())],
            ]
        );

        assert_eq!(
            query_rows(
                conn,
                "SELECT e.name, d.name FROM emp e LEFT JOIN dept d ON e.deptid = d.id ORDER BY e.id",
            ),
            vec![
                vec![Value::Text("Alice".into()), Value::Text("Eng".into())],
                vec![Value::Text("Bob".into()), Value::Text("Eng".into())],
                vec![Value::Text("Carol".into()), Value::Text("Sales".into())],
                vec![Value::Text("Dave".into()), Value::Null],
            ]
        );

        assert_eq!(
            query_rows(
                conn,
                "SELECT e.name, d.name FROM emp e RIGHT OUTER JOIN dept d ON e.deptid = d.id ORDER BY d.id, e.id",
            ),
            vec![
                vec![Value::Text("Alice".into()), Value::Text("Eng".into())],
                vec![Value::Text("Bob".into()), Value::Text("Eng".into())],
                vec![Value::Text("Carol".into()), Value::Text("Sales".into())],
                vec![Value::Null, Value::Text("Legal".into())],
            ]
        );

        assert_eq!(
            query_rows(
                conn,
                "SELECT e.id, d.id FROM emp e FULL OUTER JOIN dept d ON e.deptid = d.id ORDER BY e.id NULLS LAST, d.id",
            ),
            vec![
                vec![Value::Integer(1), Value::Integer(10)],
                vec![Value::Integer(2), Value::Integer(10)],
                vec![Value::Integer(3), Value::Integer(20)],
                vec![Value::Integer(4), Value::Null],
                vec![Value::Null, Value::Integer(30)],
            ]
        );

        // Self-join with aliases
        assert_eq!(
            query_rows(
                conn,
                "SELECT e.name, m.name FROM emp e LEFT JOIN emp m ON e.managerid = m.id ORDER BY e.id",
            ),
            vec![
                vec![Value::Text("Alice".into()), Value::Null],
                vec![Value::Text("Bob".into()), Value::Text("Alice".into())],
                vec![Value::Text("Carol".into()), Value::Text("Alice".into())],
                vec![Value::Text("Dave".into()), Value::Text("Bob".into())],
            ]
        );

        // CROSS JOIN
        assert_eq!(
            query_rows(conn, "SELECT COUNT(*) FROM emp CROSS JOIN dept"),
            vec![vec![Value::Integer(12)]]
        );
    }
}

#[test]
fn aggregates_group_by_having_and_exact_decimal_sum_avg() {
    let dir_v4 = tempfile::tempdir().expect("tempdir");
    let mut conns = [
        Connection::open_in_memory().expect("legacy"),
        Connection::open_sql_transactional(dir_v4.path()).expect("v4"),
    ];
    for conn in &mut conns {
        seed_pair(conn);

        assert_eq!(
            query_rows(
                conn,
                "SELECT COUNT(*), COUNT(bonus), COUNT(DISTINCT deptid), SUM(salary), AVG(salary), MIN(salary), MAX(salary) FROM emp",
            ),
            vec![vec![
                Value::Integer(4),
                Value::Integer(3),
                Value::Integer(2),
                Value::Decimal(dec("501.00")),
                Value::Decimal(dec("125.250000")),
                Value::Decimal(dec("50.00")),
                Value::Decimal(dec("200.50")),
            ]]
        );

        // Empty-input aggregate semantics
        assert_eq!(
            query_rows(
                conn,
                "SELECT COUNT(*), COUNT(bonus), SUM(salary), AVG(salary), MIN(salary), MAX(salary) FROM emp WHERE id = 999",
            ),
            vec![vec![
                Value::Integer(0),
                Value::Integer(0),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
            ]]
        );
        assert_eq!(
            query_rows(conn, "SELECT deptid, COUNT(*) FROM emp WHERE id = 999 GROUP BY deptid",),
            Vec::<Vec<Value>>::new()
        );

        // GROUP BY with NULL group and HAVING filter
        assert_eq!(
            query_rows(
                conn,
                "SELECT deptid, COUNT(*), SUM(salary) FROM emp GROUP BY deptid ORDER BY deptid ASC",
            ),
            vec![
                vec![Value::Integer(10), Value::Integer(2), Value::Decimal(dec("300.75"))],
                vec![Value::Integer(20), Value::Integer(1), Value::Decimal(dec("150.25"))],
                vec![Value::Null, Value::Integer(1), Value::Decimal(dec("50.00"))],
            ]
        );
        assert_eq!(
            query_rows(
                conn,
                "SELECT deptid, COUNT(*) AS cnt FROM emp GROUP BY deptid HAVING COUNT(*) >= 2",
            ),
            vec![vec![Value::Integer(10), Value::Integer(2)]]
        );
    }
}

#[test]
fn order_by_nulls_pagination_distinct_and_wildcard_projections() {
    let dir_v4 = tempfile::tempdir().expect("tempdir");
    let mut conns = [
        Connection::open_in_memory().expect("legacy"),
        Connection::open_sql_transactional(dir_v4.path()).expect("v4"),
    ];
    for conn in &mut conns {
        seed_pair(conn);

        // PG defaults: ASC -> NULLS LAST, DESC -> NULLS FIRST
        assert_eq!(
            query_rows(conn, "SELECT id FROM emp ORDER BY bonus ASC, id ASC"),
            vec![
                vec![Value::Integer(4)],
                vec![Value::Integer(1)],
                vec![Value::Integer(3)],
                vec![Value::Integer(2)],
            ]
        );
        assert_eq!(
            query_rows(conn, "SELECT id FROM emp ORDER BY bonus DESC, id ASC"),
            vec![
                vec![Value::Integer(2)],
                vec![Value::Integer(3)],
                vec![Value::Integer(1)],
                vec![Value::Integer(4)],
            ]
        );
        assert_eq!(
            query_rows(conn, "SELECT id FROM emp ORDER BY bonus ASC NULLS FIRST LIMIT 2"),
            vec![vec![Value::Integer(2)], vec![Value::Integer(4)]]
        );
        assert_eq!(
            query_rows(conn, "SELECT id FROM emp ORDER BY id ASC LIMIT 2 OFFSET 1"),
            vec![vec![Value::Integer(2)], vec![Value::Integer(3)]]
        );
        assert_eq!(
            query_rows(conn, "SELECT DISTINCT deptid FROM emp ORDER BY deptid ASC"),
            vec![vec![Value::Integer(10)], vec![Value::Integer(20)], vec![Value::Null],]
        );
        assert_eq!(
            query_rows(
                conn,
                "SELECT d.*, e.name FROM dept d INNER JOIN emp e ON d.id = e.deptid WHERE e.id = 1"
            ),
            vec![vec![Value::Integer(10), Value::Text("Eng".into()), Value::Text("Alice".into())]]
        );
        assert_eq!(
            query_rows(conn, "SELECT *, name FROM dept WHERE id = 30"),
            vec![vec![
                Value::Integer(30),
                Value::Text("Legal".into()),
                Value::Text("Legal".into()),
            ]]
        );
        // Invalid qualified wildcard must still fail explicitly
        let err = conn.query("SELECT wrong.* FROM dept");
        assert!(
            matches!(err, Err(OxidbError::InvalidInput { .. })),
            "expected InvalidInput, got {err:?}"
        );
        // Negative LIMIT/OFFSET rejected
        assert!(matches!(
            conn.query("SELECT id FROM emp LIMIT -1"),
            Err(OxidbError::InvalidInput { .. })
        ));
    }
}
