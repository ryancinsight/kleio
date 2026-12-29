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

fn check(queries: &str, expected: &str, size: usize) {
    let (_dir, mut db) = database();
    let mut lines = expected.lines();
    for sql in queries.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if !sql.starts_with("SELECT") {
            db.execute(sql).expect(sql);
            continue;
        }
        let result = db.query_all(sql).expect(sql);
        assert_eq!(result.len(), size, "{sql}");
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
        12,
    );
}

#[test]
fn postgres_groups_exclusions_and_nulls() {
    check(
        include_str!("fixtures/frames196/postgres.sql"),
        include_str!("fixtures/frames196/postgres.txt"),
        12,
    );
}

#[test]
fn calendar_offsets_clip_without_reopening_a_postgres_frame() {
    check(
        include_str!("fixtures/frames196/temporal.sql"),
        include_str!("fixtures/frames196/temporal.txt"),
        6,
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

fn bound(distance: i64) -> String {
    match distance.cmp(&0) {
        std::cmp::Ordering::Less => format!("{} PRECEDING", -distance),
        std::cmp::Ordering::Equal => "CURRENT ROW".into(),
        std::cmp::Ordering::Greater => format!("{distance} FOLLOWING"),
    }
}

#[test]
fn compare_to_direct_membership_on_sparse_keys() {
    let (_dir, mut db) = database();
    // No sliding cursors in the reference. Test each candidate independently.
    let keys = [3_i64, 1, 1, 3, 2, 7, 2, 8, 8, 1, 5, 12];
    let mut distinct = keys.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    let groups = keys.map(|v| distinct.binary_search(&v).unwrap() as i64);
    let offsets = [(-9, -2), (-1, -2), (-2, 1), (0, 0), (0, 2), (1, 2), (3, 1), (2, 14)];
    for (unit, key) in [("ROWS", "id"), ("RANGE", "k"), ("GROUPS", "k")] {
        let coordinate = |i: usize| match unit {
            "ROWS" => i as i64,
            "GROUPS" => groups[i],
            _ => keys[i],
        };
        for (direction, sign) in [("ASC", 1), ("DESC", -1)] {
            for (a, b) in offsets {
                for exclude in ["NO OTHERS", "CURRENT ROW", "GROUP", "TIES"] {
                    let spec = format!(
                        "ORDER BY {key} {direction} {unit} BETWEEN {} AND {} EXCLUDE {exclude}",
                        bound(a),
                        bound(b)
                    );
                    let sql = format!(
                        "SELECT COUNT(*) OVER ({spec}), SUM(id) OVER ({spec}) FROM f196 ORDER BY id"
                    );
                    let rows = db.query_all(&sql).unwrap();
                    assert_eq!(rows.len(), keys.len());
                    for (i, row) in rows.iter().enumerate() {
                        let mut n = 0;
                        let mut total = 0;
                        for j in 0..keys.len() {
                            let delta = sign * (coordinate(j) - coordinate(i));
                            let skip = match exclude {
                                "CURRENT ROW" => i == j,
                                "GROUP" => delta == 0,
                                "TIES" => delta == 0 && i != j,
                                _ => false,
                            };
                            if !skip && (a..=b).contains(&delta) {
                                total += j as i64 + 1;
                                n += 1;
                            }
                        }
                        let sum = if n == 0 { Value::Null } else { Value::Integer(total) };
                        assert_eq!(row.values, [Value::Integer(n), sum], "{sql} row {i}");
                    }
                }
            }
        }
    }
}

#[test]
fn moving_average_skips_nulls_and_matches_the_general_evaluator() {
    let (_dir, mut db) = database();
    let sql = "SELECT AVG(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW), \
               AVG(v + 0) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) \
               FROM f196 ORDER BY id";
    let rows = db.query_all(sql).unwrap();
    assert_eq!(rows.len(), 12);
    assert_eq!(rows[3].values[0], Value::Float(4.0));
    for row in rows {
        assert_eq!(row.values[0], row.values[1]);
    }
}
