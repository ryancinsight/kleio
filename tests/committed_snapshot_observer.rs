use kleio::core::common::types::Decimal;
use kleio::{CommittedSnapshot, Connection, QueryResult, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

const KEY: [u8; 32] = [0x91; 32]; // Synthetic test only, not a production key.

fn connect(path: &Path, mode: &str) -> Connection {
    match mode {
        "v1" => Connection::open_transactional(path),
        "v2" => Connection::open_decimal_transactional(path),
        "v3" => Connection::open_indexed_decimal_transactional(path),
        _ => panic!("unexpected fixture mode"),
    }
    .unwrap()
}

fn amount(mode: &str, id: i64) -> Value {
    if id == 4 {
        return Value::Null;
    }
    if mode == "v1" {
        Value::Integer(if id < 0 { -1 } else { 9_007_199_254_740_990 + id })
    } else {
        let coef = if id < 0 { -1 } else { 99999999999999999994_i128 + i128::from(id) };
        Value::Decimal(Decimal::from_coefficient(coef, 4).unwrap())
    }
}

fn seed_row(db: &mut Connection, mode: &str, id: i64, memo: &str) {
    db.execute_with_params(
        "INSERT INTO Samples VALUES (?,?,?)",
        &[Value::Integer(id), amount(mode, id), Value::Text(memo.into())],
    )
    .unwrap();
}

fn pending(db: &mut Connection, mode: &str, inserted: i64, memo: &str, deleted: i64) {
    db.begin_transaction().unwrap();
    db.execute_with_params("UPDATE Samples SET memo=? WHERE id=2", &[Value::Text(memo.into())])
        .unwrap();
    db.execute_with_params("DELETE FROM Samples WHERE id=?", &[Value::Integer(deleted)]).unwrap();
    seed_row(db, mode, inserted, memo);
}

fn wait_for(path: &Path) {
    let start = Instant::now();
    while !path.is_file() {
        assert!(
            start.elapsed() < Duration::from_secs(40),
            "timeout waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn stage(db: &Connection, root: &Path, name: &str) {
    let receipt = db.committed_snapshot_receipt(&KEY).unwrap();
    let tmp = root.join("ipc").join("receipt.tmp");
    let target = root.join("ipc").join(format!("{name}.receipt"));
    std::fs::write(&tmp, receipt).unwrap();
    std::fs::rename(tmp, &target).unwrap();
    wait_for(&root.join("ipc").join(format!("{name}.ack")));
}

#[test]
#[ignore = "synthetic subprocess fixture only"]
fn observer_writer_worker() {
    let (Ok(path), Ok(nonce), Ok(mode)) = (
        std::env::var("KLEIO_OBSERVER_FIXTURE"),
        std::env::var("KLEIO_OBSERVER_NONCE"),
        std::env::var("KLEIO_OBSERVER_MODE"),
    ) else {
        return;
    };
    assert!(matches!(mode.as_str(), "v1" | "v2" | "v3" | "v3-growth"));
    let root = std::path::PathBuf::from(path);
    assert!(nonce.starts_with("kleio-observer-") && root.file_name().unwrap() == nonce.as_str());
    assert!(std::fs::symlink_metadata(&root).unwrap().file_type().is_dir());
    let root = root.canonicalize().unwrap();
    assert_eq!(root.parent(), Some(std::env::temp_dir().canonicalize().unwrap().as_path()));
    assert_eq!(root.file_name().unwrap(), nonce.as_str());
    assert!(std::fs::symlink_metadata(root.join("fixture-marker")).unwrap().file_type().is_file());
    assert_eq!(std::fs::read(root.join("fixture-marker")).unwrap(), nonce.as_bytes());
    assert!(std::fs::symlink_metadata(root.join("ipc")).unwrap().file_type().is_dir());
    assert_eq!(root.join("ipc").canonicalize().unwrap(), root.join("ipc"));
    let profile = root.join("profile");
    assert!(!profile.exists());
    if mode == "v3-growth" {
        growth_worker(&root, &profile);
    }
    let mut db = connect(&profile, &mode);
    let kind = if mode == "v1" { "INTEGER" } else { "DECIMAL(20,4)" };
    db.execute(&format!("CREATE TABLE Samples (id INTEGER PRIMARY KEY,amount {kind},memo TEXT)"))
        .unwrap();
    db.execute("CREATE TABLE Empty (id INTEGER PRIMARY KEY)").unwrap();
    db.execute("CREATE TABLE Samples2 (id INTEGER PRIMARY KEY,memo TEXT)").unwrap();
    db.execute("INSERT INTO Samples2 VALUES (2,'sibling')").unwrap();
    db.begin_transaction().unwrap();
    for id in [-5, 2, 3, 4] {
        seed_row(&mut db, &mode, id, "seed");
    }
    db.commit().unwrap();
    if mode == "v3" {
        db.execute("CREATE INDEX AmountIndex ON Samples (amount)").unwrap();
    }
    stage(&db, &root, "before");
    pending(&mut db, &mode, 5, "committed", 3);
    stage(&db, &root, "pending");
    db.commit().unwrap();
    stage(&db, &root, "committed");
    // Remove a different committed row and add a new NULL-free row.
    pending(&mut db, &mode, 1, "rollback", 4);
    stage(&db, &root, "rollback_pending");
    db.rollback().unwrap();
    stage(&db, &root, "rollback");
    pending(&mut db, &mode, 1, "abandoned", 4);
    stage(&db, &root, "abandon_pending");
    eprintln!("SYNTHETIC OBSERVER WRITER {mode}");
    std::process::exit(0);
}

// The public documented admission limit, independent of the implementation constant.
const OBSERVER_PREFIX_BOUND: u64 = 16 * 1024 * 1024;

fn growth_worker(root: &Path, profile: &Path) -> ! {
    let mut db = connect(profile, "v3");
    db.execute("CREATE TABLE sample (id INTEGER PRIMARY KEY, memo TEXT)").unwrap();
    db.execute("INSERT INTO sample VALUES (1,'seed')").unwrap();
    stage(&db, root, "growth_before");
    db.begin_transaction().unwrap();
    db.execute("UPDATE sample SET memo='committed' WHERE id=1").unwrap();
    stage(&db, root, "growth_pending");
    db.commit().unwrap();
    stage(&db, root, "growth_committed");

    let wal = profile.join("rows.db.wal");
    let filler = "g".repeat(256 * 1024);
    let mut updates = 0;
    while std::fs::metadata(&wal).unwrap().len() <= OBSERVER_PREFIX_BOUND {
        assert!(updates < 70, "healthy SQL writes did not grow WAL");
        db.execute_with_params(
            "UPDATE sample SET memo=? WHERE id=1",
            &[Value::Text(format!("{updates}:{filler}"))],
        )
        .unwrap();
        updates += 1;
    }
    let bytes = std::fs::metadata(&wal).unwrap().len();
    let refused = db.committed_snapshot_receipt(&KEY).unwrap_err();
    assert!(refused.to_string().contains("exceeds 16 MiB receipt bound"));
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), bytes);
    // Commit after refusal, then abandon another update without destructors.
    db.execute("UPDATE sample SET memo='latest' WHERE id=1").unwrap();
    db.begin_transaction().unwrap();
    db.execute("UPDATE sample SET memo='abandoned' WHERE id=1").unwrap();
    eprintln!("SYNTHETIC OBSERVER WRITER v3-growth");
    std::process::exit(0);
}

fn profile_bytes(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut snapshot = BTreeMap::new();
    for entry in std::fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if entry.file_type().unwrap().is_dir() {
            assert_eq!(name, "indexes");
            assert!(std::fs::read_dir(entry.path()).unwrap().next().is_none());
            snapshot.insert(name, Vec::new());
        } else if name == "writer.lock" {
            // Windows whole-file writer lease forbids reading its bytes.
            // Observe metadata without taking or opening the lock.
            let meta = entry.metadata().unwrap();
            snapshot.insert(
                name,
                format!("{}:{:?}", meta.len(), meta.modified().unwrap()).into_bytes(),
            );
        } else {
            snapshot.insert(name, std::fs::read(entry.path()).unwrap());
        }
    }
    snapshot
}

fn assert_snapshot(snapshot: &CommittedSnapshot, mode: &str, committed: bool) {
    assert_eq!(
        snapshot.tables().keys().map(String::as_str).collect::<Vec<_>>(),
        ["Empty", "Samples", "Samples2"]
    );
    let empty = snapshot.table("Empty").unwrap();
    assert_eq!(empty.columns, ["id"]);
    assert!(empty.rows.is_empty());
    assert_eq!(
        snapshot.table("Samples2").unwrap().rows[0].values,
        [Value::Integer(2), Value::Text("sibling".into())]
    );
    let table = snapshot.table("Samples").unwrap();
    assert_eq!(table.columns, ["id", "amount", "memo"]);
    let expected = if committed { [-5, 2, 4, 5] } else { [-5, 2, 3, 4] };
    assert_eq!(table.rows.len(), expected.len());
    for (row, id) in table.rows.iter().zip(expected) {
        assert_eq!(row.values[0], Value::Integer(id));
        match (&row.values[1], amount(mode, id)) {
            (Value::Decimal(actual), Value::Decimal(expected)) => assert_eq!(
                (actual.coefficient(), actual.scale()),
                (expected.coefficient(), expected.scale())
            ),
            (actual, expected) => assert_eq!(*actual, expected),
        }
        let memo = if committed && matches!(id, 2 | 5) { "committed" } else { "seed" };
        assert_eq!(row.values[2], Value::Text(memo.into()));
    }
}

struct OwnedChild(Option<std::process::Child>);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl OwnedChild {
    fn wait_for_exit(&mut self) -> std::process::Output {
        let start = Instant::now();
        loop {
            if self.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                // Only consume the child once it has actually exited.
                // On timeout Drop still owns it and kills/reaps it.
                return self.0.take().unwrap().wait_with_output().unwrap();
            }
            assert!(start.elapsed() < Duration::from_secs(40), "timeout waiting for writer exit");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_for_stage(&mut self, path: &Path) {
        let start = Instant::now();
        while !path.is_file() {
            if self.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                let output = self.0.take().unwrap().wait_with_output().unwrap();
                panic!("synthetic writer exited early: {output:?}");
            }
            assert!(
                start.elapsed() < Duration::from_secs(40),
                "timeout waiting for {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn separate_process_observes_exact_acknowledged_prefix_across_all_profiles() {
    for mode in ["v1", "v2", "v3"] {
        let dir = tempfile::Builder::new().prefix("kleio-observer-").tempdir().unwrap();
        let root = dir.path();
        let nonce = root.file_name().unwrap().to_str().unwrap();
        std::fs::write(root.join("fixture-marker"), nonce.as_bytes()).unwrap();
        std::fs::create_dir(root.join("ipc")).unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "observer_writer_worker", "--nocapture"])
            .env("KLEIO_OBSERVER_FIXTURE", root)
            .env("KLEIO_OBSERVER_NONCE", nonce)
            .env("KLEIO_OBSERVER_MODE", mode)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = OwnedChild(Some(child));
        let profile = root.join("profile");
        let mut first = Vec::new();
        let mut before_id = 0;
        let mut committed_id = 0;
        let mut last_boundary = 0;
        for name in
            ["before", "pending", "committed", "rollback_pending", "rollback", "abandon_pending"]
        {
            let path = root.join("ipc").join(format!("{name}.receipt"));
            child.wait_for_stage(&path);
            assert!(child.0.as_mut().unwrap().try_wait().unwrap().is_none());
            let receipt = std::fs::read(path).unwrap();
            let files = profile_bytes(&profile);
            let json: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
            let boundary = json["claim"]["bytes"].as_u64().unwrap();
            assert!(boundary > last_boundary);
            assert_eq!(boundary, files["rows.db.wal"].len() as u64);
            last_boundary = boundary;
            let snapshot = CommittedSnapshot::open(&profile, &receipt, &KEY).unwrap();
            let changed = !matches!(name, "before" | "pending");
            assert_snapshot(&snapshot, mode, changed);
            match name {
                "before" => {
                    first = receipt;
                    before_id = snapshot.transaction();
                    assert!(before_id > 0);
                }
                "pending" => assert_eq!(snapshot.transaction(), before_id),
                "committed" => {
                    committed_id = snapshot.transaction();
                    assert!(committed_id > before_id);
                }
                _ => assert_eq!(snapshot.transaction(), committed_id),
            }
            let old = CommittedSnapshot::open(&profile, &first, &KEY).unwrap();
            assert_snapshot(&old, mode, false);
            assert_eq!(old.transaction(), before_id);
            assert_eq!(
                files,
                profile_bytes(&profile),
                "observer changed profile files: {mode}/{name}"
            );
            std::fs::write(root.join("ipc").join(format!("{name}.ack")), b"ok").unwrap();
        }
        let output = child.wait_for_exit();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains(&format!("SYNTHETIC OBSERVER WRITER {mode}")));
        let abandoned_receipt = std::fs::read(root.join("ipc/abandon_pending.receipt")).unwrap();
        let files = profile_bytes(&profile);
        assert!(std::fs::read(profile.join("writer.lock")).unwrap().is_empty());
        assert_snapshot(
            &CommittedSnapshot::open(&profile, &abandoned_receipt, &KEY).unwrap(),
            mode,
            true,
        );
        assert_eq!(files, profile_bytes(&profile));
        let db = connect(&profile, mode);
        let receipt = db.committed_snapshot_receipt(&KEY).unwrap();
        let snapshot = CommittedSnapshot::open(&profile, &receipt, &KEY).unwrap();
        assert_eq!(snapshot.transaction(), committed_id);
        assert_snapshot(&snapshot, mode, true);
    }
}

fn assert_growth_snapshot(snapshot: &CommittedSnapshot, expected: &str) {
    assert_eq!(snapshot.tables().len(), 1);
    let table = snapshot.table("sample").unwrap();
    assert_eq!(table.columns, ["id", "memo"]);
    assert_eq!(table.rows.len(), 1);
    assert_eq!(table.rows[0].values, [Value::Integer(1), Value::Text(expected.into())]);
}

#[test]
fn old_bounded_receipts_and_writer_recovery_survive_abrupt_exit_after_wal_growth() {
    let dir = tempfile::Builder::new().prefix("kleio-observer-").tempdir().unwrap();
    let root = dir.path();
    let nonce = root.file_name().unwrap().to_str().unwrap();
    std::fs::write(root.join("fixture-marker"), nonce.as_bytes()).unwrap();
    std::fs::create_dir(root.join("ipc")).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "observer_writer_worker", "--nocapture"])
        .env("KLEIO_OBSERVER_FIXTURE", root)
        .env("KLEIO_OBSERVER_NONCE", nonce)
        .env("KLEIO_OBSERVER_MODE", "v3-growth")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = OwnedChild(Some(child));
    let profile = root.join("profile");
    let mut receipts = Vec::new();
    for (name, expected) in
        [("growth_before", "seed"), ("growth_pending", "seed"), ("growth_committed", "committed")]
    {
        let path = root.join("ipc").join(format!("{name}.receipt"));
        child.wait_for_stage(&path);
        let receipt = std::fs::read(path).unwrap();
        let snapshot = CommittedSnapshot::open(&profile, &receipt, &KEY).unwrap();
        assert_growth_snapshot(&snapshot, expected);
        receipts.push((receipt, expected, snapshot.transaction()));
        std::fs::write(root.join("ipc").join(format!("{name}.ack")), b"ok").unwrap();
    }
    assert_eq!(receipts[0].2, receipts[1].2);
    assert!(receipts[2].2 > receipts[0].2);
    let output = child.wait_for_exit();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("SYNTHETIC OBSERVER WRITER v3-growth"));
    assert!(std::fs::metadata(profile.join("rows.db.wal")).unwrap().len() > OBSERVER_PREFIX_BOUND);
    let physical = profile_bytes(&profile);
    for (receipt, expected, tx) in &receipts {
        let snapshot = CommittedSnapshot::open(&profile, receipt, &KEY).unwrap();
        assert_eq!(snapshot.transaction(), *tx);
        assert_growth_snapshot(&snapshot, expected);
    }
    assert_eq!(profile_bytes(&profile), physical);
    let mut db = connect(&profile, "v3");
    let QueryResult::Data(rows) = db.query("SELECT id,memo FROM sample WHERE id=1").unwrap() else {
        panic!("expected committed SQL row");
    };
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.rows[0].values, [Value::Integer(1), Value::Text("latest".into())]);
    let refused = db.committed_snapshot_receipt(&KEY).unwrap_err();
    assert!(refused.to_string().contains("exceeds 16 MiB receipt bound"));
    for (receipt, expected, tx) in &receipts {
        let snapshot = CommittedSnapshot::open(&profile, receipt, &KEY).unwrap();
        assert_eq!(snapshot.transaction(), *tx);
        assert_growth_snapshot(&snapshot, expected);
    }
}
