use kleio::{Connection, QueryResult, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

fn rows(conn: &mut Connection, sql: &str) -> BTreeMap<i64, String> {
    let QueryResult::Data(ds) = conn.query(sql).expect(sql) else {
        panic!("no data for {sql}");
    };
    ds.rows
        .into_iter()
        .map(|r| {
            let [Value::Integer(id), Value::Text(name)] = r.values.as_slice() else {
                panic!("unexpected row in {sql}");
            };
            (*id, name.clone())
        })
        .collect()
}

fn child(path: &Path, mode: &str) -> String {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "worker", "--nocapture"])
        .env("KLEIO_DURABILITY_LOCAL_PATH", path)
        .env("KLEIO_DURABILITY_LOCAL_MODE", mode)
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{mode}: {text}\n{}", String::from_utf8_lossy(&output.stderr));
    text
}

fn crash_case(write_mode: &str, expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("case.db");
    let writer = child(&path, write_mode);
    assert!(writer.contains("before-decision={1: \"updated\", 2: \"inserted\"}"), "{writer}");
    let receipt = child(&path, "read");
    let summary = receipt.lines().find(|line| line.starts_with("observed: ")).unwrap();
    assert!(summary.contains(expected), "{write_mode}: {summary}");
}

#[test]
fn acknowledged_commit_survives_process_exit() {
    crash_case("commit-abrupt", "scan={1: \"updated\", 2: \"inserted\"}");
}

#[test]
fn deliberate_rollback_does_not_resurrect_insert_after_process_exit() {
    crash_case("rollback-abrupt", "scan={1: \"original\"}");
}

#[test]
fn uncommitted_changes_do_not_survive_process_exit() {
    crash_case("abandon-abrupt", "scan={1: \"original\"}");
}

#[test]
fn clean_close_without_commit_does_not_checkpoint_pending_data() {
    crash_case("abandon-clean", "scan={1: \"original\"}");
}

#[test]
fn clean_close_after_commit_positive_control() {
    crash_case("commit-clean", "scan={1: \"updated\", 2: \"inserted\"}");
}

#[test]
fn reopened_primary_key_table_accepts_a_new_unique_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("case.db");
    child(&path, "seed-clean");
    let precondition = child(&path, "read");
    assert!(precondition.contains(r#"scan={1: "original"}"#), "{precondition}");
    child(&path, "reopen-insert");
    let receipt = child(&path, "read");
    assert!(receipt.contains(r#"scan={1: "original", 2: "inserted"}"#), "{receipt}");
}

#[test]
fn explicit_index_persist_positive_control() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("case.db");
    child(&path, "seed-persist");
    child(&path, "reopen-insert");
    let result = child(&path, "read");
    assert!(result.contains(r#"scan={1: "original", 2: "inserted"}"#), "{result}");
}

#[test]
#[ignore = "private subprocess entry point in the isolated test"]
fn worker() {
    let path = std::env::var_os("KLEIO_DURABILITY_LOCAL_PATH").unwrap();
    let mode = std::env::var("KLEIO_DURABILITY_LOCAL_MODE").unwrap();
    if mode == "lease" {
        assert!(matches!(
            Connection::open_transactional(&path),
            Err(kleio::core::common::OxidbError::LockConflict { .. })
        ));
        println!("lease denied");
        return;
    }
    let mut conn = Connection::open_transactional(path).unwrap();
    if mode == "reopen-insert" {
        assert_eq!(
            conn.execute("INSERT INTO durable VALUES (2,'inserted')").unwrap().row_count(),
            1
        );
        return;
    }
    if mode != "read" {
        conn.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
        assert_eq!(
            conn.execute("INSERT INTO durable VALUES (1,'original')").unwrap().row_count(),
            1
        );
        if mode == "seed-persist" {
            conn.persist().unwrap();
            return;
        }
        if mode == "seed-clean" {
            return;
        }
    }
    if mode == "read" {
        let scan = rows(&mut conn, "SELECT id, name FROM durable");
        let pk1 = rows(&mut conn, "SELECT id, name FROM durable WHERE id = 1");
        let pk2 = rows(&mut conn, "SELECT id, name FROM durable WHERE id = 2");
        println!("observed: scan={scan:?}; pk1={pk1:?}; pk2={pk2:?}");
        return;
    }

    if mode.starts_with("delete") {
        conn.execute("BEGIN").unwrap();
        assert_eq!(conn.execute("DELETE FROM durable WHERE id=1").unwrap().row_count(), 1);
        println!("after-delete={:?}", rows(&mut conn, "SELECT id, name FROM durable"));
        if mode.contains("commit") {
            conn.execute("COMMIT").unwrap();
        }
        if mode.contains("rollback") {
            conn.execute("ROLLBACK").unwrap();
        }
        if mode.ends_with("abrupt") {
            std::process::exit(0);
        }
        return;
    }
    conn.execute("BEGIN").unwrap();
    assert_eq!(
        conn.execute("UPDATE durable SET name='updated' WHERE id=1").unwrap().row_count(),
        1
    );
    assert_eq!(conn.execute("INSERT INTO durable VALUES (2,'inserted')").unwrap().row_count(), 1);
    println!("before-decision={:?}", rows(&mut conn, "SELECT id, name FROM durable"));
    if mode.starts_with("commit") {
        conn.execute("COMMIT").unwrap();
    }
    if mode.starts_with("rollback") {
        conn.execute("ROLLBACK").unwrap();
    }
    if mode.ends_with("abrupt") {
        std::process::exit(0);
    }
}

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

/// Escaped in the log, two bytes long, and stored as it is.
const SECOND: &str = "\u{1}\u{e9}\u{7f}";

/// A profile whose log holds two committed rows, that log, and its length after the first.
fn two_committed_rows(profile: &std::path::Path) -> (std::path::PathBuf, Vec<u8>, usize) {
    let wal = profile.join("rows.db.wal");
    let mut db = Connection::open_transactional(profile).unwrap();
    db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO durable VALUES (1,'first')").unwrap();
    let first = std::fs::read(&wal).unwrap().len();
    db.execute(&format!("INSERT INTO durable VALUES (2,'{SECOND}')")).unwrap();
    drop(db);
    let log = std::fs::read(&wal).unwrap();
    (wal, log, first)
}

/// Cut the log after every byte of the second statement, as a crash during its appends does.
#[test]
fn profile_reopens_after_a_crash_at_any_byte_of_the_last_statement() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("torn");
    let (wal, log, first) = two_committed_rows(&profile);
    let scan = "SELECT id, name FROM durable";
    for end in first..=log.len() {
        std::fs::write(&wal, &log[..end]).unwrap();
        let mut expected = BTreeMap::from([(1, "first".to_owned())]);
        if end == log.len() {
            expected.insert(2, SECOND.into());
        }
        let mut db = Connection::open_transactional(&profile).unwrap();
        assert_eq!(rows(&mut db, scan), expected, "cut at {end}");
        // Only the unfinished record is gone, and the log accepts records again.
        let kept = std::fs::read(&wal).unwrap();
        assert!(log[..end].starts_with(&kept), "cut at {end}");
        assert_eq!(db.removed_log_bytes(), (end - kept.len()) as u64, "cut at {end}");
        db.execute("INSERT INTO durable VALUES (3,'third')").unwrap();
        drop(db);
        expected.insert(3, "third".into());
        let mut db = Connection::open_transactional(&profile).unwrap();
        assert_eq!(rows(&mut db, scan), expected, "cut at {end}, reopened");
    }
}

/// Open the profile on `log`, which must be refused and left as it is.
fn assert_refused(profile: &std::path::Path, log: &[u8], damage: &str) {
    let wal = profile.join("rows.db.wal");
    std::fs::write(&wal, log).unwrap();
    assert!(Connection::open_transactional(profile).is_err(), "{damage}");
    assert!(std::fs::read(&wal).unwrap() == log, "{damage}: the log changed");
}

/// Damage is not a torn append. It must not cost an acknowledged row in silence.
#[test]
fn profile_rejects_damage_and_leaves_the_log_alone() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("damaged");
    let (_, log, first) = two_committed_rows(&profile);
    let changed = |changes: &[(usize, u8)]| {
        let mut log = log.clone();
        changes.iter().for_each(|&(index, change)| log[index] ^= change);
        log
    };
    for index in 0..log.len() {
        for change in [0x01, 0x02, 0x04, 0x80, 0xff] {
            let damage = format!("byte {index} changed by {change:#04x}");
            assert_refused(&profile, &changed(&[(index, change)]), &damage);
        }
    }
    // The last commit takes 21 bytes. With another type it reads as an unfinished row.
    let commit = log.len() - 21;
    for index in commit + 1..log.len() {
        for operation in [0x03 ^ 0x01, 0x03 ^ 0x02] {
            let damage = format!("the last commit's type and byte {index}");
            assert_refused(&profile, &changed(&[(commit, operation), (index, 0x01)]), &damage);
        }
    }
    // A longer length swallows the commit behind it.
    for index in first + 17..first + 60 {
        for byte in commit..log.len() {
            let damage = format!("byte {index} of the last row and byte {byte} of its commit");
            assert_refused(&profile, &changed(&[(index, 0x01), (byte, 0x01)]), &damage);
        }
    }
    for fill in [0x00, 0x01, 0xff] {
        for start in 0..log.len() {
            let mut log = log.clone();
            log[start..].fill(fill);
            assert_refused(&profile, &log, &format!("{fill:#04x} from byte {start}"));
        }
    }
    assert_refused(&profile, &[&log[..], &[0xff]].concat(), "a stray byte");
    assert!(!profile.join("rows.db").exists());
    assert!(!profile.join("rows.tmp").exists());
}

/// A log that the profile does not admit stays whole, also when its end is torn.
#[test]
fn profile_validates_the_rows_before_it_removes_a_torn_record() {
    let dir = tempfile::tempdir().unwrap();
    let (decimal, plain) = (dir.path().join("decimal"), dir.path().join("plain"));
    let mut db = Connection::open_decimal_transactional(&decimal).unwrap();
    db.execute("CREATE TABLE prices (id INTEGER PRIMARY KEY, price DECIMAL(6,2))").unwrap();
    drop(db);
    drop(Connection::open_transactional(&plain).unwrap());
    let mut log = std::fs::read(decimal.join("rows.db.wal")).unwrap();
    log.extend([0x03, 0xff]);
    assert_refused(&plain, &log, "a decimal table in a plain profile");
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
