//! End-to-end tests for the shared SQL statement cursor and vendor fixtures.
use kleio::{Connection, QueryResult, Value};

fn run(db: &mut Connection, script: &str, expected: &str) {
    let mut actual = Vec::new();
    for sql in script.split(';').map(str::trim).filter(|sql| !sql.is_empty()) {
        let result = db.execute(sql).unwrap_or_else(|err| panic!("{sql}: {err:?}"));
        if let QueryResult::Data(data) = result {
            for row in data.rows {
                let values: Vec<_> = row
                    .values
                    .into_iter()
                    .map(|v| match v {
                        Value::Null => "NULL".into(),
                        Value::Integer(n) => n.to_string(),
                        Value::Decimal(n) => n.to_string(),
                        Value::Text(s) => s,
                        other => panic!("{sql}: {other:?}"),
                    })
                    .collect();
                actual.push(values.join(" "));
            }
        }
    }
    assert_eq!(actual.join("\n"), expected.trim());
}

#[test]
fn vendor_sql() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path().join("db")).unwrap();
    run(
        &mut db,
        include_str!("fixtures/sql196/shared.sql"),
        include_str!("fixtures/sql196/shared.txt"),
    );
    run(
        &mut db,
        include_str!("fixtures/sql196/mariadb.sql"),
        include_str!("fixtures/sql196/mariadb.txt"),
    );
    run(
        &mut db,
        include_str!("fixtures/sql196/postgres.sql"),
        include_str!("fixtures/sql196/postgres.txt"),
    );
}

#[test]
fn strict_grammar_and_atomic_rekey() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    db.execute("CREATE TABLE a (n INTEGER, v INTEGER)").unwrap();
    db.execute("/* test */ INSERT INTO a VALUES (2,7),(2,NULL)").unwrap();
    for sql in [
        "ALTER TABLE a ADD PRIMARY KEY (n)",
        "ALTER TABLE a ALTER COLUMN v SET NOT NULL",
        "INSERT INTO a (n,n) VALUES (1,2)",
        "ALTER TABLE a ALTER COLUMN v SET DEFAULT 5 rubbish",
        "SELECT * FROM a t JOIN a u USING (v,v)",
        "SELECT * FROM a t JOIN a u USING (absent)",
        "CREATE VIEW vw AS SELECT n FROM a; DELETE FROM a",
        "SELECT 1; SELECT 2",
        "INSERT INTO a VALUES (1,2); DELETE FROM a",
        "CREATE TABLE b (n INTEGER); DROP TABLE a",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    db.execute("CREATE MATERIALIZED VIEW frozen AS SELECT n FROM a").unwrap();
    db.execute("INSERT INTO a VALUES (3,9)").unwrap();
    drop(db);
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    run(&mut db, "SELECT COUNT(*) FROM a; SELECT COUNT(*) FROM frozen", "3\n2");
    db.execute("BEGIN").unwrap();
    db.execute("REFRESH MATERIALIZED VIEW frozen").unwrap();
    db.execute("ROLLBACK").unwrap();
    run(&mut db, "SELECT COUNT(*) FROM frozen", "2");
    assert!(db.execute("DROP VIEW frozen").is_err());
    assert!(db.execute("DROP MATERIALIZED VIEW frozen extra").is_err());
}

#[test]
fn aggregates_and_calendar() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path().join("db")).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)").unwrap();
    db.execute("INSERT INTO t VALUES (1,3),(2,NULL),(3,3)").unwrap();
    let got = db.query_all("SELECT ARRAY_AGG(v) FROM (SELECT v FROM t ORDER BY id) s").unwrap();
    assert_eq!(got[0].values, [Value::Json(serde_json::json!([3, null, 3]))]);
    let got =
        db.query_all("SELECT DATE_PART('second',TIMESTAMP '2024-01-01 00:00:10.25')").unwrap();
    assert_eq!(got[0].values, [Value::Float(10.25)]);
    run(
        &mut db,
        "SELECT id FROM t WHERE 'a.b' SIMILAR TO 'a._' AND 'axb' NOT SIMILAR TO 'a.b' ORDER BY id",
        "1\n2\n3",
    );
}

#[test]
fn prepared_reads_rebind_and_do_not_cache_results() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path().join("prepared")).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)").unwrap();
    db.execute("PREPARE readt (INTEGER) AS SELECT COUNT(*) FROM t WHERE id > $1").unwrap();
    run(&mut db, "EXECUTE readt(0)", "0");
    db.execute("INSERT INTO t VALUES (1),(2)").unwrap();
    run(&mut db, "EXECUTE readt(0); EXECUTE readt(1)", "2\n1");
    assert!(db.execute("EXECUTE readt").is_err());
    db.execute("DEALLOCATE readt").unwrap();
    assert!(db.execute("EXECUTE readt(1)").is_err());
    db.execute("PREPARE other FROM 'SELECT ? + 2'").unwrap();
    run(&mut db, "EXECUTE other USING 3", "5");
    run(
        &mut db,
        "EXPLAIN ANALYZE SELECT id FROM t WHERE id=1",
        "Scan t\nFilter\nProject\nActual rows=1",
    );
}

#[test]
fn qualified_relations_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("schema");
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    assert!(db.execute("CREATE TABLE lab.v (id INTEGER)").is_err());
    db.execute("CREATE SCHEMA lab").unwrap();
    db.execute("CREATE TABLE lab.v (id INTEGER PRIMARY KEY)").unwrap();
    db.execute("CREATE TABLE v (id INTEGER PRIMARY KEY)").unwrap();
    db.execute("INSERT INTO lab.v VALUES (4)").unwrap();
    db.execute("INSERT INTO public.v VALUES (5)").unwrap();
    drop(db);
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    run(&mut db, "SELECT v.id FROM lab.v; SELECT id FROM v", "4\n5");
    run(
        &mut db,
        "SELECT schemaname FROM pg_catalog.pg_tables WHERE tablename='v' ORDER BY schemaname",
        "lab\npublic",
    );
}

#[test]
fn deferred_foreign_keys_validate_before_durable_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deferred");
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    db.execute("CREATE TABLE parent (id INTEGER PRIMARY KEY)").unwrap();
    db.execute("CREATE TABLE child (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED)").unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO child VALUES (1,5)").unwrap();
    db.execute("INSERT INTO parent VALUES (5)").unwrap();
    db.execute("SAVEPOINT stage").unwrap();
    db.execute("DELETE FROM parent WHERE id=5").unwrap();
    db.execute("ROLLBACK TO stage").unwrap();
    db.execute("COMMIT").unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO child VALUES (2,6)").unwrap();
    assert!(db.execute("COMMIT").is_err());
    drop(db);
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    run(&mut db, "SELECT id,pid FROM child", "1 5");
    assert!(db.execute("DELETE FROM parent WHERE id=5").is_err());
    run(&mut db, "SELECT id FROM parent", "5");
}

#[test]
fn temporary_lifetime_and_nested_undo() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session");
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    db.execute("CREATE TEMP TABLE stage (k INTEGER NOT NULL)").unwrap();
    db.execute("INSERT INTO stage VALUES (3)").unwrap();
    assert!(db.execute("INSERT INTO stage VALUES (4),(NULL)").is_err());
    run(&mut db,"BEGIN; SAVEPOINT s; INSERT INTO stage VALUES (5); SAVEPOINT nested; DROP TABLE stage; RELEASE nested; ROLLBACK TO s; SELECT k FROM stage; COMMIT","3");
    run(&mut db,"BEGIN; CREATE TEMP TABLE more AS SELECT k FROM stage; DROP TABLE stage; ROLLBACK; SELECT k FROM stage","3");
    assert!(db.execute("SELECT k FROM more").is_err());
    drop(db);
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    assert!(db.execute("SELECT k FROM stage").is_err());
}

#[test]
fn routines_and_triggers_reopen_and_roll_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routines");
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    db.execute("CREATE TABLE origin (id INTEGER PRIMARY KEY)").unwrap();
    db.execute("CREATE TABLE mirror (id INTEGER PRIMARY KEY)").unwrap();
    db.execute("CREATE TRIGGER copyrow AFTER INSERT ON origin FOR EACH ROW INSERT INTO mirror VALUES (NEW.id)").unwrap();
    db.execute("CREATE FUNCTION twice(n INTEGER) RETURNS INTEGER LANGUAGE SQL RETURN n * 2")
        .unwrap();
    assert!(db
        .execute(
            "CREATE FUNCTION wrong() RETURNS INTEGER LANGUAGE SQL AS 'SELECT 2; DROP TABLE origin'"
        )
        .is_err());
    assert!(db.execute("CREATE TRIGGER cycle AFTER INSERT ON mirror FOR EACH ROW INSERT INTO origin VALUES (NEW.id)").is_err());
    drop(db);
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    db.execute("INSERT INTO mirror VALUES (2)").unwrap();
    assert!(db.execute("INSERT INTO origin VALUES (1),(2)").is_err());
    run(&mut db, "SELECT COUNT(*) FROM origin; SELECT COUNT(*) FROM mirror", "0\n1");
    run(&mut db, "INSERT INTO origin VALUES (3); SELECT twice(id) FROM mirror ORDER BY id", "4\n6");
    run(&mut db,"BEGIN; DROP TRIGGER copyrow; DROP FUNCTION twice; ROLLBACK; INSERT INTO origin VALUES (4); SELECT twice(id) FROM mirror WHERE id=4","8");
    assert!(db.execute("DROP TABLE mirror").is_err());
    db.execute("DROP TRIGGER copyrow").unwrap();
    db.execute("DROP TABLE mirror").unwrap();
    db.execute("DROP FUNCTION twice").unwrap();
    assert!(db.execute("SELECT twice(4)").is_err());
}

#[test]
fn transaction_grammar_consumes_one_statement() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path().join("grammar")).unwrap();
    db.execute("START TRANSACTION").unwrap();
    db.execute("SAVEPOINT checkpoint").unwrap();
    for sql in [
        "COMMIT; SELECT 1",
        "RELEASE checkpoint; COMMIT",
        "ROLLBACK TO checkpoint trailing",
        "ROLLBACK; COMMIT",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
        db.execute("ROLLBACK TO checkpoint").unwrap();
    }
    db.execute("ROLLBACK WORK").unwrap();
    for sql in [
        "CREATE TABLE demo (k INTEGER DEFAULT 0 garbage)",
        "CREATE TABLE demo (k VARCHAR(4294967297))",
        "CREATE TABLE demo (k INTEGER, K TEXT)",
        "CREATE TABLE demo (k INTEGER PRIMARY KEY NULL)",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    let nested = format!("SELECT {}1{}", "(".repeat(128), ")".repeat(128));
    assert!(db.execute(&nested).is_err());
}

#[test]
fn exact_decimal_assignment_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scale");
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    db.execute("CREATE TABLE amounts (id INTEGER PRIMARY KEY, amt DECIMAL(5,2))").unwrap();
    db.execute("INSERT INTO amounts VALUES (1,1.0),(2,3),(3,4.500)").unwrap();
    assert!(db.execute("INSERT INTO amounts VALUES (4,2.001)").is_err());
    assert!(db.execute("UPDATE amounts SET amt=1000 WHERE id=1").is_err());
    drop(db);
    let mut db = Connection::open_sql_transactional(&path).unwrap();
    run(&mut db, "SELECT amt FROM amounts ORDER BY id", "1.00\n3.00\n4.50");
}
