//! SQL fixtures shared with PostgreSQL, MariaDB and SQLite.
use kleio::{Connection, QueryResult, Value};

fn database() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path().join("frames")).unwrap();
    let ddl = include_str!("fixtures/frames196/setup.sql");
    for sql in ddl.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        db.execute(sql).expect(sql);
    }
    (dir, db)
}

fn check(queries: &str, expected: &str) {
    let (_dir, mut db) = database();
    let mut lines = expected.lines();
    for sql in queries.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        let result = db.query_all(sql).expect(sql);
        assert_eq!(result.len(), 12, "{sql}");
        for row in result {
            let want: Vec<_> = lines
                .next()
                .unwrap()
                .split_whitespace()
                .map(|s| match s {
                    "NULL" => Value::Null,
                    _ => Value::Integer(s.parse().unwrap()),
                })
                .collect();
            assert_eq!(row.values, want, "{sql}");
        }
    }
    assert_eq!(lines.next(), None);
}

#[test]
fn shared_rows_and_range() {
    check(
        include_str!("fixtures/frames196/shared.sql"),
        include_str!("fixtures/frames196/shared.txt"),
    );
}

#[test]
fn postgres_groups_exclusions_and_nulls() {
    check(
        include_str!("fixtures/frames196/postgres.sql"),
        include_str!("fixtures/frames196/postgres.txt"),
    );
}

#[test]
fn invalid_frames_do_not_fall_back_to_defaults() {
    let (_dir, mut db) = database();
    for clause in [
        "GROUPS CURRENT ROW",
        "RANGE 1 PRECEDING",
        "ORDER BY id, k RANGE 0 PRECEDING",
        "ORDER BY id ROWS -1 PRECEDING",
        "ORDER BY id ROWS 1.5 PRECEDING",
        "ORDER BY id GROUPS NULL PRECEDING",
        "ORDER BY id RANGE k PRECEDING",
        "ORDER BY id RANGE BETWEEN CURRENT ROW AND 1 PRECEDING",
        "ORDER BY id ROWS BETWEEN 1 FOLLOWING AND CURRENT ROW",
        "ORDER BY id ROWS 1 FOLLOWING",
        "ORDER BY k GROUPS BETWEEN CURRENT ROW AND UNBOUNDED PRECEDING",
        "ORDER BY k GROUPS CURRENT ROW EXCLUDE UNKNOWN",
        "ORDER BY CAST(k AS TEXT) RANGE 1 PRECEDING",
    ] {
        let sql = format!("SELECT SUM(v) OVER ({clause}) FROM f196");
        assert!(db.query(&sql).is_err(), "{sql}");
    }
}

#[test]
fn offsets_bind_once_and_clip_without_wrapping() {
    let (_dir, mut db) = database();
    let sql = "SELECT COUNT(*) OVER (ORDER BY id ROWS BETWEEN $1 PRECEDING AND $2 FOLLOWING) \
               FROM f196 ORDER BY id";
    let args = [Value::Integer(i64::MAX), Value::Integer(1)];
    let QueryResult::Data(data) = db.execute_with_params(sql, &args).unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(data.rows.len(), 12);
    for (i, row) in data.rows.iter().enumerate() {
        assert_eq!(row.values, [Value::Integer((i as i64 + 2).min(12))]);
    }
    for bad in [Value::Integer(-1), Value::Null] {
        assert!(db.execute_with_params(sql, &[bad, Value::Integer(0)]).is_err());
    }
    let sql = "SELECT COUNT(*) OVER (ORDER BY id RANGE BETWEEN 9223372036854775807 FOLLOWING \
               AND 9223372036854775807 FOLLOWING) FROM f196";
    assert!(db.query_all(sql).unwrap().iter().all(|r| r.values == [Value::Integer(0)]));
}
