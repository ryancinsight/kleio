use super::{child, rows};
use kleio::Connection;
use std::collections::BTreeMap;

#[test]
fn leased_profile_rejects_second_writer_and_legacy_content_without_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("legacy");
    std::fs::create_dir(&legacy).unwrap();
    let old = legacy.join("old.db");
    std::fs::write(&old, b"legacy bytes").unwrap();
    assert!(Connection::open_transactional(&legacy).is_err());
    assert_eq!(std::fs::read(&old).unwrap(), b"legacy bytes");
    assert_eq!(std::fs::read_dir(&legacy).unwrap().count(), 1);

    let profile = dir.path().join("lease");
    let mut first = Connection::open_transactional(&profile).unwrap();
    first.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    assert!(Connection::open_transactional(&profile).is_err());
    assert!(child(&profile, "lease").contains("lease denied"));
    drop(first);
    assert!(Connection::open_transactional(&profile).is_ok());
}

#[test]
fn durable_delete_commit_rollback_and_abandon() {
    for (mode, expected) in [
        ("delete-commit-abrupt", "scan={}"),
        ("delete-rollback-abrupt", "scan={1: \"original\"}"),
        ("delete-abandon-abrupt", "scan={1: \"original\"}"),
        ("delete-abandon-clean", "scan={1: \"original\"}"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("case.db");
        assert!(child(&path, mode).contains("after-delete={}"));
        let receipt = child(&path, "read");
        assert!(receipt.contains(expected), "{mode}: {receipt}");
    }
}

#[test]
fn profile_rolls_back_failed_statement_and_transactional_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("atomic");
    let mut db = Connection::open_transactional(&path).unwrap();
    db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO durable VALUES (1,'seed')").unwrap();
    assert!(db.execute("INSERT INTO durable VALUES (2,'second'), (1,'duplicate')").is_err());
    assert_eq!(rows(&mut db, "SELECT id, name FROM durable"), BTreeMap::from([(1, "seed".into())]));
    assert!(db.execute("CREATE TABLE textkey (id TEXT PRIMARY KEY, name TEXT)").is_err());
    assert!(db.execute("CREATE TABLE unsafe_name (id INTEGER PRIMARY KEY, name TEXT)").is_err());
    assert!(db.execute("UPDATE durable SET id=3 WHERE id=1").is_err());
    assert!(db.execute("DELETE FROM durable").is_err());
    assert!(db.execute("INSERT INTO durable VALUES ('wrongtype','name')").is_err());

    db.execute("BEGIN").unwrap();
    db.execute("CREATE TABLE ephemeral (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO ephemeral VALUES (1,'temp')").unwrap();
    db.execute("ROLLBACK").unwrap();
    assert!(db.query("SELECT id, name FROM ephemeral").is_err());
    drop(db);
    let mut reopened = Connection::open_transactional(&path).unwrap();
    assert_eq!(
        rows(&mut reopened, "SELECT id, name FROM durable"),
        BTreeMap::from([(1, "seed".into())])
    );
    reopened.execute("CREATE TABLE ephemeral (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
}

#[test]
fn read_only_queries_do_not_append_wal_and_persist_retains_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("read");
    let mut db = Connection::open_transactional(&path).unwrap();
    db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO durable VALUES (1,'seed')").unwrap();
    let wal = path.join("rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    assert_eq!(rows(&mut db, "SELECT id, name FROM durable"), BTreeMap::from([(1, "seed".into())]));
    db.persist().unwrap();
    assert_eq!(std::fs::read(&wal).unwrap(), before);
    assert!(!path.join("rows.db").exists());
    assert!(!path.join("oxidb.wal").exists());
}

#[test]
fn profile_retires_ids_and_restores_lsn_across_reopen() {
    use kleio::core::common::traits::DataDeserializer;
    use kleio::core::storage::engine::wal::{WalEntry, WalWriter};
    use std::io::{BufRead, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("sequence");
    let mut db = Connection::open_transactional(&profile).unwrap();
    db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO durable VALUES (1,'seed')").unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO durable VALUES (2,'abandoned')").unwrap();
    drop(db);
    let mut reopened = Connection::open_transactional(&profile).unwrap();
    reopened.execute("INSERT INTO durable VALUES (3,'fresh')").unwrap();
    assert_eq!(
        rows(&mut reopened, "SELECT id, name FROM durable"),
        BTreeMap::from([(1, "seed".into()), (3, "fresh".into())])
    );
    drop(reopened);

    let wal = profile.join("rows.db.wal");
    let mut reader = BufReader::new(std::fs::File::open(&wal).unwrap());
    let mut last_lsn = None;
    let mut last_tx = 0u64;
    let mut last_terminal = false;
    while !reader.fill_buf().unwrap().is_empty() {
        let entry = WalEntry::deserialize(&mut reader).unwrap();
        let (lsn, id, terminal) = match entry {
            WalEntry::Put { lsn, transaction_id, .. }
            | WalEntry::Delete { lsn, transaction_id, .. } => (lsn, transaction_id, false),
            WalEntry::TransactionCommit { lsn, transaction_id, .. }
            | WalEntry::TransactionRollback { lsn, transaction_id, .. } => {
                (lsn, transaction_id, true)
            }
        };
        assert!(id > 0 && id >= last_tx);
        assert!(!last_terminal || id > last_tx);
        assert!(last_lsn.is_none_or(|previous| lsn > previous));
        last_lsn = Some(lsn);
        last_tx = id;
        last_terminal = terminal;
    }
    drop(reader);
    // A CRC-valid reversed decision is still an invalid versioned sequence.
    let writer = WalWriter::new(&profile.join("rows.db"));
    writer
        .log_entry(&WalEntry::TransactionRollback {
            lsn: last_lsn.unwrap() + 1,
            transaction_id: last_tx,
        })
        .unwrap();
    let before = std::fs::read(&wal).unwrap();
    assert!(Connection::open_transactional(&profile).is_err());
    assert_eq!(std::fs::read(&wal).unwrap(), before);
}
