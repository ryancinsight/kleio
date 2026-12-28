//! Integration tests for #196: subqueries, window functions, views, INFORMATION_SCHEMA,
//! JSONB operators, temporal functions, bounded regex, STRING_AGG, and FILTER aggregates.

use kleio::{Connection, QueryResult, Value};

fn rows(conn: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    match conn.query(sql).expect("query should succeed") {
        QueryResult::Data(data) => data.rows.into_iter().map(|r| r.values).collect(),
        other => panic!("expected Data, got {other:?}"),
    }
}

#[test]
fn subqueries_exists_in_not_in_and_scalar() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut conn = Connection::open_sql_transactional(dir.path().join("subq")).expect("open");
    conn.execute("CREATE TABLE dept (id INTEGER PRIMARY KEY, name TEXT NOT NULL)").expect("dept");
    conn.execute(
        "CREATE TABLE emp (id INTEGER PRIMARY KEY, deptid INTEGER, salary INTEGER NOT NULL)",
    )
    .expect("emp");
    conn.execute("INSERT INTO dept (id, name) VALUES (1, 'eng'), (2, 'ops'), (3, 'empty')")
        .expect("ins dept");
    conn.execute(
        "INSERT INTO emp (id, deptid, salary) VALUES (1, 1, 100), (2, 1, 150), (3, 2, 120), (4, NULL, 80)",
    )
    .expect("ins emp");

    assert_eq!(
        rows(
            &mut conn,
            "SELECT d.name FROM dept d WHERE EXISTS (SELECT 1 FROM emp e WHERE e.deptid = d.id) ORDER BY d.id"
        ),
        vec![vec![Value::Text("eng".into())], vec![Value::Text("ops".into())]]
    );
    assert_eq!(
        rows(
            &mut conn,
            "SELECT d.name FROM dept d WHERE NOT EXISTS (SELECT 1 FROM emp e WHERE e.deptid = d.id)"
        ),
        vec![vec![Value::Text("empty".into())]]
    );
    assert_eq!(
        rows(
            &mut conn,
            "SELECT name FROM dept WHERE id IN (SELECT deptid FROM emp WHERE salary >= 120) ORDER BY name"
        ),
        vec![vec![Value::Text("eng".into())], vec![Value::Text("ops".into())]]
    );
    // SQL 3VL: NOT IN with a NULL in subquery returns empty set!
    assert_eq!(
        rows(&mut conn, "SELECT name FROM dept WHERE id NOT IN (SELECT deptid FROM emp)"),
        Vec::<Vec<Value>>::new()
    );
    // Scalar subquery: single row, zero rows (NULL), and >1 rows error.
    assert_eq!(
        rows(&mut conn, "SELECT (SELECT MAX(salary) FROM emp)"),
        vec![vec![Value::Integer(150)]]
    );
    assert_eq!(
        rows(&mut conn, "SELECT (SELECT salary FROM emp WHERE id = 999)"),
        vec![vec![Value::Null]]
    );
    assert!(conn.query("SELECT (SELECT salary FROM emp)").is_err());
}

#[test]
fn window_functions_cover_ranking_lag_lead_first_last_and_running_sum() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut conn = Connection::open_sql_transactional(dir.path().join("win")).expect("open");
    conn.execute(
        "CREATE TABLE scores (id INTEGER PRIMARY KEY, grp TEXT NOT NULL, val INTEGER NOT NULL)",
    )
    .expect("create");
    conn.execute(
        "INSERT INTO scores (id, grp, val) VALUES (1, 'a', 10), (2, 'a', 20), (3, 'a', 20), (4, 'a', 30), (5, 'b', 5)",
    )
    .expect("insert");

    let res = rows(
        &mut conn,
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY grp ORDER BY val, id), RANK() OVER (PARTITION BY grp ORDER BY val), DENSE_RANK() OVER (PARTITION BY grp ORDER BY val), LAG(val, 1, -1) OVER (PARTITION BY grp ORDER BY val, id), LEAD(val) OVER (PARTITION BY grp ORDER BY val, id), SUM(val) OVER (PARTITION BY grp ORDER BY val) FROM scores ORDER BY id",
    );
    assert_eq!(
        res,
        vec![
            vec![
                Value::Integer(1),
                Value::Integer(1),
                Value::Integer(1),
                Value::Integer(1),
                Value::Integer(-1),
                Value::Integer(20),
                Value::Integer(10),
            ],
            vec![
                Value::Integer(2),
                Value::Integer(2),
                Value::Integer(2),
                Value::Integer(2),
                Value::Integer(10),
                Value::Integer(20),
                Value::Integer(50),
            ],
            vec![
                Value::Integer(3),
                Value::Integer(3),
                Value::Integer(2),
                Value::Integer(2),
                Value::Integer(20),
                Value::Integer(30),
                Value::Integer(50),
            ],
            vec![
                Value::Integer(4),
                Value::Integer(4),
                Value::Integer(4),
                Value::Integer(3),
                Value::Integer(20),
                Value::Null,
                Value::Integer(80),
            ],
            vec![
                Value::Integer(5),
                Value::Integer(1),
                Value::Integer(1),
                Value::Integer(1),
                Value::Integer(-1),
                Value::Null,
                Value::Integer(5),
            ],
        ]
    );
}

#[test]
fn views_persist_across_reopen_and_expose_information_schema() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("views");
    {
        let mut conn = Connection::open_sql_transactional(&profile).expect("open");
        conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, price INTEGER NOT NULL)")
            .expect("create");
        conn.execute("INSERT INTO items (id, price) VALUES (1, 10), (2, 50), (3, 90)")
            .expect("insert");
        conn.execute(
            "CREATE VIEW expensive (itemid, cost) AS SELECT id, price FROM items WHERE price >= 50",
        )
        .expect("create view");
        assert_eq!(
            rows(&mut conn, "SELECT itemid, cost FROM expensive ORDER BY itemid"),
            vec![
                vec![Value::Integer(2), Value::Integer(50)],
                vec![Value::Integer(3), Value::Integer(90)],
            ]
        );
        conn.execute(
            "CREATE OR REPLACE VIEW expensive AS SELECT id, price FROM items WHERE price >= 90",
        )
        .expect("replace view");
        let tables = rows(
            &mut conn,
            "SELECT table_name, table_type FROM INFORMATION_SCHEMA.TABLES ORDER BY table_name",
        );
        assert!(tables.contains(&vec![Value::Text("expensive".into()), Value::Text("VIEW".into())]));
        assert!(
            tables.contains(&vec![Value::Text("items".into()), Value::Text("BASE TABLE".into())])
        );
        let cols = rows(
            &mut conn,
            "SELECT column_name FROM INFORMATION_SCHEMA.COLUMNS WHERE table_name = 'items' ORDER BY ordinal_position",
        );
        assert_eq!(cols, vec![vec![Value::Text("id".into())], vec![Value::Text("price".into())]]);
        let views = rows(&mut conn, "SELECT table_name FROM INFORMATION_SCHEMA.VIEWS");
        assert_eq!(views, vec![vec![Value::Text("expensive".into())]]);
    }

    let mut reopened = Connection::open_sql_transactional(&profile).expect("reopen");
    assert_eq!(rows(&mut reopened, "SELECT id FROM expensive"), vec![vec![Value::Integer(3)]]);
    reopened.execute("DROP VIEW expensive").expect("drop view");
    assert!(reopened.query("SELECT * FROM expensive").is_err());
}

#[test]
fn jsonb_temporal_regex_string_agg_and_filter_aggregates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut conn = Connection::open_sql_transactional(dir.path().join("ext")).expect("open");
    conn.execute("CREATE TABLE docs (id INTEGER PRIMARY KEY, cat TEXT NOT NULL, payload JSONB, ts TIMESTAMP, name TEXT NOT NULL)")
        .expect("create");
    conn.execute(
        "INSERT INTO docs (id, cat, payload, ts, name) VALUES \
         (1, 'x', '{\"user\":{\"name\":\"alice\"},\"tags\":[\"rust\",\"db\"]}', '2026-07-15T14:35:22', 'Alpha-1'), \
         (2, 'x', '{\"user\":{\"name\":\"bob\"},\"tags\":[\"sql\"]}', '2026-07-15T09:10:05', 'beta-2'), \
         (3, 'y', '{\"user\":{\"name\":\"carol\"},\"tags\":[\"rust\"]}', '2026-12-01T00:00:00', 'Gamma-3')",
    )
    .expect("insert");

    assert_eq!(
        rows(&mut conn, "SELECT payload->'user'->>'name' FROM docs WHERE id = 1"),
        vec![vec![Value::Text("alice".into())]]
    );
    assert_eq!(
        rows(
            &mut conn,
            "SELECT JSONB_EXTRACT_PATH_TEXT(payload, 'user', 'name') FROM docs WHERE payload @> '{\"tags\":[\"rust\"]}' ORDER BY id"
        ),
        vec![vec![Value::Text("alice".into())], vec![Value::Text("carol".into())]]
    );
    assert_eq!(
        rows(
            &mut conn,
            "SELECT EXTRACT(YEAR FROM ts), EXTRACT(MONTH FROM ts), EXTRACT(DAY FROM ts), DATE_TRUNC('day', ts) FROM docs WHERE id = 1"
        ),
        vec![vec![
            Value::Integer(2026),
            Value::Integer(7),
            Value::Integer(15),
            Value::Timestamp(
                kleio::core::common::types::SqlTimestamp::parse("2026-07-15T00:00:00")
                    .expect("parse ts"),
            ),
        ]]
    );
    assert_eq!(
        rows(&mut conn, "SELECT id FROM docs WHERE name ~ '^[A-Z][a-z]+-[0-9]$' ORDER BY id"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(3)]]
    );
    assert_eq!(
        rows(&mut conn, "SELECT id FROM docs WHERE name ~* '^beta' ORDER BY id"),
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows(
            &mut conn,
            "SELECT STRING_AGG(name, '|'), COUNT(*) FILTER (WHERE cat = 'x'), GROUP_CONCAT(cat) FROM (SELECT name, cat FROM docs ORDER BY id) d"
        ),
        vec![vec![
            Value::Text("Alpha-1|beta-2|Gamma-3".into()),
            Value::Integer(2),
            Value::Text("x,x,y".into()),
        ]]
    );
}
