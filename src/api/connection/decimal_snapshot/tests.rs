use super::*;
use crate::core::common::types::Value;
use crate::core::common::types::{Decimal, DecimalType};
use crate::core::indexing::decimal_key::DecimalIndexComparison;
use crate::core::indexing::decimal_snapshot::{
    index_error, prepare, MAX_INDEX_ROWS, MAX_VISIBLE_BYTES, MAX_VISIBLE_ENTRIES,
};
use std::collections::HashSet;

fn decimal(text: &str) -> Decimal {
    Decimal::parse_literal(text).unwrap()
}
fn setup() -> (tempfile::TempDir, Connection, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("CREATE TABLE samples2 (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("INSERT INTO samples VALUES (3,9999999999999999.9999),(2,9999999999999999.9998),(-1,-0.0100),(4,NULL),(5,NULL),(1,9999999999999999.9998)").unwrap();
    db.execute("INSERT INTO samples2 VALUES (33,9999999999999999.9999)").unwrap();
    (dir, db, path)
}

#[test]
fn scoped_snapshot_rebuilds_after_rollback_commit_reopen_and_preserves_profile() {
    use DecimalIndexComparison as C;
    let (_dir, mut db, path) = setup();
    let wal = path.join("rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    db.with_decimal_index_snapshot("samples", "amount", false, |snapshot| {
        assert_eq!(snapshot.table(), "samples");
        assert_eq!(snapshot.column(), "amount");
        assert_eq!(snapshot.descriptor(), DecimalType::new(20, 4).unwrap());
        assert_eq!((snapshot.indexed_rows(), snapshot.null_rows()), (4, 2));
        assert_eq!(snapshot.lookup(C::Ge, Some(decimal("9999999999999999.9998")))?, vec![1, 2, 3]);
        assert_eq!(
            snapshot.lookup(C::Lt, Some(decimal("9999999999999999.99985")))?,
            vec![-1, 1, 2]
        );
        assert_eq!(snapshot.lookup(C::Eq, None)?, Vec::<i64>::new());
        assert_eq!(snapshot.lookup(C::Eq, Some(decimal("9999999999999999.99980")))?, vec![1, 2]);
        assert_eq!(snapshot.lookup(C::Gt, Some(decimal("9999999999999999.99985")))?, vec![3]);
        assert_eq!(snapshot.lookup(C::Le, Some(decimal("9999999999999999.9998")))?, vec![-1, 1, 2]);
        assert_eq!(snapshot.lookup(C::Ne, Some(decimal("9999999999999999.9998")))?, vec![-1, 3]);
        Ok(())
    })
    .unwrap();
    let mut called = false;
    assert!(db
        .with_decimal_index_snapshot("samples", "amount", true, |_| {
            called = true;
            Ok(())
        })
        .is_err());
    assert!(!called);
    assert_eq!(std::fs::read(&wal).unwrap(), before);
    assert!(db.with_decimal_index_snapshot("samples2", "id", false, |_| Ok(())).is_err());
    assert!(db.with_decimal_index_snapshot("sample", "amount", false, |_| Ok(())).is_err());
    assert_eq!(std::fs::read(&wal).unwrap(), before);
    let failed: Result<(), _> = db.with_decimal_index_snapshot("samples", "amount", false, |_| {
        Err(index_error("synthetic callback failure"))
    });
    assert!(failed.is_err());
    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM samples WHERE id=2").unwrap();
    assert!(db.with_decimal_index_snapshot("samples", "amount", true, |_| Ok(())).is_err());
    db.execute("ROLLBACK").unwrap();
    assert!(db.with_decimal_index_snapshot("samples", "amount", true, |_| Ok(())).is_err());
    db.execute("DELETE FROM samples WHERE id=2").unwrap();
    let committed = std::fs::read(&wal).unwrap();
    db.with_decimal_index_snapshot("samples", "amount", true, |snapshot| {
        assert_eq!((snapshot.indexed_rows(), snapshot.null_rows()), (3, 2));
        assert_eq!(snapshot.lookup(C::Ge, Some(decimal("9999999999999999.9998")))?, vec![1, 3]);
        Ok(())
    })
    .unwrap();
    assert_eq!(std::fs::read(&wal).unwrap(), committed);
    assert!(std::fs::read_dir(path.join("indexes")).unwrap().next().is_none());
    drop(db);
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.with_decimal_index_snapshot("samples", "amount", true, |snapshot| {
        assert_eq!(snapshot.lookup(C::Ne, Some(decimal("0")))?, vec![-1, 1, 3]);
        assert_eq!(snapshot.null_rows(), 2);
        Ok(())
    })
    .unwrap();
    assert_eq!(std::fs::read(&wal).unwrap(), committed);
    assert!(db
        .execute("CREATE TABLE bad (id INTEGER PRIMARY KEY,amount DECIMAL(20,4) UNIQUE)")
        .is_err());
}

#[test]
fn prepared_near_cap_and_sorted_keys_large_duplicate_group() {
    use DecimalIndexComparison as C;
    // Build through actual leased SQL. Equal values retain one compact key
    // and signed integer locator per canonical row.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("BEGIN").unwrap();
    let mut expected = Vec::new();
    for i in 0..MAX_INDEX_ROWS {
        let id = if i == 0 {
            i64::MIN
        } else if i == 1 {
            i64::MAX
        } else {
            i as i64 - 512
        };
        db.execute_with_params(
            "INSERT INTO samples VALUES (?,?)",
            &[Value::Integer(id), Value::Decimal(decimal("1.0000"))],
        )
        .unwrap();
        expected.push(id);
    }
    db.execute("COMMIT").unwrap();
    expected.sort_unstable();
    db.with_decimal_index_snapshot("samples", "amount", false, |snapshot| {
        assert_eq!(snapshot.indexed_rows(), MAX_INDEX_ROWS);
        assert_eq!(snapshot.lookup(C::Eq, Some(decimal("1")))?, expected);
        assert_eq!(snapshot.lookup(C::Lt, Some(decimal("1")))?, Vec::<i64>::new());
        Ok(())
    })
    .unwrap();
    assert!(db.with_decimal_index_snapshot("samples", "amount", true, |_| Ok(())).is_err());
    db.execute("INSERT INTO samples VALUES (100000,NULL)").unwrap();
    let before = std::fs::read(path.join("rows.db.wal")).unwrap();
    assert!(db.with_decimal_index_snapshot("samples", "amount", false, |_| Ok(())).is_err());
    assert_eq!(std::fs::read(path.join("rows.db.wal")).unwrap(), before);
}

#[test]
fn borrowed_preflight_rejects_foreign_locator_and_malformed_catalog() {
    let (_dir, db, path) = setup();
    let committed: HashSet<_> = db
        .executor
        .transaction_manager
        .get_committed_tx_ids_snapshot()
        .into_iter()
        .map(|id| id.0)
        .collect();
    let mut rows: Vec<_> = db
        .executor
        .store
        .read()
        .unwrap()
        .visible_rows(0, &committed)
        .map(|(key, value)| (key.to_vec(), value.to_vec()))
        .collect();
    let before = std::fs::read(path.join("rows.db.wal")).unwrap();
    let prepare_rows = |rows: &Vec<(Vec<u8>, Vec<u8>)>| {
        prepare(
            rows.iter().map(|(key, value)| (key.as_slice(), value.as_slice())),
            "samples",
            "amount",
            false,
        )
    };
    assert!(prepare_rows(&rows).is_ok());
    let row_index = rows.iter().position(|(key, _)| key.starts_with(b"samples_pk_")).unwrap();
    let original = rows[row_index].0.clone();
    rows[row_index].0 = b"foreign_pk_id_17".to_vec();
    assert!(prepare_rows(&rows).is_err());
    rows[row_index].0 = original;
    let schema_index = rows.iter().position(|(key, _)| key == b"schema:samples").unwrap();
    rows[schema_index].1 = b"{}".to_vec();
    assert!(prepare_rows(&rows).is_err());
    assert_eq!(std::fs::read(path.join("rows.db.wal")).unwrap(), before);
    let count_exceed = std::iter::repeat_n((&b"x"[..], &b""[..]), MAX_VISIBLE_ENTRIES + 1);
    assert!(prepare(count_exceed, "samples", "amount", false).is_err());
    // The same borrowed byte region is counted each visit, proving the
    // preflight checks cumulative bytes without allocating those copies.
    let sample = [0u8; 1024];
    let bytes_exceed =
        std::iter::repeat_n((&b"x"[..], sample.as_slice()), MAX_VISIBLE_BYTES / 1024 + 1);
    assert!(prepare(bytes_exceed, "samples", "amount", false).is_err());
}

#[test]
#[ignore = "guarded synthetic subprocess for environment-scoped scratch isolation"]
fn decimal_snapshot_temp_env_worker() {
    let Some(raw) = std::env::var_os("KLEIO_SYNTHETIC_DECIMAL_SNAPSHOT_PROFILE") else {
        return;
    };
    let Ok(nonce) = std::env::var("KLEIO_SYNTHETIC_DECIMAL_SNAPSHOT_NONCE") else {
        return;
    };
    let raw_path = std::path::PathBuf::from(raw);
    let parent = raw_path.parent().unwrap();
    assert_eq!(raw_path.file_name().unwrap(), "profile");
    assert!(nonce.starts_with("kleio-snapshot-env-"));
    assert_eq!(parent.file_name().unwrap(), nonce.as_str());
    let marker = parent.join("fixture-marker");
    assert!(std::fs::symlink_metadata(&marker).unwrap().file_type().is_file());
    assert_eq!(std::fs::read(&marker).unwrap(), nonce.as_bytes());
    assert!(std::fs::symlink_metadata(&raw_path).unwrap().file_type().is_dir());
    let path = raw_path.canonicalize().unwrap();
    assert_eq!(path, parent.canonicalize().unwrap().join("profile"));
    assert_eq!(std::env::temp_dir().canonicalize().unwrap(), path);
    for name in ["TEMP", "TMP", "TMPDIR"] {
        let configured = std::path::PathBuf::from(std::env::var_os(name).unwrap());
        assert_eq!(configured.canonicalize().unwrap(), path);
    }
    assert_eq!(std::fs::read(path.join("manifest")).unwrap(), b"KLEIO_SQL_TX_V2_DECIMAL\n");
    let before = std::fs::read(path.join("rows.db.wal")).unwrap();
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.with_decimal_index_snapshot::<()>("samples", "amount", false, |snapshot| {
        assert_eq!(snapshot.lookup(DecimalIndexComparison::Eq, Some(decimal("1")))?, vec![1, 2]);
        assert_eq!(std::fs::read(path.join("rows.db.wal")).unwrap(), before);
        // Exit INSIDE the live callback: neither the connection nor the
        // snapshot may run a destructor. A temp-file-backed alternative
        // would leave its live scratch artifact inside the profile.
        eprintln!("SYNTHETIC LIVE SNAPSHOT WORKER VERIFIED");
        std::process::exit(0);
    })
    .unwrap();
    // Callback must never return in this guarded worker.
    std::process::exit(1);
}

#[test]
fn custom_temp_inside_profile_does_not_create_snapshot_sidecars() {
    let dir = tempfile::Builder::new().prefix("kleio-snapshot-env-").tempdir().unwrap();
    let path = dir.path().join("profile");
    let nonce = dir.path().file_name().unwrap().to_str().unwrap().to_owned();
    std::fs::write(dir.path().join("fixture-marker"), nonce.as_bytes()).unwrap();
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("INSERT INTO samples VALUES (1,1.0000),(2,1.0000)").unwrap();
    drop(db);
    let listing = || {
        let mut names = std::fs::read_dir(&path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let before = listing();
    let wal = std::fs::read(path.join("rows.db.wal")).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "api::connection::decimal_snapshot::tests::decimal_snapshot_temp_env_worker",
            "--nocapture",
        ])
        .env("KLEIO_SYNTHETIC_DECIMAL_SNAPSHOT_PROFILE", &path)
        .env("KLEIO_SYNTHETIC_DECIMAL_SNAPSHOT_NONCE", &nonce)
        .env("TEMP", &path)
        .env("TMP", &path)
        .env("TMPDIR", &path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("SYNTHETIC LIVE SNAPSHOT WORKER VERIFIED")
    );
    assert_eq!(listing(), before);
    assert_eq!(std::fs::read(path.join("rows.db.wal")).unwrap(), wal);
    let mut db = Connection::open_decimal_transactional(&path).unwrap();
    db.with_decimal_index_snapshot("samples", "amount", false, |snapshot| {
        assert_eq!(snapshot.lookup(DecimalIndexComparison::Eq, Some(decimal("1")))?, vec![1, 2]);
        Ok(())
    })
    .unwrap();
}
