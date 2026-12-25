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

#[test]
fn scalar_expressions_functions_casts_and_decimal_arithmetic() {
    let dir_v4 = tempfile::tempdir().expect("tempdir");
    let mut conns = [
        Connection::open_in_memory().expect("legacy"),
        Connection::open_sql_transactional(dir_v4.path()).expect("v4"),
    ];
    for conn in &mut conns {
        // FROM-less SELECT with arithmetic, CASE, COALESCE, NULLIF, CAST/::, concat
        assert_eq!(
            query_rows(
                conn,
                "SELECT 1 + 2 * 3, 1.25 + 2.50, 10.00 / 4, 10 % 3, 'hi' || ' ' || 'sql'",
            ),
            vec![vec![
                Value::Integer(7),
                Value::Decimal(dec("3.75")),
                Value::Decimal(dec("2.500000")),
                Value::Integer(1),
                Value::Text("hi sql".into()),
            ]]
        );

        assert_eq!(
            query_rows(
                conn,
                "SELECT COALESCE(NULL, NULL, 'fallback'), NULLIF(5, 5), NULLIF(5, 6), \
                 CASE WHEN 2 > 3 THEN 'no' WHEN 2 = 2 THEN 'yes' ELSE 'other' END, \
                 CASE 1 WHEN 2 THEN 'two' ELSE 'one' END",
            ),
            vec![vec![
                Value::Text("fallback".into()),
                Value::Null,
                Value::Integer(5),
                Value::Text("yes".into()),
                Value::Text("one".into()),
            ]]
        );

        assert_eq!(
            query_rows(
                conn,
                "SELECT CAST('42' AS INTEGER), '3.50'::NUMERIC, CAST(123 AS TEXT), \
                 LOWER('AbC'), UPPER('aBc'), LENGTH('hello'), SUBSTRING('abcdef', 2, 3), \
                 TRIM('  hi  '), CONCAT('a', NULL, 'b'), REPLACE('a-b-c', '-', '_'), \
                 POSITION('bc' IN 'abcd'), LEFT('abcdef', 2), RIGHT('abcdef', 2)",
            ),
            vec![vec![
                Value::Integer(42),
                Value::Decimal(dec("3.50")),
                Value::Text("123".into()),
                Value::Text("abc".into()),
                Value::Text("ABC".into()),
                Value::Integer(5),
                Value::Text("bcd".into()),
                Value::Text("hi".into()),
                Value::Text("ab".into()),
                Value::Text("a_b_c".into()),
                Value::Integer(2),
                Value::Text("ab".into()),
                Value::Text("ef".into()),
            ]]
        );

        assert_eq!(
            query_rows(conn, "SELECT ABS(-5), ABS(-1.25), ROUND(1.235, 2), FLOOR(2.9), CEIL(2.1)",),
            vec![vec![
                Value::Integer(5),
                Value::Decimal(dec("1.25")),
                Value::Decimal(dec("1.24")),
                Value::Decimal(dec("2")),
                Value::Decimal(dec("3")),
            ]]
        );

        assert!(matches!(conn.query("SELECT 1 / 0"), Err(OxidbError::Execution(_))));
    }
}

#[test]
fn ctes_recursive_cte_and_set_operations_match_oracle() {
    let dir_v4 = tempfile::tempdir().expect("tempdir");
    let mut conns = [
        Connection::open_in_memory().expect("legacy"),
        Connection::open_sql_transactional(dir_v4.path()).expect("v4"),
    ];
    for conn in &mut conns {
        conn.execute("CREATE TABLE a (id INTEGER PRIMARY KEY, label TEXT)").expect("a");
        conn.execute("CREATE TABLE b (id INTEGER PRIMARY KEY, label TEXT)").expect("b");
        conn.execute("INSERT INTO a VALUES (1, 'x'), (2, 'y'), (3, 'z')").expect("ins a");
        conn.execute("INSERT INTO b VALUES (2, 'y'), (3, 'z'), (4, 'w')").expect("ins b");

        // UNION / UNION ALL / INTERSECT / EXCEPT
        assert_eq!(
            query_rows(conn, "SELECT id FROM a UNION SELECT id FROM b ORDER BY id"),
            vec![
                vec![Value::Integer(1)],
                vec![Value::Integer(2)],
                vec![Value::Integer(3)],
                vec![Value::Integer(4)],
            ]
        );
        assert_eq!(
            query_rows(conn, "SELECT id FROM a UNION ALL SELECT id FROM b ORDER BY id"),
            vec![
                vec![Value::Integer(1)],
                vec![Value::Integer(2)],
                vec![Value::Integer(2)],
                vec![Value::Integer(3)],
                vec![Value::Integer(3)],
                vec![Value::Integer(4)],
            ]
        );
        assert_eq!(
            query_rows(conn, "SELECT id FROM a INTERSECT SELECT id FROM b ORDER BY id"),
            vec![vec![Value::Integer(2)], vec![Value::Integer(3)]]
        );
        assert_eq!(
            query_rows(conn, "SELECT id FROM a EXCEPT SELECT id FROM b ORDER BY id"),
            vec![vec![Value::Integer(1)]]
        );

        // Column count mismatch rejected
        assert!(matches!(
            conn.query("SELECT id FROM a UNION SELECT id, label FROM b"),
            Err(OxidbError::SqlParsing(_))
        ));

        // Non-recursive chained CTEs
        assert_eq!(
            query_rows(
                conn,
                "WITH filtered(k, lbl) AS (SELECT id, label FROM a WHERE id >= 2), \
                 doubled AS (SELECT k * 2 AS k2, lbl FROM filtered) \
                 SELECT k2, lbl FROM doubled ORDER BY k2",
            ),
            vec![
                vec![Value::Integer(4), Value::Text("y".into())],
                vec![Value::Integer(6), Value::Text("z".into())],
            ]
        );

        // Recursive CTE generating 1..=5
        assert_eq!(
            query_rows(
                conn,
                "WITH RECURSIVE nums(n) AS ( \
                   SELECT 1 \
                   UNION ALL \
                   SELECT n + 1 FROM nums WHERE n < 5 \
                 ) \
                 SELECT n FROM nums ORDER BY n",
            ),
            vec![
                vec![Value::Integer(1)],
                vec![Value::Integer(2)],
                vec![Value::Integer(3)],
                vec![Value::Integer(4)],
                vec![Value::Integer(5)],
            ]
        );
    }
}

#[test]
fn parameterized_extended_select_and_v1_isolation() {
    let dir_v1 = tempfile::tempdir().expect("v1 dir");
    let mut v1 = Connection::open_transactional(dir_v1.path()).expect("v1");
    v1.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, note TEXT)").expect("v1 table");
    // v1 profile must remain strictly isolated from extended SQL parity features.
    assert!(matches!(
        v1.query("SELECT COUNT(*) FROM items"),
        Err(OxidbError::NotImplemented { .. } | OxidbError::SqlParsing(_))
    ));

    let dir_v4 = tempfile::tempdir().expect("v4 dir");
    let mut v4 = Connection::open_sql_transactional(dir_v4.path()).expect("v4");
    v4.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, price NUMERIC)").expect("v4 table");
    v4.execute("INSERT INTO items VALUES (1, 10.50), (2, 20.00), (3, 30.50)").expect("v4 insert");

    // Positional $n placeholders in extended SELECT
    let QueryResult::Data(ds) = v4
        .execute_with_params(
            "SELECT id, price + $2 FROM items WHERE price >= $1 ORDER BY id DESC LIMIT $3",
            &[Value::Decimal(dec("15.00")), Value::Decimal(dec("0.25")), Value::Integer(2)],
        )
        .expect("param query")
    else {
        panic!("expected data");
    };
    let rows: Vec<Vec<Value>> = ds.rows.into_iter().map(|r| r.values).collect();
    assert_eq!(
        rows,
        vec![
            vec![Value::Integer(3), Value::Decimal(dec("30.75"))],
            vec![Value::Integer(2), Value::Decimal(dec("20.25"))],
        ]
    );

    // Mixing ? and $1 rejected
    assert!(matches!(
        v4.execute_with_params(
            "SELECT id FROM items WHERE id = ? OR id = $1",
            &[Value::Integer(1)]
        ),
        Err(OxidbError::SqlParsing(_))
    ));
}
