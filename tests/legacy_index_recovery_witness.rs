use kleio::{Connection, Value};
#[test]
fn indexed_lookup_matches_committed_rows_after_clean_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut conn = Connection::open(&path).unwrap();
    conn.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    conn.execute("INSERT INTO records VALUES (1,'seed')").unwrap();
    conn.persist().unwrap();
    conn.execute("BEGIN").unwrap();
    conn.execute("INSERT INTO records VALUES (2,'committed')").unwrap();
    conn.execute("COMMIT").unwrap();
    drop(conn);
    let mut conn = Connection::open(&path).unwrap();
    let rows = conn.query_all("SELECT id,name FROM records").unwrap();
    assert_eq!(rows.len(), 2);
    let rows = conn.query_all("SELECT id,name FROM records WHERE id=2").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].values, vec![Value::Integer(2), Value::Text("committed".into())]);
}

#[test]
fn legacy_unique_constraint_is_enforced_without_a_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open(dir.path().join("legacy.db")).unwrap();
    conn.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT UNIQUE)").unwrap();
    conn.execute("INSERT INTO records VALUES (1,'same')").unwrap();
    assert!(
        conn.execute("INSERT INTO records VALUES (2,'same')").is_err(),
        "duplicate UNIQUE value was accepted"
    );
}

fn rows(db: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut result = db.query_all(sql).unwrap().into_iter().map(|r| r.values).collect::<Vec<_>>();
    result.sort_by_key(|row| match row.first() {
        Some(Value::Integer(id)) => *id,
        _ => 0,
    });
    result
}

#[test]
fn uniqueness_batch_update_delete_and_nullable_contract() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open(dir.path().join("legacy.db")).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT UNIQUE)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'seed'),(2,'other'),(3,NULL),(4,NULL)").unwrap();
    let baseline = rows(&mut db, "SELECT id,name FROM records");
    assert!(db.execute("INSERT INTO records VALUES (5,'new'),(6,'new')").is_err());
    assert!(db.execute("INSERT INTO records VALUES (5,'new'),(6,'seed')").is_err());
    assert!(db.execute("INSERT INTO records VALUES (5,'new'),(5,'different')").is_err());
    assert!(db.execute("INSERT INTO records VALUES (5,'new'),(NULL,'bad')").is_err());
    assert!(db.execute("INSERT INTO records (id,id) VALUES (5,6)").is_err());
    assert_eq!(rows(&mut db, "SELECT id,name FROM records"), baseline);
    assert!(db.execute("UPDATE records SET name='other' WHERE id=1").is_err());
    assert!(db.execute("UPDATE records SET name='everybody'").is_err());
    assert!(db.execute("UPDATE records SET id=9 WHERE id=1").is_err());
    db.execute("UPDATE records SET name='seed' WHERE id=1").unwrap();
    assert_eq!(rows(&mut db, "SELECT id,name FROM records"), baseline);
    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM records WHERE id=1").unwrap();
    db.execute("INSERT INTO records VALUES (5,'seed')").unwrap();
    db.execute("ROLLBACK").unwrap();
    assert_eq!(rows(&mut db, "SELECT id,name FROM records"), baseline);
    assert_eq!(
        rows(&mut db, "SELECT id,name FROM records WHERE name='seed'"),
        vec![vec![Value::Integer(1), Value::Text("seed".into())]]
    );
    db.execute("DELETE FROM records WHERE id=1").unwrap();
    db.execute("INSERT INTO records VALUES (5,'seed')").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,name FROM records WHERE name='seed'"),
        vec![vec![Value::Integer(5), Value::Text("seed".into())]]
    );
    db.execute("UPDATE records SET name=NULL WHERE id=2").unwrap();
    db.execute("INSERT INTO records VALUES (6,'other')").unwrap();
}

#[test]
fn canonical_sibling_names_and_index_collision_are_distinct() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE a (id INTEGER PRIMARY KEY,name TEXT UNIQUE,b_c INTEGER UNIQUE)")
        .unwrap();
    db.execute("CREATE TABLE ab (id INTEGER PRIMARY KEY,name TEXT UNIQUE)").unwrap();
    assert!(db.execute("CREATE TABLE a_b (c INTEGER PRIMARY KEY,name TEXT)").is_err());
    assert!(db.query_all("SELECT c FROM a_b").is_err());
    assert!(db.execute("CREATE TABLE bad_pk_name (id INTEGER PRIMARY KEY)").is_err());
    db.execute("INSERT INTO a VALUES (1,'same',1)").unwrap();
    db.execute("INSERT INTO ab VALUES (1,'same'),(2,'other')").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,name FROM a"),
        vec![vec![Value::Integer(1), Value::Text("same".into())]]
    );
    assert_eq!(rows(&mut db, "SELECT id,name FROM ab").len(), 2);
    drop(db);
    let mut db = Connection::open(&path).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,name FROM a"),
        vec![vec![Value::Integer(1), Value::Text("same".into())]]
    );
    assert_eq!(rows(&mut db, "SELECT id,name FROM ab").len(), 2);
}

#[test]
fn missing_and_stale_indexes_rebuild_without_rewriting_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT UNIQUE)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'first')").unwrap();
    db.persist().unwrap();
    let idx = dir.path().join("oxidb_indexes").join("idx_records_id.idx");
    let stale = std::fs::read(&idx).unwrap();
    db.execute("INSERT INTO records VALUES (2,'second')").unwrap();
    drop(db);
    assert_eq!(std::fs::read(&idx).unwrap(), stale);
    let mut db = Connection::open(&path).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,name FROM records WHERE id=2"),
        vec![vec![Value::Integer(2), Value::Text("second".into())]]
    );
    assert_eq!(rows(&mut db, "SELECT id,name FROM records WHERE name='second'").len(), 1);
    assert_eq!(std::fs::read(&idx).unwrap(), stale);
    drop(db);
    // A missing derived index is equally recoverable.
    std::fs::rename(&idx, dir.path().join("saved-index")).unwrap();
    let mut db = Connection::open(&path).unwrap();
    assert_eq!(rows(&mut db, "SELECT id,name FROM records WHERE id=2").len(), 1);
    assert!(!idx.exists());
    assert!(db.execute("INSERT INTO records VALUES (3,'second')").is_err());
}

#[test]
fn rejected_text_key_reopen_preserves_database_and_sidecar_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE records (id TEXT PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES ('sample(key)','original')").unwrap();
    assert!(db.query_first("SELECT name FROM records WHERE id='sample(key)'").unwrap().is_some());
    db.persist().unwrap();
    drop(db);
    let data = std::fs::read(&path).unwrap();
    let index = dir.path().join("oxidb_indexes").join("idx_records_id.idx");
    let sidecar = std::fs::read(&index).unwrap();
    assert!(Connection::open(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), data);
    assert_eq!(std::fs::read(&index).unwrap(), sidecar);
    assert!(!path.with_extension("db.wal").exists());
}

#[test]
fn foreign_sidecar_is_rejected_without_checkpointing_pending_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'old')").unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO records VALUES (2,'pending')").unwrap();
    drop(db);
    let wal = path.with_extension("db.wal");
    let old = std::fs::read(&wal).unwrap();
    let foreign = dir.path().join("oxidb_indexes").join("unowned.idx");
    std::fs::write(&foreign, b"foreign file").unwrap();
    assert!(Connection::open(&path).is_err());
    assert_eq!(std::fs::read(&wal).unwrap(), old);
    assert_eq!(std::fs::read(&foreign).unwrap(), b"foreign file");
}

#[test]
fn unowned_raw_data_in_sql_catalog_reopen_is_not_reinterpreted() {
    use kleio::core::common::types::TransactionId;
    use kleio::core::storage::engine::{traits::KeyValueStore, SimpleFileKvStore};
    use kleio::core::transaction::Transaction;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'original')").unwrap();
    drop(db);
    let mut raw = SimpleFileKvStore::new(&path).unwrap();
    raw.put(
        b"records_pk_id_2".to_vec(),
        b"not a typed row".to_vec(),
        &Transaction::new(TransactionId(0)),
        0,
    )
    .unwrap();
    drop(raw);
    let data = std::fs::read(&path).unwrap();
    assert!(Connection::open(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), data);
}

#[test]
fn canonical_writes_reject_incompatible_types_before_any_row_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT,quantity INTEGER)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'original',10),(2,NULL,NULL)").unwrap();
    let initial = rows(&mut db, "SELECT id,name,quantity FROM records");
    for sql in [
        "INSERT INTO records VALUES (3,123,10)",
        "INSERT INTO records VALUES (3,'valid','wrong')",
        "INSERT INTO records VALUES (3,'ok',11),(4,42,12)",
        "UPDATE records SET name=42 WHERE id=1",
        "UPDATE records SET quantity='wrong' WHERE id=1",
        "UPDATE records SET quantity='wrong'",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    assert_eq!(rows(&mut db, "SELECT id,name,quantity FROM records"), initial);
    db.execute("BEGIN").unwrap();
    assert!(db.execute("UPDATE records SET quantity='wrong' WHERE id=1").is_err());
    assert!(db.execute("COMMIT").is_err());
    assert_eq!(rows(&mut db, "SELECT id,name,quantity FROM records"), initial);
    db.execute("UPDATE records SET name=NULL,quantity=NULL WHERE id=1").unwrap();
    db.execute("UPDATE records SET name='recovered',quantity=20 WHERE id=2").unwrap();
    let final_rows = rows(&mut db, "SELECT id,name,quantity FROM records");
    drop(db);
    let mut db = Connection::open(&path).unwrap();
    assert_eq!(rows(&mut db, "SELECT id,name,quantity FROM records"), final_rows);
}

#[test]
fn reserved_delimiters_and_multiple_primary_columns_fail_before_schema_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    for sql in [
        "CREATE TABLE invalid (x_pk_y INTEGER PRIMARY KEY,name TEXT)",
        "CREATE TABLE invalid (id INTEGER PRIMARY KEY,x_pk_y TEXT)",
        "CREATE TABLE invalid (id INTEGER PRIMARY KEY,other INTEGER PRIMARY KEY)",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
        assert!(db.query_all("SELECT * FROM invalid").is_err());
    }
    db.execute("CREATE TABLE valid_name (valid_id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO valid_name VALUES (1,'ok')").unwrap();
    drop(db);
    let mut db = Connection::open(&path).unwrap();
    assert_eq!(rows(&mut db, "SELECT valid_id,name FROM valid_name").len(), 1);
}

#[test]
fn sql_open_preserves_original_and_valid_or_corrupt_checkpoint_staging() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE records (id TEXT PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES ('text','original')").unwrap();
    db.persist().unwrap();
    drop(db);
    let original = std::fs::read(&path).unwrap();
    let index = dir.path().join("oxidb_indexes").join("idx_records_id.idx");
    let sidecar = std::fs::read(&index).unwrap();
    let alt_dir = tempfile::tempdir().unwrap();
    let alt_path = alt_dir.path().join("candidate.db");
    let mut alt = Connection::open(&alt_path).unwrap();
    alt.execute("CREATE TABLE canonical (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    alt.execute("INSERT INTO canonical VALUES (1,'valid candidate')").unwrap();
    drop(alt);
    let candidate = std::fs::read(&alt_path).unwrap();
    let tmp = path.with_extension("tmp");
    for bytes in [candidate, b"torn staging".to_vec()] {
        std::fs::write(&tmp, &bytes).unwrap();
        assert!(Connection::open(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read(&tmp).unwrap(), bytes);
        assert_eq!(std::fs::read(&index).unwrap(), sidecar);
    }
    let canonical_tmp = alt_path.with_extension("tmp");
    std::fs::copy(&alt_path, &canonical_tmp).unwrap();
    assert!(Connection::open(&alt_path).is_err());
    std::fs::rename(&canonical_tmp, alt_dir.path().join("staged-preserved")).unwrap();
    let mut reopened = Connection::open(&alt_path).unwrap();
    assert_eq!(rows(&mut reopened, "SELECT id,name FROM canonical").len(), 1);
}

#[test]
fn duplicate_checkpoint_keys_fail_admission_without_rewriting_original() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'original')").unwrap();
    drop(db);
    let original = std::fs::read(&path).unwrap();
    let mut duplicate = original.clone();
    duplicate.extend_from_slice(&original);
    std::fs::write(&path, &duplicate).unwrap();
    assert!(Connection::open(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), duplicate);
}

#[test]
fn autocommit_barrier_preserves_indexed_update_and_delete_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("barrier.db");
    let mut db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT UNIQUE)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'seed'),(2,'other')").unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE records SET name='explicit' WHERE id=1").unwrap();
    db.execute("COMMIT").unwrap();
    db.execute("UPDATE records SET name='new' WHERE id=1").unwrap();
    assert!(db.execute("INSERT INTO records VALUES (3,'new')").is_err());
    assert!(rows(&mut db, "SELECT id,name FROM records WHERE name='explicit'").is_empty());
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE records SET name='rolled' WHERE id=1").unwrap();
    db.execute("ROLLBACK").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,name FROM records WHERE name='new'"),
        vec![vec![Value::Integer(1), Value::Text("new".into())]]
    );
    db.execute("DELETE FROM records WHERE id=1").unwrap();
    db.execute("INSERT INTO records VALUES (1,'reinserted'),(3,'new')").unwrap();
    let expected = rows(&mut db, "SELECT id,name FROM records");
    drop(db);
    let mut reopened = Connection::open(&path).unwrap();
    assert_eq!(rows(&mut reopened, "SELECT id,name FROM records"), expected);
    assert_eq!(
        rows(&mut reopened, "SELECT id,name FROM records WHERE id=1"),
        vec![vec![Value::Integer(1), Value::Text("reinserted".into())]]
    );
    assert_eq!(
        rows(&mut reopened, "SELECT id,name FROM records WHERE name='new'"),
        vec![vec![Value::Integer(3), Value::Text("new".into())]]
    );
    assert!(reopened.execute("INSERT INTO records VALUES (4,'reinserted')").is_err());
}
