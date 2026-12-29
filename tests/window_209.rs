//! Default window frame regressions for #196 and #209.
use kleio::{Connection, QueryResult, Value};

const SQL: &str = include_str!("fixtures/window209/queries.sql");
const EXPECTED: &str = include_str!("fixtures/window209/expected.txt");

fn rows(conn: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    match conn.query(sql).expect(sql) {
        QueryResult::Data(data) => data.rows.into_iter().map(|r| r.values).collect(),
        other => panic!("expected rows for {sql}, got {other:?}"),
    }
}

fn setup(conn: &mut Connection) {
    for sql in SQL.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if !sql.starts_with("SELECT") {
            conn.execute(sql).expect(sql);
        }
    }
}

#[test]
fn vendor_fixture_and_empty_input() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open_sql_transactional(dir.path().join("win")).unwrap();
    setup(&mut conn);
    let mut expected = EXPECTED.lines();
    let mut sizes = Vec::new();
    for sql in SQL.split(';').map(str::trim).filter(|s| s.starts_with("SELECT")) {
        let result = rows(&mut conn, sql);
        sizes.push(result.len());
        for row in result {
            let want: Vec<_> = expected
                .next()
                .expect("extra result")
                .split_whitespace()
                .map(|s| if s == "NULL" { Value::Null } else { Value::Integer(s.parse().unwrap()) })
                .collect();
            assert_eq!(row, want, "{sql}");
        }
    }
    assert_eq!(sizes, [3, 3, 8, 0, 8, 8, 8, 0]);
    assert_eq!(expected.next(), None);
}

#[test]
fn peers_share_one_terminal_row_and_unordered_windows_span_the_partition() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open_sql_transactional(dir.path().join("peers")).unwrap();
    setup(&mut conn);
    let result = rows(
        &mut conn,
        "SELECT id, LAST_VALUE(id) OVER (PARTITION BY grp ORDER BY k NULLS FIRST), \
         COUNT(*) OVER (PARTITION BY grp ORDER BY k NULLS FIRST), \
         COUNT(*) OVER (PARTITION BY grp ORDER BY k NULLS LAST), \
         LAST_VALUE(id) OVER (PARTITION BY grp), LAST_VALUE(id) OVER () \
         FROM win209 ORDER BY id",
    );
    assert_eq!(result.len(), 8);
    for (i, row) in result.iter().enumerate() {
        let peers: &[i64] = match i + 1 {
            1 | 7 => &[1, 7],
            2 | 4 => &[2, 4],
            _ => &[i as i64 + 1],
        };
        assert!(peers.iter().any(|&id| row[1] == Value::Integer(id)));
        assert_eq!(row[1], result[peers[0] as usize - 1][1]);
        assert_eq!(row[2], Value::Integer([2, 5, 2, 5, 3, 1, 2, 1][i]));
        assert_eq!(row[3], Value::Integer([5, 3, 2, 3, 1, 1, 5, 1][i]));
        let group: &[usize] = match i + 1 {
            3 | 6 => &[3, 6],
            8 => &[8],
            _ => &[1, 2, 4, 5, 7],
        };
        assert_eq!(row[4], result[group[0] - 1][4]);
        assert!(group.iter().any(|&id| row[4] == Value::Integer(id as i64)));
        assert_eq!(row[5], result[0][5]);
        assert!((1..=8).any(|id| row[5] == Value::Integer(id)));
    }
}

#[test]
fn reject_explicit_frames_and_bad_columns() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open_sql_transactional(dir.path().join("invalid")).unwrap();
    setup(&mut conn);
    for unit in ["ROWS", "RANGE", "GROUPS"] {
        for order in ["", "ORDER BY id "] {
            let sql = format!(
                "SELECT LAST_VALUE(v) OVER ({order}{unit} BETWEEN UNBOUNDED PRECEDING \
                 AND UNBOUNDED FOLLOWING) FROM t"
            );
            assert!(conn.query(&sql).is_err(), "{sql}");
        }
    }
    let join = "FROM t a JOIN t b ON a.id = b.id";
    assert!(conn.query(&format!("SELECT id {join}")).is_err());
    assert!(conn.query("SELECT LAST_VALUE(missing) OVER (ORDER BY id) FROM t").is_err());
    let sql = format!("SELECT LAST_VALUE(A.v) OVER (ORDER BY b.id) {join} ORDER BY b.id");
    assert_eq!(
        rows(&mut conn, &sql),
        vec![vec![Value::Integer(10)], vec![Value::Integer(20)], vec![Value::Integer(30)]]
    );
}
