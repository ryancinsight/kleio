//! #205. All writes use a private, synthetic leased v4 profile.
use super::{Connection, LogManager, OxidbError, QueryResult, Value};
use crate::core::query::executor::relational::try_execute_extended_select;
use std::sync::Arc;

const SCAN: &str = "SELECT id, code FROM ledger ORDER BY id";
const SEED: &[(i64, &str)] = &[(1, "base"), (2, "keep")];
const OUTER: &[(i64, &str)] = &[(1, "before"), (2, "keep")];

fn fixture() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    for sql in [
        "CREATE TABLE ledger (id INTEGER PRIMARY KEY, code TEXT UNIQUE)",
        "CREATE INDEX by_code ON ledger (code)",
        "INSERT INTO ledger VALUES (1,'base'),(2,'keep')",
        "BEGIN",
        "UPDATE ledger SET code='before' WHERE id=1",
    ] {
        db.execute(sql).unwrap();
    }
    db.executor.reset_auto_increment("probe.id", 7).unwrap();
    for sql in [
        "SAVEPOINT sp_outer",
        "UPDATE ledger SET code='first' WHERE id=1",
        "SAVEPOINT sp_inner",
        "UPDATE ledger SET code='second' WHERE id=1",
        "DELETE FROM ledger WHERE id=2",
        "INSERT INTO ledger VALUES (3,'temp')",
    ] {
        db.execute(sql).unwrap();
    }
    db.executor.reset_auto_increment("probe.id", 99).unwrap();
    assert_eq!(db.executor.savepoint_undo.len(), 4);
    assert!(db.executor.index_cache_valid);
    (dir, db)
}

fn expected(rows: &[(i64, &str)]) -> Vec<Vec<Value>> {
    rows.iter().map(|&(id, code)| vec![Value::Integer(id), Value::Text(code.into())]).collect()
}

fn values(result: QueryResult) -> Vec<Vec<Value>> {
    let QueryResult::Data(data) = result else { panic!("expected rows") };
    data.rows.into_iter().map(|row| row.values).collect()
}

fn verify(db: &mut Connection, rows: &[(i64, &str)]) {
    assert_eq!(values(db.query(SCAN).unwrap()), expected(rows));
    for code in ["base", "before", "first", "second", "keep", "temp"] {
        let sql = format!("SELECT id, code FROM ledger WHERE code='{code}'");
        let subset: Vec<_> = rows.iter().copied().filter(|&(_, c)| c == code).collect();
        assert_eq!(values(db.query(&sql).unwrap()), expected(&subset), "{sql}");
    }
}

fn reopened(dir: &tempfile::TempDir, rows: &[(i64, &str)]) {
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    assert!(db.executor.index_cache_valid);
    assert!(db.executor.index_manager.read().unwrap().get_index("idx_ledger_code").is_some());
    verify(&mut db, rows);
}

fn deny(db: &mut Connection, successes: u64) {
    db.executor.log_manager = Arc::new(LogManager::with_next_lsn(u64::MAX - 1 - successes));
    let err = db.execute("ROLLBACK TO sp_outer").unwrap_err();
    assert!(
        matches!(&err, OxidbError::Io(e) if e.to_string().contains("sequence exhausted")),
        "{err}"
    );
}

fn blocked(db: &mut Connection) {
    let before = db.executor.log_manager.current_lsn();
    for sql in
        ["COMMIT", "SAVEPOINT extra", "RELEASE sp_outer", "INSERT INTO ledger VALUES (4,'bad')"]
    {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    assert!(db.query(SCAN).is_err());
    assert!(db.commit().is_err());
    assert_eq!(db.executor.log_manager.current_lsn(), before);
}

fn exhaust(successes: u64) {
    let (dir, mut db) = fixture();
    let snapshot = db.snapshot_reader().unwrap();
    db.set_aborted_tx_mode(false);
    deny(&mut db, successes);
    assert!(db.execute("ROLLBACK TO sp_outer").is_err(), "false success on retry");
    assert!(!db.executor.poisoned);
    assert!(!db.executor.index_cache_valid);
    assert_eq!(db.executor.savepoint_undo.len(), 4 - successes as usize);
    assert_eq!(db.executor.get_auto_increment("probe.id"), 99);
    // Inspect the active writer underneath the public aborted-state gate.
    let tokens = crate::core::query::executor::relational::lexer::tokenize(SCAN).unwrap();
    let internal = try_execute_extended_select(&db.executor, &tokens, &[]).unwrap().unwrap();
    let partial: &[(i64, &str)] = match successes {
        0 => &[(1, "second"), (3, "temp")],
        1 => &[(1, "second")],
        2 => &[(1, "second"), (2, "keep")],
        3 => &[(1, "first"), (2, "keep")],
        _ => unreachable!(),
    };
    assert_eq!(values(Connection::execution_result_to_query_result(internal)), expected(partial));
    assert_eq!(values(snapshot.query(SCAN).unwrap()), expected(SEED));
    drop(snapshot);
    assert!(db.execute("ROLLBACK TO sp_inner").is_err());
    blocked(&mut db);
    // The final LSN must remain available through both public paths.
    if successes == 1 {
        db.execute("ROLLBACK").unwrap();
    } else {
        db.rollback().unwrap();
    }
    assert!(db.executor.savepoints.is_empty() && db.executor.savepoint_undo.is_empty());
    verify(&mut db, SEED);
    drop(db);
    reopened(&dir, SEED);
}

#[test]
fn denied_before_first_write() {
    exhaust(0);
}

#[test]
fn denied_after_partial_progress() {
    for done in 1..=3 {
        exhaust(done);
    }
}

#[test]
fn transient_denial_retries_without_spending_a_decision() {
    let (dir, mut db) = fixture();
    let real = Arc::clone(&db.executor.log_manager);
    deny(&mut db, 0);
    db.executor.log_manager = real; // no synthetic LSN reached the store
    blocked(&mut db);
    db.execute("ROLLBACK TO sp_outer").unwrap();
    assert_eq!(db.executor.get_auto_increment("probe.id"), 7);
    verify(&mut db, OUTER);
    db.execute("ROLLBACK TO sp_outer").unwrap();
    db.commit().unwrap();
    drop(db);
    reopened(&dir, OUTER);
}

#[test]
fn uncertain_sync_requires_reopen() {
    uncertain_write(false);
    uncertain_write(true);
}

fn uncertain_write(put: bool) {
    let (dir, mut db) = fixture();
    if put {
        db.execute("UPDATE ledger SET code='last' WHERE id=1").unwrap();
    }
    let wal = dir.path().join("rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    db.executor.store.read().unwrap().fail_next_wal_sync_for_test();
    let err = db.execute("ROLLBACK TO sp_outer").unwrap_err();
    assert!(matches!(&err, OxidbError::Io(e) if e.to_string().contains("synthetic sync")), "{err}");
    let after = std::fs::read(&wal).unwrap();
    assert!(after.starts_with(&before) && after.len() > before.len());
    assert!(db.execute("ROLLBACK TO sp_outer").is_err(), "false success on retry");
    assert!(db.executor.poisoned && !db.executor.index_cache_valid);
    blocked(&mut db);
    assert!(db.rollback().is_err());
    assert!(db.execute("ROLLBACK").is_err());
    assert!(db.snapshot_reader().is_err());
    assert!(db.persist().is_err());
    assert!(db.checkpoint().is_err());
    drop(db);
    assert_eq!(std::fs::read(&wal).unwrap(), after);
    reopened(&dir, SEED);
}

#[test]
fn healthy_nested_control() {
    let (dir, mut db) = fixture();
    db.execute("ROLLBACK TO sp_inner").unwrap();
    verify(&mut db, &[(1, "first"), (2, "keep")]);
    db.execute("ROLLBACK TO sp_outer").unwrap();
    verify(&mut db, OUTER);
    db.execute("ROLLBACK").unwrap();
    verify(&mut db, SEED);
    drop(db);
    reopened(&dir, SEED);
}

#[test]
fn lock_denial_keeps_the_original_undo_buffers() {
    let (dir, mut db) = fixture();
    let store = Arc::clone(&db.executor.store);
    let original = db.executor.savepoint_undo.clone();
    let guard_owner = Arc::clone(&store);
    let fault = std::thread::spawn(move || {
        let _guard = guard_owner.write().unwrap();
        panic!("synthetic poison before any store mutation");
    });
    assert!(fault.join().is_err());
    assert!(matches!(db.execute("ROLLBACK TO sp_outer"), Err(OxidbError::LockTimeout(_))));
    // Only the test knows this guard never touched the store.
    store.clear_poison();
    drop(store);
    assert_eq!(db.executor.savepoint_undo, original);
    assert!(!db.executor.poisoned);
    blocked(&mut db);
    db.execute("ROLLBACK TO sp_outer").unwrap();
    verify(&mut db, OUTER);
    db.commit().unwrap();
    drop(db);
    reopened(&dir, OUTER);
}
