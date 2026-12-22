use kleio::{Connection, Value};
use std::collections::BTreeMap;
use std::path::Path;

fn rows(conn: &mut Connection, sql: &str) -> BTreeMap<i64, String> {
    conn.query_all(sql)
        .unwrap()
        .into_iter()
        .map(|row| {
            let [Value::Integer(id), Value::Text(name)] = row.values.as_slice() else {
                panic!("unexpected row {row:?}");
            };
            (*id, name.clone())
        })
        .collect()
}

fn seed(path: &Path) -> Connection {
    let mut conn = Connection::open(path).unwrap();
    conn.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    conn.execute("INSERT INTO records VALUES (1,'seed'),(2,'other')").unwrap();
    conn
}

#[test]
fn explicit_rollback_preserves_committed_rows_and_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seed(&dir.path().join("legacy.db"));
    conn.execute("BEGIN").unwrap();
    conn.execute("UPDATE records SET name='changed' WHERE id=1").unwrap();
    conn.execute("DELETE FROM records WHERE id=2").unwrap();
    conn.execute("INSERT INTO records VALUES (3,'new')").unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "changed".into()), (3, "new".into())])
    );
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records WHERE id=1"),
        BTreeMap::from([(1, "changed".into())])
    );
    conn.execute("ROLLBACK").unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "seed".into()), (2, "other".into())])
    );
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records WHERE id=2"),
        BTreeMap::from([(2, "other".into())])
    );
    assert!(rows(&mut conn, "SELECT id,name FROM records WHERE id=3").is_empty());
    conn.execute("BEGIN").unwrap();
    conn.execute("INSERT INTO records VALUES (3,'committed')").unwrap();
    conn.execute("COMMIT").unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records WHERE id=3"),
        BTreeMap::from([(3, "committed".into())])
    );
}

#[test]
fn duplicate_explicit_insert_aborts_without_overwriting_existing_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seed(&dir.path().join("legacy.db"));
    conn.execute("BEGIN").unwrap();
    conn.execute("INSERT INTO records VALUES (3,'new')").unwrap();
    assert!(conn.execute("INSERT INTO records VALUES (1,'wrong')").is_err());
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "seed".into()), (2, "other".into())])
    );
    assert!(rows(&mut conn, "SELECT id,name FROM records WHERE id=3").is_empty());
}

#[test]
fn active_legacy_transaction_cannot_persist_or_mutate_schema() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seed(&dir.path().join("legacy.db"));
    conn.execute("BEGIN").unwrap();
    conn.execute("UPDATE records SET name='pending' WHERE id=1").unwrap();
    assert!(conn.persist().is_err());
    assert!(conn.execute("CREATE TABLE unexpected (id INTEGER PRIMARY KEY)").is_err());
    assert!(conn.execute("DROP TABLE records").is_err());
    conn.execute("ROLLBACK").unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "seed".into()), (2, "other".into())])
    );
    assert!(conn.query_all("SELECT id FROM unexpected").is_err());
}

#[test]
fn explicit_commit_and_abandon_reopen_preserve_last_acknowledged_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut conn = seed(&path);
    conn.persist().unwrap();
    conn.execute("BEGIN").unwrap();
    conn.execute("UPDATE records SET name='committed' WHERE id=1").unwrap();
    conn.execute("DELETE FROM records WHERE id=2").unwrap();
    conn.execute("COMMIT").unwrap();
    conn.execute("BEGIN").unwrap();
    conn.execute("DELETE FROM records WHERE id=1").unwrap();
    drop(conn);
    let mut conn = Connection::open(&path).unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "committed".into())])
    );
}

#[test]
fn legacy_worker() {
    let Some(path) = std::env::var_os("KLEIO_LEGACY_PHASE_PATH") else {
        return;
    };
    let mut conn = seed(Path::new(&path));
    conn.persist().unwrap();
    conn.execute("BEGIN").unwrap();
    conn.execute("UPDATE records SET name='updated' WHERE id=1").unwrap();
    conn.execute("DELETE FROM records WHERE id=2").unwrap();
    conn.execute("INSERT INTO records VALUES (3,'inserted')").unwrap();
    match std::env::var("KLEIO_LEGACY_PHASE_MODE").unwrap().as_str() {
        "commit" => {
            conn.execute("COMMIT").unwrap();
        }
        "abort" => {
            conn.execute("ROLLBACK").unwrap();
        }
        "pending" => {}
        _ => panic!("unknown worker phase"),
    }
    // Deliberately do not run Rust destructors or the file store checkpoint.
    std::process::exit(0);
}

#[test]
fn legacy_physical_decisions_survive_abrupt_process_exit() {
    for phase in ["commit", "abort", "pending"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "legacy_worker"])
            .env("KLEIO_LEGACY_PHASE_PATH", &path)
            .env("KLEIO_LEGACY_PHASE_MODE", phase)
            .output()
            .unwrap();
        assert!(result.status.success(), "{phase}: {:?}", result);
        let mut conn = Connection::open(&path).unwrap();
        let expected = if phase == "commit" {
            BTreeMap::from([(1, "updated".into()), (3, "inserted".into())])
        } else {
            BTreeMap::from([(1, "seed".into()), (2, "other".into())])
        };
        assert_eq!(rows(&mut conn, "SELECT id,name FROM records"), expected);
    }
}

#[test]
fn secondary_unique_update_rollback_restores_index_entries() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open(dir.path().join("legacy.db")).unwrap();
    conn.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT UNIQUE)").unwrap();
    conn.execute("INSERT INTO records VALUES (1,'seed')").unwrap();
    conn.execute("BEGIN").unwrap();
    conn.execute("UPDATE records SET name='temporary' WHERE id=1").unwrap();
    conn.execute("ROLLBACK").unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "seed".into())])
    );
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records WHERE name='seed'"),
        BTreeMap::from([(1, "seed".into())])
    );
    assert!(rows(&mut conn, "SELECT id,name FROM records WHERE name='temporary'").is_empty());
}
