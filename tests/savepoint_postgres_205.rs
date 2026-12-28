//! Same SQL and independent projection as the PostgreSQL service job.
use kleio::{Connection, QueryResult, Value};
use std::fmt::Write;

#[test]
fn nested_savepoints_match_postgres_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let open = || Connection::open_sql_transactional(dir.path()).unwrap();
    let mut db = open();
    let mut rows = String::new();
    for line in include_str!("fixtures/savepoint-205/trace.sql").lines() {
        let sql = line.strip_suffix(';').unwrap();
        if sql.starts_with("SELECT") {
            let QueryResult::Data(data) = db.query(sql).unwrap() else { panic!("{sql}") };
            for row in data.rows {
                let [Value::Integer(id), Value::Text(code)] = row.values.as_slice() else {
                    panic!("unexpected projection for {sql}");
                };
                writeln!(rows, "{id}\t{code}").unwrap();
            }
        } else {
            db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            if matches!(sql, "COMMIT" | "ROLLBACK") {
                drop(db);
                db = open();
            }
        }
    }
    assert_eq!(rows, include_str!("fixtures/savepoint-205/rows.tsv").replace("\r\n", "\n"));
}
