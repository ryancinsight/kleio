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

// Independent physical-wire oracle: IEEE CRC32 bit recurrence, not the WAL codec.
fn boundary_crc(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 == 0 { 0 } else { 0xedb8_8320 };
        }
    }
    !crc
}

fn boundary_terminal(op: u8, lsn: u64, tx: u64) -> [u8; 21] {
    let mut bytes = [0; 21];
    bytes[0] = op;
    bytes[1..9].copy_from_slice(&lsn.to_le_bytes());
    bytes[9..17].copy_from_slice(&tx.to_le_bytes());
    let crc = boundary_crc(&bytes[..17]);
    bytes[17..].copy_from_slice(&crc.to_le_bytes());
    bytes
}

fn append_boundary(wal: &Path, terminal: &[u8; 21]) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).open(wal).unwrap();
    file.write_all(terminal).unwrap();
    file.sync_all().unwrap();
}

// The suffix must have exactly one admitted Put and exactly one terminal.
// No extra data record, wrapped LSN, or torn tail is permitted.
fn assert_final_boundary(log: &[u8], prefix: &[u8], key: &[u8], commit: bool) {
    let suffix = log.strip_prefix(prefix).expect("previous physical WAL bytes changed");
    assert!(suffix.len() > 17 + 8 + 8 + 4 + 21);
    let put = &suffix[..suffix.len() - 21];
    assert_eq!(put[0], 1);
    assert_eq!(&put[1..9], &(u64::MAX - 2).to_le_bytes());
    assert_eq!(&put[9..17], &81u64.to_le_bytes());
    let length =
        |bytes: &[u8]| usize::try_from(u64::from_be_bytes(bytes.try_into().unwrap())).unwrap();
    let key_len = length(&put[17..25]);
    assert_eq!(key_len, key.len());
    assert_eq!(&put[25..25 + key_len], key);
    let offset = 25 + key_len;
    let value_len = length(&put[offset..offset + 8]);
    assert!(value_len > 0);
    let crc_start = offset + 8 + value_len;
    assert_eq!(put.len(), crc_start + 4);
    assert_eq!(&put[crc_start..], &boundary_crc(&put[..crc_start]).to_le_bytes());
    assert_eq!(
        &suffix[put.len()..],
        &boundary_terminal(if commit { 3 } else { 4 }, u64::MAX - 1, 81)
    );
}

fn boundary_expected(mode: &str) -> Vec<Vec<Value>> {
    if mode == "named-index" {
        use kleio::core::common::types::Decimal;
        return vec![
            vec![
                Value::Integer(1),
                Value::Text("seed".into()),
                Value::Decimal(Decimal::parse_literal("123.45").unwrap()),
            ],
            vec![Value::Integer(2), Value::Text("null".into()), Value::Null],
        ];
    }
    let mut rows = vec![vec![Value::Integer(1), Value::Text("seed".into()), Value::Null]];
    if mode == "commit" {
        rows.push(vec![
            Value::Integer(2),
            Value::Text("last".into()),
            Value::Integer(9_007_199_254_740_993),
        ]);
    }
    rows
}

fn assert_boundary_rows(data: &kleio::api::types::DataSet, expected: &[Vec<Value>]) {
    assert_eq!(data.columns, ["id", "name", "amount"]);
    assert_eq!(data.rows.len(), expected.len(), "cardinality before sorting");
    let mut actual: Vec<_> = data.rows.iter().map(|row| &row.values).collect();
    actual.sort_unstable_by_key(|row| match row.first() {
        Some(Value::Integer(id)) => *id,
        _ => panic!("not a typed primary key"),
    });
    for (actual, expected) in actual.into_iter().zip(expected) {
        assert_eq!(actual, expected);
        if let Value::Decimal(expected) = expected[2] {
            let Value::Decimal(actual) = actual[2] else { panic!("Decimal type lost") };
            assert_eq!(
                (actual.coefficient(), actual.scale()),
                (expected.coefficient(), expected.scale())
            );
        }
    }
}

fn assert_boundary_query(db: &mut Connection, sql: &str, expected: &[Vec<Value>]) {
    let QueryResult::Data(data) = db.query(sql).unwrap() else { panic!("expected tabular result") };
    assert_boundary_rows(&data, expected);
}

const BOUNDARY_KEY: [u8; 32] = [23; 32];

fn open_boundary(profile: &Path, mode: &str) -> Connection {
    if mode == "named-index" {
        Connection::open_indexed_decimal_transactional(profile).unwrap()
    } else {
        Connection::open_transactional(profile).unwrap()
    }
}

#[test]
#[ignore = "only invoked against a marked synthetic near-LSN fixture"]
fn boundary_worker() {
    let root = std::path::PathBuf::from(std::env::var_os("KLEIO_BOUNDARY_ROOT").unwrap());
    assert_eq!(
        std::fs::read(root.join("boundary-marker")).unwrap(),
        root.file_name().unwrap().to_str().unwrap().as_bytes()
    );
    let mode = std::env::var("KLEIO_BOUNDARY_MODE").unwrap();
    let mut db = open_boundary(&root.join("leased"), &mode);
    match mode.as_str() {
        "named-index" => {
            db.execute("CREATE INDEX AmountIndex ON durable (amount)").unwrap();
        }
        "implicit" => {
            assert!(db
                .execute("INSERT INTO durable VALUES (2,'last',9007199254740993),(3,'extra',4)")
                .is_err());
        }
        "commit" | "rollback" | "overflow" => {
            db.execute("BEGIN").unwrap();
            assert_eq!(
                db.execute("INSERT INTO durable VALUES (2,'last',9007199254740993)")
                    .unwrap()
                    .row_count(),
                1
            );
            assert_boundary_query(&mut db, "SELECT * FROM durable", &boundary_expected("commit"));
            match mode.as_str() {
                "commit" => {
                    db.execute("COMMIT").unwrap();
                }
                "rollback" => {
                    db.execute("ROLLBACK").unwrap();
                }
                "overflow" => {
                    assert!(db.execute("DELETE FROM durable WHERE id=1").is_err());
                }
                _ => unreachable!(),
            }
        }
        _ => panic!("unexpected near-limit worker mode"),
    }
    assert_boundary_query(&mut db, "SELECT * FROM durable", &boundary_expected(&mode));
    // Writer-issued receipt after the actual returned decision, before abrupt exit.
    std::fs::write(root.join("receipt"), db.committed_snapshot_receipt(&BOUNDARY_KEY).unwrap())
        .unwrap();
    std::process::exit(0);
}

fn run_boundary_worker(root: &Path, mode: &str) {
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};
    struct ChildGuard(Option<Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(child) = self.0.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let stdout = root.join("worker-stdout");
    let stderr = root.join("worker-stderr");
    let mut worker = ChildGuard(Some(
        Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "boundary_worker", "--nocapture"])
            .env("KLEIO_BOUNDARY_ROOT", root)
            .env("KLEIO_BOUNDARY_MODE", mode)
            .stdout(Stdio::from(std::fs::File::create(&stdout).unwrap()))
            .stderr(Stdio::from(std::fs::File::create(&stderr).unwrap()))
            .spawn()
            .unwrap(),
    ));
    let start = Instant::now();
    let status = loop {
        if let Some(status) = worker.0.as_mut().unwrap().try_wait().unwrap() {
            worker.0.take(); // Already reaped; do not retain or signal it.
            break status;
        }
        assert!(start.elapsed() < Duration::from_secs(40), "timeout waiting for {mode} worker");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(
        status.success(),
        "{mode}: stdout={} stderr={}",
        std::fs::read_to_string(stdout).unwrap(),
        std::fs::read_to_string(stderr).unwrap()
    );
}

// Include directories and every ordinary file byte. Windows' exclusive writer
// lease bars reads of its locked root marker; verify that marker's empty-file
// contract and modification time while live, and read its bytes when closed.
#[derive(Debug, PartialEq, Eq)]
enum BoundaryFile {
    Directory,
    Bytes(Vec<u8>),
    LockedMarker { modified: std::time::SystemTime },
}

fn boundary_profile_files(
    profile: &Path,
    lease_live: bool,
) -> BTreeMap<std::path::PathBuf, BoundaryFile> {
    fn visit(
        root: &Path,
        directory: &Path,
        lease_live: bool,
        output: &mut BTreeMap<std::path::PathBuf, BoundaryFile>,
    ) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_owned();
            let kind = entry.file_type().unwrap();
            if lease_live && relative == Path::new("writer.lock") {
                assert!(kind.is_file(), "unexpected lease marker type");
                let metadata = entry.metadata().unwrap();
                assert_eq!(metadata.len(), 0, "live writer marker must remain empty");
                output.insert(
                    relative,
                    BoundaryFile::LockedMarker { modified: metadata.modified().unwrap() },
                );
            } else if kind.is_dir() {
                output.insert(relative, BoundaryFile::Directory);
                visit(root, &path, lease_live, output);
            } else {
                assert!(kind.is_file(), "unexpected profile entry");
                output.insert(relative, BoundaryFile::Bytes(std::fs::read(path).unwrap()));
            }
        }
    }
    let mut result = BTreeMap::new();
    visit(profile, profile, lease_live, &mut result);
    result
}

#[test]
fn boundary_snapshot_only_uses_metadata_for_the_live_root_marker() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let live_marker = std::fs::File::create(root.join("writer.lock")).unwrap();
    live_marker.try_lock().unwrap();
    std::fs::create_dir(root.join("nested")).unwrap();
    let nested = Path::new("nested/writer.lock");
    std::fs::write(root.join(nested), b"ordinary file").unwrap();
    let snapshot = boundary_profile_files(root, true);
    assert!(matches!(
        snapshot.get(Path::new("writer.lock")),
        Some(BoundaryFile::LockedMarker { .. })
    ));
    assert_eq!(snapshot.get(nested), Some(&BoundaryFile::Bytes(b"ordinary file".to_vec())));
    std::fs::write(root.join(nested), b"changed file!").unwrap();
    assert_ne!(boundary_profile_files(root, true), snapshot);
    drop(live_marker);
    assert_eq!(
        boundary_profile_files(root, false).get(Path::new("writer.lock")),
        Some(&BoundaryFile::Bytes(Vec::new()))
    );
}

#[test]
fn acknowledged_final_lsn_decisions_recover_after_abrupt_exit() {
    use kleio::api::CommittedSnapshot;
    for mode in ["commit", "rollback", "overflow", "implicit", "named-index"] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        std::fs::write(
            root.join("boundary-marker"),
            root.file_name().unwrap().to_str().unwrap().as_bytes(),
        )
        .unwrap();
        let profile = root.join("leased");
        let wal = profile.join("rows.db.wal");
        let mut db = open_boundary(&profile, mode);
        if mode == "named-index" {
            db.execute(
                "CREATE TABLE durable (id INTEGER PRIMARY KEY,name TEXT,amount DECIMAL(10,2))",
            )
            .unwrap();
            db.execute("INSERT INTO durable VALUES (1,'seed',123.45),(2,'null',NULL)").unwrap();
        } else {
            db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY,name TEXT,amount INTEGER)")
                .unwrap();
            db.execute("INSERT INTO durable VALUES (1,'seed',NULL)").unwrap();
        }
        let earlier_receipt = db.committed_snapshot_receipt(&BOUNDARY_KEY).unwrap();
        drop(db);
        let earlier = CommittedSnapshot::open(&profile, &earlier_receipt, &BOUNDARY_KEY).unwrap();
        let earlier_tx = earlier.transaction();
        let ordinary = std::fs::read(&wal).unwrap();
        let seed_terminal = boundary_terminal(4, u64::MAX - 3, 80);
        append_boundary(&wal, &seed_terminal);
        let prefix = std::fs::read(&wal).unwrap();
        assert_eq!(prefix, [ordinary.as_slice(), seed_terminal.as_slice()].concat());
        run_boundary_worker(root, mode);
        let final_log = std::fs::read(&wal).unwrap();
        let commit = matches!(mode, "commit" | "named-index");
        let final_key = if mode == "named-index" {
            b"catalog:decimal-index:v1".as_slice()
        } else {
            b"durable_pk_id_2".as_slice()
        };
        assert_final_boundary(&final_log, &prefix, final_key, commit);
        let receipt = std::fs::read(root.join("receipt")).unwrap();
        let claim: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
        let claim = &claim["claim"];
        assert_eq!(claim["bytes"].as_u64(), Some(final_log.len() as u64));
        assert_eq!(claim["next_lsn"].as_u64(), Some(u64::MAX));
        let acknowledged = if commit { 81 } else { earlier_tx };
        assert_eq!(claim["latest_commit"].as_u64(), Some(acknowledged));
        let expected = boundary_expected(mode);
        let snapshot = CommittedSnapshot::open(&profile, &receipt, &BOUNDARY_KEY).unwrap();
        assert_eq!(snapshot.transaction(), acknowledged);
        assert_boundary_rows(snapshot.table("durable").unwrap(), &expected);
        assert!(CommittedSnapshot::open(&profile, &receipt, &[24; 32]).is_err());
        assert_eq!(
            CommittedSnapshot::open(&profile, &earlier_receipt, &BOUNDARY_KEY)
                .unwrap()
                .transaction(),
            earlier_tx
        );
        let closed_profile = boundary_profile_files(&profile, false);
        assert_eq!(
            closed_profile.get(Path::new("writer.lock")),
            Some(&BoundaryFile::Bytes(Vec::new()))
        );
        let mut db = open_boundary(&profile, mode);
        assert_boundary_query(&mut db, "SELECT * FROM durable", &expected);
        for id in [1, 2, 3, 99] {
            let only: Vec<_> =
                expected.iter().filter(|row| row[0] == Value::Integer(id)).cloned().collect();
            assert_boundary_query(&mut db, &format!("SELECT * FROM durable WHERE id={id}"), &only);
        }
        let unchanged_profile = boundary_profile_files(&profile, true);
        if mode == "named-index" {
            assert_boundary_query(
                &mut db,
                "SELECT * FROM durable WHERE amount=123.45",
                &expected[..1],
            );
            assert!(db.execute("DROP INDEX AmountIndex").is_err());
            assert_eq!(std::fs::read(&wal).unwrap(), final_log);
            assert_eq!(boundary_profile_files(&profile, true), unchanged_profile);
            assert_boundary_query(
                &mut db,
                "SELECT * FROM durable WHERE amount=123.45",
                &expected[..1],
            );
        }
        for sql in [
            "BEGIN",
            "INSERT INTO durable VALUES (99,'later',1)",
            "UPDATE durable SET name='later' WHERE id=1",
            "DELETE FROM durable WHERE id=1",
            "CREATE TABLE extra (id INTEGER PRIMARY KEY,name TEXT)",
        ] {
            assert!(db.execute(sql).is_err(), "{mode}: {sql}");
            assert_eq!(std::fs::read(&wal).unwrap(), final_log, "{mode}: {sql} mutated WAL");
            assert_boundary_query(&mut db, "SELECT * FROM durable", &expected);
            assert_eq!(db.committed_snapshot_receipt(&BOUNDARY_KEY).unwrap(), receipt);
            assert_eq!(
                boundary_profile_files(&profile, true),
                unchanged_profile,
                "{mode}: {sql} changed profile"
            );
        }
        drop(db);
        assert_eq!(boundary_profile_files(&profile, false), closed_profile);
        assert_eq!(std::fs::read(&wal).unwrap(), final_log);
        // A valid-CRC sentinel is malformed, not a torn record that can be discarded.
        let invalid = boundary_terminal(4, u64::MAX, 82);
        append_boundary(&wal, &invalid);
        let malformed = [final_log.as_slice(), invalid.as_slice()].concat();
        assert!(if mode == "named-index" {
            Connection::open_indexed_decimal_transactional(&profile).is_err()
        } else {
            Connection::open_transactional(&profile).is_err()
        });
        assert_eq!(std::fs::read(&wal).unwrap(), malformed);
        let previous = CommittedSnapshot::open(&profile, &receipt, &BOUNDARY_KEY).unwrap();
        assert_boundary_rows(previous.table("durable").unwrap(), &expected);
    }
}
