//! Differential parity tests for Issue #147: compound WHERE predicates
//! (`AND`, `OR`, `NOT`, `<>`, `IN`, `BETWEEN`, `LIKE`, `ILIKE`, `IS DISTINCT FROM`, `<=>`)
//! and full SQL three-valued logic (`TRUE`, `FALSE`, `UNKNOWN`) across legacy and leased v4.

use kleio::{Connection, OxidbError, QueryResult, Value};

fn seed(db: &mut Connection) {
    db.execute(
        "CREATE TABLE items (id INTEGER PRIMARY KEY, age INTEGER, name TEXT, tag TEXT, note TEXT)",
    )
    .expect("create table");
    db.execute(
        "INSERT INTO items VALUES \
         (1, 20, 'Alpha', 'alpha', 'ok'), \
         (2, 25, 'beta', 'beta', '50%off'), \
         (3, 30, 'Gamma', 'gamma', 'a_b'), \
         (4, NULL, NULL, NULL, 'missing'), \
         (5, 25, 'Delta', 'delta', NULL)",
    )
    .expect("seed rows");
}

fn ids(db: &mut Connection, sql: &str) -> Vec<i64> {
    let QueryResult::Data(data) = db.query(sql).expect("query should succeed") else {
        panic!("expected query rows for {sql}");
    };
    let mut out: Vec<i64> = data
        .rows
        .into_iter()
        .map(|row| match row.values.as_slice() {
            [Value::Integer(id)] => *id,
            other => panic!("expected integer id, got {other:?}"),
        })
        .collect();
    out.sort_unstable();
    out
}

fn ids_params(db: &mut Connection, sql: &str, params: &[Value]) -> Vec<i64> {
    let QueryResult::Data(data) =
        db.execute_with_params(sql, params).expect("bound query should succeed")
    else {
        panic!("expected query rows for {sql}");
    };
    let mut out: Vec<i64> = data
        .rows
        .into_iter()
        .map(|row| match row.values.as_slice() {
            [Value::Integer(id)] => *id,
            other => panic!("expected integer id, got {other:?}"),
        })
        .collect();
    out.sort_unstable();
    out
}

fn run_predicate_oracle(db: &mut Connection, label: &str) {
    seed(db);
    let cases: &[(&str, &[i64])] = &[
        // Inequality <> and !=
        ("age <> 25", &[1, 3]),
        ("age != 25", &[1, 3]),
        ("name <> 'beta'", &[1, 3, 5]),
        // 3VL truth table: AND / OR / NOT with NULL (row 4 has age=NULL)
        ("TRUE", &[1, 2, 3, 4, 5]),
        ("FALSE", &[]),
        ("NOT FALSE", &[1, 2, 3, 4, 5]),
        ("NOT TRUE", &[]),
        ("age = 25 AND tag = 'beta'", &[2]),
        ("age = 25 AND age > 20", &[2, 5]),
        ("age = 20 OR age = 30", &[1, 3]),
        ("age = 20 OR age = NULL", &[1]),  // TRUE OR UNKNOWN = TRUE
        ("age = 20 AND age = NULL", &[]),  // TRUE AND UNKNOWN = UNKNOWN
        ("age = 999 AND age = NULL", &[]), // FALSE AND UNKNOWN = FALSE
        ("NOT (age = 25)", &[1, 3]),       // NOT UNKNOWN = UNKNOWN (row 4 excluded!)
        ("NOT (age = 25 OR age = 30)", &[1]), // row 4 excluded (NOT (UNKNOWN OR UNKNOWN) = UNKNOWN)
        ("NOT (age = 20 AND tag = 'other')", &[1, 2, 3, 5]), // row 4: NOT (UNKNOWN AND UNKNOWN) = UNKNOWN
        ("NOT (age = NULL)", &[]),
        ("NOT NOT (age = 25)", &[2, 5]),
        ("(age = 20 OR age = 30) AND note IS NOT NULL", &[1, 3]),
        ("age = 25 OR (tag IS NULL AND note = 'missing')", &[2, 4, 5]),
        // Precedence: AND binds tighter than OR
        ("age = 20 OR age = 25 AND tag = 'delta'", &[1, 5]),
        // IS [NOT] DISTINCT FROM and <=>
        ("age IS DISTINCT FROM 25", &[1, 3, 4]),
        ("age IS NOT DISTINCT FROM 25", &[2, 5]),
        ("age IS NOT DISTINCT FROM NULL", &[4]),
        ("age IS DISTINCT FROM NULL", &[1, 2, 3, 5]),
        ("age <=> NULL", &[4]),
        ("age <=> 25", &[2, 5]),
        ("name IS DISTINCT FROM tag", &[1, 3, 5]),
        ("name <=> tag", &[2, 4]),
        // IN / NOT IN with NULL 3VL semantics
        ("age IN (20, 30)", &[1, 3]),
        ("age IN (20, NULL)", &[1]),
        ("age NOT IN (20, 30)", &[2, 5]),
        ("age NOT IN (20, NULL)", &[]), // 25 NOT IN (20, NULL) => UNKNOWN!
        ("NOT (age IN (20, NULL))", &[]),
        ("age NOT IN (25, 99)", &[1, 3]),
        ("name IN ('Alpha', 'beta')", &[1, 2]),
        // BETWEEN / NOT BETWEEN with NULL bounds
        ("age BETWEEN 20 AND 25", &[1, 2, 5]),
        ("age NOT BETWEEN 20 AND 25", &[3]),
        ("age BETWEEN 25 AND NULL", &[]),
        ("age NOT BETWEEN 25 AND NULL", &[1]), // 20 < 25 => FALSE AND UNKNOWN = FALSE => NOT FALSE = TRUE
        ("age BETWEEN NULL AND 25", &[]),
        ("age NOT BETWEEN NULL AND 25", &[3]), // 30 <= 25 => UNKNOWN AND FALSE = FALSE => NOT FALSE = TRUE
        // LIKE / ILIKE / NOT LIKE / NOT ILIKE with %, _, escapes, NULLs
        ("name LIKE 'A%'", &[1]),
        ("name LIKE '%a'", &[1, 2, 3, 5]),
        ("name LIKE '_eta'", &[2]),
        ("name ILIKE 'a%'", &[1]),
        ("name ILIKE '%A'", &[1, 2, 3, 5]),
        ("name NOT LIKE 'A%'", &[2, 3, 5]),
        ("name NOT ILIKE 'a%'", &[2, 3, 5]),
        ("note LIKE '50\\%off'", &[2]),
        ("note LIKE 'a\\_b'", &[3]),
        ("note LIKE '50%off'", &[2]),
        ("note LIKE 'a_b'", &[3]),
    ];

    for (predicate, expected) in cases {
        let sql = format!("SELECT id FROM items WHERE {predicate}");
        assert_eq!(ids(db, &sql), *expected, "{label}: {predicate}");
    }

    // Parameterized compound predicates
    assert_eq!(
        ids_params(
            db,
            "SELECT id FROM items WHERE age BETWEEN ? AND ? AND tag LIKE ?",
            &[Value::Integer(20), Value::Integer(30), Value::Text("%a%".into())],
        ),
        vec![1, 2, 3, 5],
        "{label}: bound BETWEEN + LIKE"
    );
    assert_eq!(
        ids_params(
            db,
            "SELECT id FROM items WHERE age IN (?, ?) OR age <=> ?",
            &[Value::Integer(20), Value::Integer(30), Value::Null],
        ),
        vec![1, 3, 4],
        "{label}: bound IN + <=>"
    );
    assert_eq!(
        ids_params(db, "SELECT id FROM items WHERE age <> ?", &[Value::Integer(25)],),
        vec![1, 3],
        "{label}: bound <>"
    );

    // Compound predicate on UPDATE / DELETE + ROLLBACK
    db.execute("BEGIN").expect("begin");
    assert_eq!(
        db.execute_update("UPDATE items SET note = 'updated' WHERE age = 25 AND tag = 'beta'")
            .expect("update"),
        1
    );
    assert_eq!(
        db.execute_update("DELETE FROM items WHERE age NOT IN (20, 25)").expect("delete"),
        1
    );
    assert_eq!(ids(db, "SELECT id FROM items WHERE note = 'updated'"), vec![2]);
    assert_eq!(ids(db, "SELECT id FROM items"), vec![1, 2, 4, 5]);
    db.execute("ROLLBACK").expect("rollback");
    assert_eq!(ids(db, "SELECT id FROM items"), vec![1, 2, 3, 4, 5]);
    assert_eq!(ids(db, "SELECT id FROM items WHERE note = 'updated'"), Vec::<i64>::new());
}

#[test]
fn compound_predicates_and_3vl_match_oracle_in_legacy_and_v4() {
    let dir = tempfile::tempdir().expect("tempdir");

    let legacy_path = dir.path().join("legacy").join("test.db");
    std::fs::create_dir_all(legacy_path.parent().expect("parent")).expect("mkdir");
    let mut legacy = Connection::open(&legacy_path).expect("open legacy");
    run_predicate_oracle(&mut legacy, "legacy");
    drop(legacy);

    let v4_path = dir.path().join("v4");
    let mut v4 = Connection::open_sql_transactional(&v4_path).expect("open v4");
    run_predicate_oracle(&mut v4, "v4");

    // Verify commit + reopen preserves mutated rows under compound predicate.
    assert_eq!(
        v4.execute_update("UPDATE items SET note = 'kept' WHERE age IN (20, 30) OR age <=> NULL")
            .expect("v4 update"),
        3
    );
    drop(v4);
    let mut reopened = Connection::open_sql_transactional(&v4_path).expect("reopen v4");
    assert_eq!(ids(&mut reopened, "SELECT id FROM items WHERE note = 'kept'"), vec![1, 3, 4]);
}

#[test]
fn scan_and_indexed_paths_agree_and_v4_manifest_is_isolated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut db = Connection::open_in_memory().expect("open memory");
    db.execute("CREATE TABLE indexed (id INTEGER PRIMARY KEY, code TEXT UNIQUE, v INTEGER)")
        .expect("create indexed");
    db.execute("CREATE TABLE plain (id INTEGER PRIMARY KEY, code TEXT, v INTEGER)")
        .expect("create plain");
    let inserts = "VALUES (1, 'aa', 10), (2, 'bb', 20), (3, NULL, 30), (4, 'cc', NULL)";
    db.execute(&format!("INSERT INTO indexed {inserts}")).expect("seed indexed");
    db.execute(&format!("INSERT INTO plain {inserts}")).expect("seed plain");

    for pred in [
        "id = 2 AND v = 20",
        "id = 2 AND v = 99",
        "id = 2 OR code IS NULL",
        "code = 'aa' AND v IS NOT NULL",
        "code IS DISTINCT FROM 'bb'",
        "code <=> NULL",
        "NOT (code = 'aa')",
        "code IN ('aa', NULL)",
        "code NOT IN ('aa', NULL)",
        "v BETWEEN 10 AND 20",
        "code ILIKE 'B%'",
    ] {
        let a = ids(&mut db, &format!("SELECT id FROM indexed WHERE {pred}"));
        let b = ids(&mut db, &format!("SELECT id FROM plain WHERE {pred}"));
        assert_eq!(a, b, "indexed vs scan mismatch for: {pred}");
    }

    let v4_path = dir.path().join("v4only");
    drop(Connection::open_sql_transactional(&v4_path).expect("create v4"));
    assert!(matches!(Connection::open_transactional(&v4_path), Err(OxidbError::Storage(_))));
    assert!(matches!(
        Connection::open_decimal_transactional(&v4_path),
        Err(OxidbError::Storage(_))
    ));
    assert!(matches!(
        Connection::open_indexed_decimal_transactional(&v4_path),
        Err(OxidbError::Storage(_))
    ));
    assert!(matches!(Connection::open(v4_path.join("rows.db")), Err(OxidbError::Storage(_))));
}
