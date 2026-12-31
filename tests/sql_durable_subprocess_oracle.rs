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

#[path = "sql_durable_subprocess_oracle/profile_tests.rs"]
mod profile_tests;

#[path = "sql_durable_subprocess_oracle/query_contract_tests.rs"]
mod query_contract_tests;

#[path = "sql_durable_subprocess_oracle/boundary_oracle.rs"]
mod boundary_oracle;
use boundary_oracle::{
    append_boundary, assert_boundary_query, assert_boundary_rows, assert_final_boundary,
    boundary_expected, boundary_terminal,
};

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
