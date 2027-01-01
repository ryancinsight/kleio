use super::rows;
use kleio::{Connection, Value};
use std::collections::BTreeMap;

#[test]
fn unsupported_select_ast_cannot_silently_become_a_different_query() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("strict");
    let mut db = Connection::open_transactional(&profile).unwrap();
    db.execute("CREATE TABLE a (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("CREATE TABLE b (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO a VALUES (1, 'row'), (2, 'row')").unwrap();
    let wal = profile.join("rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    for query in [
        "SELECT * FROM a CROSS JOIN b",
        "SELECT name FROM a GROUP BY name",
        "SELECT name FROM a GROUP BY name HAVING name = 'none'",
        "SELECT COUNT(*) FROM a",
        "SELECT *, name FROM a",
        "SELECT a.* FROM a",
        "SELECT id FROM a AS other",
        "SELECT name FROM a ORDER BY name",
        "SELECT name FROM a LIMIT 1",
    ] {
        assert!(db.query(query).is_err(), "unbound query was accepted: {query}");
        assert!(db.execute(query).is_err(), "unbound execution was accepted: {query}");
        assert!(db.execute_with_params(query, &[]).is_err(), "bound query was accepted: {query}");
    }
    assert!(db
        .execute_with_params("SELECT * FROM a CROSS JOIN b WHERE id = ?", &[Value::Integer(1)])
        .is_err());
    assert_eq!(
        rows(&mut db, "SELECT id, name FROM a"),
        BTreeMap::from([(1, "row".into()), (2, "row".into())])
    );
    assert_eq!(std::fs::read(&wal).unwrap(), before);
}

#[test]
fn profile_rejects_foreign_index_contents_before_admission() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let conn = Connection::open_transactional(&path).unwrap();
    drop(conn);
    let foreign = path.join("indexes").join("foreign.idx");
    std::fs::write(&foreign, b"preserve").unwrap();
    assert!(Connection::open_transactional(&path).is_err());
    assert_eq!(std::fs::read(&foreign).unwrap(), b"preserve");
}

#[test]
fn profile_table_scans_use_exact_canonical_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("prefix");
    let mut db = Connection::open_transactional(&profile).unwrap();
    db.execute("CREATE TABLE a (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("CREATE TABLE ab (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO a VALUES (1,'first')").unwrap();
    db.execute("INSERT INTO ab VALUES (1,'second'),(2,'other')").unwrap();
    for reopen in 0..2 {
        assert_eq!(rows(&mut db, "SELECT id,name FROM a"), BTreeMap::from([(1, "first".into())]));
        assert_eq!(
            rows(&mut db, "SELECT id,name FROM ab"),
            BTreeMap::from([(1, "second".into()), (2, "other".into())])
        );
        assert_eq!(
            rows(&mut db, "SELECT id,name FROM a WHERE id=1"),
            BTreeMap::from([(1, "first".into())])
        );
        if reopen == 0 {
            drop(db);
            db = Connection::open_transactional(&profile).unwrap();
        }
    }
}

#[test]
fn exhausted_profile_preserves_last_decision_and_never_wraps() {
    use kleio::core::storage::engine::wal::{WalEntry, WalWriter};
    for action in ["commit", "rollback", "overflow"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leased");
        let mut db = Connection::open_transactional(&path).unwrap();
        db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
        db.execute("INSERT INTO durable VALUES (1,'seed')").unwrap();
        drop(db);
        let writer = WalWriter::new(&path.join("rows.db"));
        writer
            .log_entry(&WalEntry::TransactionRollback { lsn: u64::MAX - 3, transaction_id: 80 })
            .unwrap();
        let mut db = Connection::open_transactional(&path).unwrap();
        db.execute("BEGIN").unwrap();
        db.execute("INSERT INTO durable VALUES (2,'last')").unwrap();
        if action == "overflow" {
            assert!(db.execute("DELETE FROM durable WHERE id=1").is_err());
        } else if action == "commit" {
            db.execute("COMMIT").unwrap();
        } else {
            db.execute("ROLLBACK").unwrap();
        }
        drop(db);
        let wal = path.join("rows.db.wal");
        let before = std::fs::read(&wal).unwrap();
        let mut db = Connection::open_transactional(&path).unwrap();
        for command in [
            "BEGIN",
            "INSERT INTO durable VALUES (3,'later')",
            "UPDATE durable SET name='oops' WHERE id=1",
            "DELETE FROM durable WHERE id=1",
        ] {
            assert!(db.execute(command).is_err(), "{action} {command}");
        }
        let mut expected = BTreeMap::from([(1, "seed".to_string())]);
        if action == "commit" {
            expected.insert(2, "last".to_string());
        }
        assert_eq!(rows(&mut db, "SELECT * FROM durable"), expected);
        assert_eq!(rows(&mut db, "SELECT * FROM durable WHERE id=2").get(&2), expected.get(&2));
        assert!(!db.committed_snapshot_receipt(&[23; 32]).unwrap().is_empty());
        drop(db);
        assert_eq!(std::fs::read(&wal).unwrap(), before);
        writer
            .log_entry(&WalEntry::TransactionRollback { lsn: u64::MAX, transaction_id: 99 })
            .unwrap();
        assert!(Connection::open_transactional(&path).is_err());
    }
}
