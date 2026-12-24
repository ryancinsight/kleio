use super::*;
use crate::core::common::types::{Decimal, Value};
use crate::core::indexing::decimal_key::DecimalIndexComparison as C;
use crate::core::query::executor::decimal_catalog::CATALOG_KEY;
use crate::core::storage::engine::traits::KeyValueStore;
use crate::core::storage::engine::wal::WalEntry;

fn exact(text: &str) -> Decimal {
    Decimal::parse_literal(text).unwrap()
}

fn setup() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::Builder::new().prefix("kleio-index-catalog-").tempdir().unwrap();
    let path = dir.path().join("profile");
    let mut db = Connection::open_indexed_decimal_transactional(path).unwrap();
    db.execute("CREATE TABLE Samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("CREATE TABLE Samples2 (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("INSERT INTO Samples VALUES (2,9999999999999999.9998),(3,9999999999999999.9999),(-1,-0.0100),(4,NULL),(5,NULL)").unwrap();
    db.execute("INSERT INTO Samples2 VALUES (33,9999999999999999.9999)").unwrap();
    (dir, db)
}

fn lookup(db: &Connection, comparison: C, value: &str) -> Vec<i64> {
    db.with_named_decimal_index("AmountIndex", |index| index.lookup(comparison, Some(exact(value))))
        .unwrap()
}
fn ids(db: &mut Connection, sql: &str) -> Vec<i64> {
    let mut ids: Vec<_> = db
        .query_all(sql)
        .unwrap()
        .into_iter()
        .map(|row| match row.values[0] {
            Value::Integer(id) => Some(id),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .unwrap();
    ids.sort_unstable();
    ids
}

#[test]
fn unique_catalog_commits_rollback_and_exact_named_index() {
    let (dir, mut db) = setup();
    let path = dir.path().join("profile");
    let wal = path.join("rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    assert!(db.create_named_decimal_index("bad-name", "Samples", "amount", true).is_err());
    assert!(db.create_named_decimal_index("AmountIndex", "samples", "amount", true).is_err());
    assert_eq!(before, std::fs::read(&wal).unwrap());
    db.create_named_decimal_index("AmountIndex", "Samples", "amount", true).unwrap();
    assert_eq!(lookup(&db, C::Ge, "9999999999999999.99980"), vec![2, 3]);
    assert_eq!(lookup(&db, C::Lt, "9999999999999999.99985"), vec![-1, 2]);
    assert_eq!(
        db.with_named_decimal_index("AmountIndex", |s| Ok(s.null_primary_keys().to_vec())).unwrap(),
        vec![4, 5]
    );
    let bytes = std::fs::read(&wal).unwrap();
    for _ in 0..20 {
        assert_eq!(lookup(&db, C::Ne, "9999999999999999.9998"), vec![-1, 3]);
    }
    assert_eq!(bytes, std::fs::read(&wal).unwrap());
    assert!(db.create_named_decimal_index("other", "Samples2", "amount", false).is_err());
    assert!(db.execute("INSERT INTO Samples VALUES (6,9999999999999999.9998),(7,0.0000)").is_err());
    assert_eq!(ids(&mut db, "SELECT id FROM Samples"), vec![-1, 2, 3, 4, 5]);
    assert!(db.execute("UPDATE Samples SET amount=9999999999999999.9998 WHERE id=3").is_err());
    assert_eq!(lookup(&db, C::Eq, "9999999999999999.9999"), vec![3]);
    db.execute("UPDATE Samples SET amount=9999999999999999.9998 WHERE id=2").unwrap();
    db.begin_transaction().unwrap();
    db.execute("DELETE FROM Samples WHERE id=2").unwrap();
    db.execute("UPDATE Samples SET amount=1.0000 WHERE id=3").unwrap();
    assert!(db.with_named_decimal_index("AmountIndex", |_| Ok(())).is_err());
    db.rollback().unwrap();
    assert_eq!(lookup(&db, C::Ge, "9999999999999999.9998"), vec![2, 3]);
    db.begin_transaction().unwrap();
    db.execute("INSERT INTO Samples VALUES (9,9999999999999999.9998)").unwrap();
    assert!(db.commit().is_err());
    assert_eq!(ids(&mut db, "SELECT id FROM Samples"), vec![-1, 2, 3, 4, 5]);
    db.execute("DELETE FROM Samples WHERE id=2").unwrap();
    db.execute("UPDATE Samples SET amount=9999999999999999.9998 WHERE id=3").unwrap();
    db.execute("INSERT INTO Samples VALUES (2,NULL)").unwrap();
    let sql_ids = ids(&mut db, "SELECT id FROM Samples WHERE amount >= 9999999999999999.9998");
    assert_eq!(lookup(&db, C::Ge, "9999999999999999.9998"), sql_ids);
    assert_eq!(sql_ids, vec![3]);
    assert_eq!(ids(&mut db, "SELECT id FROM Samples2"), vec![33]);
    assert!(std::fs::read_dir(path.join("indexes")).unwrap().next().is_none());
    drop(db);
    let bytes = std::fs::read(&wal).unwrap();
    assert!(Connection::open_decimal_transactional(&path).is_err());
    assert!(Connection::open_transactional(&path).is_err());
    for filename in ["rows.db", "ROWS.DB", "other.db"] {
        assert!(Connection::open(path.join(filename)).is_err());
    }
    assert_eq!(bytes, std::fs::read(&wal).unwrap());
    let mut db = Connection::open_indexed_decimal_transactional(&path).unwrap();
    assert_eq!(lookup(&db, C::Eq, "9999999999999999.9998"), vec![3]);
    assert_eq!(
        db.with_named_decimal_index("AmountIndex", |s| Ok(s.null_primary_keys().to_vec())).unwrap(),
        vec![2, 4, 5]
    );
    assert_eq!(ids(&mut db, "SELECT id FROM Samples2"), vec![33]);
    assert_eq!(bytes, std::fs::read(&wal).unwrap());
}

#[test]
fn nonunique_catalog_preflight_and_multiple_null() {
    let (dir, mut db) = setup();
    db.execute("INSERT INTO Samples VALUES (1,9999999999999999.9998)").unwrap();
    let wal = dir.path().join("profile/rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    assert!(db.create_named_decimal_index("AmountIndex", "Samples", "amount", true).is_err());
    assert_eq!(before, std::fs::read(&wal).unwrap());
    db.create_named_decimal_index("AmountIndex", "Samples", "amount", false).unwrap();
    assert_eq!(lookup(&db, C::Eq, "9999999999999999.9998"), vec![1, 2]);
    db.execute("INSERT INTO Samples VALUES (6,9999999999999999.9998)").unwrap();
    assert_eq!(lookup(&db, C::Eq, "9999999999999999.9998"), vec![1, 2, 6]);
    assert!(db.with_named_decimal_index("wrong", |_| Ok(())).is_err());
    assert!(db.drop_named_decimal_index("wrong").is_err());
    db.drop_named_decimal_index("AmountIndex").unwrap();
    assert!(db.with_named_decimal_index("AmountIndex", |_| Ok(())).is_err());
    drop(db);
    let mut db =
        Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    assert!(db.with_named_decimal_index("AmountIndex", |_| Ok(())).is_err());
    assert_eq!(ids(&mut db, "SELECT id FROM Samples"), vec![-1, 1, 2, 3, 4, 5, 6]);
    db.create_named_decimal_index("OtherIndex", "Samples2", "amount", true).unwrap();
    assert_eq!(
        db.with_named_decimal_index("OtherIndex", |s| Ok(s
            .nonnull_primary_keys()
            .collect::<Vec<_>>()))
            .unwrap(),
        vec![33]
    );
}

#[test]
fn legacy_versions_cannot_admit_named_catalog_and_bytes_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    for (name, decimal) in [("v1", false), ("v2", true)] {
        let path = dir.path().join(name);
        let mut db = if decimal {
            Connection::open_decimal_transactional(&path)
        } else {
            Connection::open_transactional(&path)
        }
        .unwrap();
        db.execute("CREATE TABLE Samples (id INTEGER PRIMARY KEY,amount INTEGER)").unwrap();
        db.execute("INSERT INTO Samples VALUES (1,42)").unwrap();
        let wal = path.join("rows.db.wal");
        let bytes = std::fs::read(&wal).unwrap();
        let manifest = std::fs::read(path.join("manifest")).unwrap();
        assert!(db.create_named_decimal_index("AmountIndex", "Samples", "amount", false).is_err());
        drop(db);
        assert!(Connection::open_indexed_decimal_transactional(&path).is_err());
        assert_eq!(bytes, std::fs::read(&wal).unwrap());
        assert_eq!(manifest, std::fs::read(path.join("manifest")).unwrap());
    }
}

#[test]
fn malformed_committed_metadata_is_rejected_without_mutation() {
    for (key, value) in [
        (CATALOG_KEY,b"{}".as_slice()),
        (CATALOG_KEY,b"{\"name\":\"AmountIndex\",\"table\":\"Samples\",\"column\":\"amount\",\"unique\":false,\"spec\":{\"precision\":20,\"scale\":3}}".as_slice()),
        (CATALOG_KEY,b"{\"name\":\"AmountIndex\",\"table\":\"Foreign\",\"column\":\"amount\",\"unique\":false,\"spec\":{\"precision\":20,\"scale\":4}}".as_slice()),
        (b"catalog:unknown".as_slice(),b"{}".as_slice())
    ] {
        let (dir, mut db)=setup();
        let path=dir.path().join("profile");
        db.begin_transaction().unwrap();
        db.executor.set(key.to_vec(),value.to_vec()).unwrap();
        // Synthetic adversarial physical record; deliberately bypass the SQL
        // commit validation to establish a malformed durable fixture.
        let tx=db.executor.transaction_manager.current_active_transaction_id().unwrap();
        db.executor.store.write().unwrap().log_wal_entry(&WalEntry::TransactionCommit {
            lsn:db.executor.log_manager.next_lsn(),transaction_id:tx.0
        }).unwrap();
        drop(db);
        let wal=path.join("rows.db.wal");
        let bytes=std::fs::read(&wal).unwrap();
        assert!(Connection::open_indexed_decimal_transactional(&path).is_err());
        assert_eq!(bytes,std::fs::read(&wal).unwrap());
    }
}

#[test]
fn bounded_catalog_rejects_exceeding_owner_count_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let mut db =
        Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    db.execute("CREATE TABLE Samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.create_named_decimal_index("AmountIndex", "Samples", "amount", false).unwrap();
    db.begin_transaction().unwrap();
    for id in 1..=1024 {
        db.execute_with_params(
            "INSERT INTO Samples VALUES (?,?)",
            &[Value::Integer(id), Value::Decimal(exact("1.0000"))],
        )
        .unwrap();
    }
    db.commit().unwrap();
    assert_eq!(lookup(&db, C::Eq, "1").len(), 1024);
    assert!(db.execute("INSERT INTO Samples VALUES (1025,NULL)").is_err());
    assert_eq!(lookup(&db, C::Eq, "1").len(), 1024);
    assert!(db.query_all("SELECT id FROM Samples WHERE id=1025").unwrap().is_empty());
}

#[test]
#[ignore = "guarded synthetic subprocess only"]
fn catalog_crash_worker() {
    let (Ok(path), Ok(nonce), Ok(mode)) = (
        std::env::var("KLEIO_INDEX_CATALOG_FIXTURE"),
        std::env::var("KLEIO_INDEX_CATALOG_NONCE"),
        std::env::var("KLEIO_INDEX_CATALOG_MODE"),
    ) else {
        return;
    };
    assert!(matches!(
        mode.as_str(),
        "commit" | "abandon" | "create-index" | "drop-index" | "implicit-indexed"
    ));
    let path = std::path::PathBuf::from(path);
    let parent = path.parent().unwrap();
    assert_eq!(path.file_name().unwrap(), "profile");
    assert!(
        nonce.starts_with("kleio-index-catalog-") && parent.file_name().unwrap() == nonce.as_str()
    );
    let canonical_parent = parent.canonicalize().unwrap();
    let temp = std::env::temp_dir().canonicalize().unwrap();
    assert_eq!(canonical_parent.parent(), Some(temp.as_path()));
    assert_eq!(canonical_parent.file_name().unwrap(), nonce.as_str());
    assert!(std::fs::symlink_metadata(parent).unwrap().file_type().is_dir());
    assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_dir());
    assert_eq!(path.canonicalize().unwrap(), canonical_parent.join("profile"));
    let parent = canonical_parent.as_path();
    let path = parent.join("profile");
    assert!(std::fs::symlink_metadata(parent.join("fixture-marker"))
        .unwrap()
        .file_type()
        .is_file());
    assert_eq!(std::fs::read(parent.join("fixture-marker")).unwrap(), nonce.as_bytes());
    assert_eq!(std::fs::read(path.join("manifest")).unwrap(), b"KLEIO_SQL_TX_V3_DECIMAL_INDEX\n");
    let mut db = Connection::open_indexed_decimal_transactional(path).unwrap();
    match mode.as_str() {
        "create-index" => {
            db.execute("CREATE UNIQUE INDEX AmountIndex ON Samples (amount)").unwrap();
        }
        "drop-index" => {
            db.execute("DROP INDEX AmountIndex").unwrap();
        }
        "implicit-indexed" => {
            assert_eq!(
                db.execute("UPDATE Samples SET amount=1.0000 WHERE amount=9999999999999999.9999")
                    .unwrap()
                    .row_count(),
                1
            );
            assert_eq!(
                db.execute("DELETE FROM Samples WHERE amount=9999999999999999.9998")
                    .unwrap()
                    .row_count(),
                1
            );
        }
        _ => {
            db.begin_transaction().unwrap();
            assert_eq!(
                db.execute("UPDATE Samples SET amount=1.0000 WHERE amount=9999999999999999.9999")
                    .unwrap()
                    .row_count(),
                1
            );
            assert_eq!(
                db.execute("DELETE FROM Samples WHERE amount=9999999999999999.9998")
                    .unwrap()
                    .row_count(),
                1
            );
            if mode == "commit" {
                db.commit().unwrap();
            }
        }
    }
    eprintln!("SYNTHETIC CATALOG WORKER {mode}");
    std::process::exit(0);
}

#[test]
fn abrupt_commit_and_abandon_rebuild_from_authority() {
    for mode in ["commit", "abandon", "implicit-indexed"] {
        let (dir, mut db) = setup();
        let nonce = dir.path().file_name().unwrap().to_str().unwrap();
        std::fs::write(dir.path().join("fixture-marker"), nonce.as_bytes()).unwrap();
        db.create_named_decimal_index("AmountIndex", "Samples", "amount", true).unwrap();
        drop(db);
        let path = dir.path().join("profile");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "api::connection::index_catalog::tests::catalog_crash_worker",
                "--nocapture",
            ])
            .env("KLEIO_INDEX_CATALOG_FIXTURE", &path)
            .env("KLEIO_INDEX_CATALOG_NONCE", nonce)
            .env("KLEIO_INDEX_CATALOG_MODE", mode)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains(&format!("SYNTHETIC CATALOG WORKER {mode}")));
        let mut db = Connection::open_indexed_decimal_transactional(&path).unwrap();
        if mode != "abandon" {
            assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount=1"), [3]);
            assert_eq!(lookup(&db, C::Eq, "1"), vec![3]);
            assert!(lookup(&db, C::Ge, "9999999999999999.9998").is_empty());
        } else {
            assert_eq!(
                ids(&mut db, "SELECT id FROM Samples WHERE amount>=9999999999999999.9998"),
                [2, 3]
            );
            assert_eq!(lookup(&db, C::Ge, "9999999999999999.9998"), vec![2, 3]);
        }
        assert!(std::fs::read_dir(path.join("indexes")).unwrap().next().is_none());
    }
}

#[test]
fn incomplete_or_foreign_v3_directory_is_not_repaired_on_open() {
    for entry in ["writer.lock", "indexes", "foreign"] {
        let (dir, db) = setup();
        let path = dir.path().join("profile");
        drop(db);
        if entry == "writer.lock" {
            std::fs::remove_file(path.join(entry)).unwrap();
        } else if entry == "indexes" {
            std::fs::remove_dir(path.join(entry)).unwrap();
        } else {
            std::fs::write(path.join(entry), b"preserve").unwrap();
        }
        let bytes = std::fs::read(path.join("rows.db.wal")).unwrap();
        let names = || {
            let mut result: Vec<_> =
                std::fs::read_dir(&path).unwrap().map(|entry| entry.unwrap().file_name()).collect();
            result.sort();
            result
        };
        let before = names();
        assert!(Connection::open_indexed_decimal_transactional(&path).is_err());
        assert_eq!(before, names());
        assert_eq!(bytes, std::fs::read(path.join("rows.db.wal")).unwrap());
        if entry == "foreign" {
            assert_eq!(std::fs::read(path.join(entry)).unwrap(), b"preserve");
        }
    }
}

#[test]
fn bounded_catalog_lookup_matches_independent_integer_oracle_and_sql_scan() {
    let (_dir, mut db) = setup();
    db.create_named_decimal_index("AmountIndex", "Samples", "amount", false).unwrap();
    assert!(db.execute("CREATE INDEX other ON Samples (amount)").is_err());
    assert!(db
        .execute("CREATE TABLE Other (id INTEGER PRIMARY KEY, amount DECIMAL(20,4) UNIQUE)")
        .is_err());
    let rows = [(-1_i64, -100_i128), (2, 99999999999999999998), (3, 99999999999999999999)];
    for (comparison, operator, predicate) in [
        (C::Eq, "=", (|a, b| a == b) as fn(i128, i128) -> bool),
        (C::Ne, "!=", (|a, b| a != b)),
        (C::Lt, "<", (|a, b| a < b)),
        (C::Le, "<=", (|a, b| a <= b)),
        (C::Gt, ">", (|a, b| a > b)),
        (C::Ge, ">=", (|a, b| a >= b)),
    ] {
        for (threshold, text) in [
            (-1000_i128, "-0.01000"),
            (999999999999999999985, "9999999999999999.99985"),
            (999999999999999999980, "9999999999999999.99980"),
        ] {
            let expected: Vec<_> = rows
                .iter()
                .filter_map(|&(id, coefficient)| {
                    predicate(coefficient * 10, threshold).then_some(id)
                })
                .collect();
            let sql = format!("SELECT id FROM Samples WHERE amount {operator} {text}");
            assert_eq!(lookup(&db, comparison, text), expected);
            assert_eq!(ids(&mut db, &sql), expected);
        }
    }
    db.with_named_decimal_index("AmountIndex", |index| {
        assert!(index.lookup(C::Eq, None)?.is_empty());
        assert_eq!(index.null_primary_keys(), [4, 5]);
        assert_eq!(index.nonnull_primary_keys().collect::<Vec<_>>(), [-1, 2, 3]);
        Ok(())
    })
    .unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount IS NULL"), [4, 5]);
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount IS NOT NULL"), [-1, 2, 3]);
}

#[test]
fn failed_commit_marker_disallows_named_cache_until_reopen() {
    let (dir, mut db) = setup();
    db.create_named_decimal_index("AmountIndex", "Samples", "amount", true).unwrap();
    db.begin_transaction().unwrap();
    db.execute("UPDATE Samples SET amount=1.0000 WHERE id=3").unwrap();
    let path = dir.path().join("profile");
    let wal = path.join("rows.db.wal");
    let held = dir.path().join("held-wal");
    let before = std::fs::read(&wal).unwrap();
    // Synthetic fixture only: make the next WAL open fail without changing
    // any bytes in the original file. The outcome of COMMIT is not exposed.
    std::fs::rename(&wal, &held).unwrap();
    std::fs::create_dir(&wal).unwrap();
    assert!(db.commit().is_err());
    assert!(db.executor.poisoned);
    assert!(db.with_named_decimal_index("AmountIndex", |_| Ok(())).is_err());
    assert!(db.query_all("SELECT id FROM Samples").is_err());
    assert!(db.rollback().is_err());
    assert!(db.persist().is_err());
    drop(db);
    assert_eq!(std::fs::read(&held).unwrap(), before);
    std::fs::remove_dir(&wal).unwrap();
    std::fs::rename(&held, &wal).unwrap();
    let db = Connection::open_indexed_decimal_transactional(&path).unwrap();
    assert_eq!(lookup(&db, C::Ge, "9999999999999999.9998"), vec![2, 3]);
    assert!(lookup(&db, C::Eq, "1").is_empty());
}

#[test]
fn missing_authoritative_v3_wal_is_not_equivalent_to_empty_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let db = Connection::open_indexed_decimal_transactional(&path).unwrap();
    assert!(path.join("rows.db.wal").is_file());
    drop(db);
    let mut db = Connection::open_indexed_decimal_transactional(&path).unwrap();
    db.execute("CREATE TABLE samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("INSERT INTO samples VALUES (1,1.0000)").unwrap();
    drop(db);
    let held = dir.path().join("held-wal");
    std::fs::rename(path.join("rows.db.wal"), &held).unwrap();
    let bytes = std::fs::read(&held).unwrap();
    assert!(Connection::open_indexed_decimal_transactional(&path).is_err());
    assert!(!path.join("rows.db.wal").exists());
    assert_eq!(bytes, std::fs::read(&held).unwrap());
    std::fs::rename(&held, path.join("rows.db.wal")).unwrap();
    let mut db = Connection::open_indexed_decimal_transactional(&path).unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM samples"), vec![1]);
}

#[test]
fn committed_catalog_uniqueness_is_revalidated_on_reopen() {
    let (dir, mut db) = setup();
    db.create_named_decimal_index("AmountIndex", "Samples", "amount", true).unwrap();
    db.begin_transaction().unwrap();
    db.execute("INSERT INTO Samples VALUES (9,9999999999999999.9998)").unwrap();
    // Synthetic malformed committed state, bypassing the candidate validation
    // by writing a physical marker directly. Reopen must reject, not index a
    // duplicate as if the declared UNIQUE property still held.
    let tx = db.executor.transaction_manager.current_active_transaction_id().unwrap();
    db.executor
        .store
        .write()
        .unwrap()
        .log_wal_entry(&WalEntry::TransactionCommit {
            lsn: db.executor.log_manager.next_lsn(),
            transaction_id: tx.0,
        })
        .unwrap();
    drop(db);
    let path = dir.path().join("profile");
    let wal = path.join("rows.db.wal");
    let bytes = std::fs::read(&wal).unwrap();
    assert!(Connection::open_indexed_decimal_transactional(&path).is_err());
    assert_eq!(bytes, std::fs::read(&wal).unwrap());
}

#[test]
fn crash_worker_rejects_wrong_mode_and_non_immediate_owned_parent_before_writes() {
    let (dir, mut db) = setup();
    db.create_named_decimal_index("AmountIndex", "Samples", "amount", true).unwrap();
    drop(db);
    let nonce = dir.path().file_name().unwrap().to_str().unwrap();
    std::fs::write(dir.path().join("fixture-marker"), nonce.as_bytes()).unwrap();
    let immediate = dir.path().join("profile");
    let nested_parent = dir.path().join("kleio-index-catalog-nested");
    std::fs::create_dir(&nested_parent).unwrap();
    let nested_nonce = nested_parent.file_name().unwrap().to_str().unwrap();
    std::fs::write(nested_parent.join("fixture-marker"), nested_nonce.as_bytes()).unwrap();
    let nested = nested_parent.join("profile");
    let mut db = Connection::open_indexed_decimal_transactional(&nested).unwrap();
    db.execute("CREATE TABLE Samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("INSERT INTO Samples VALUES (2,2.0000),(3,3.0000)").unwrap();
    db.create_named_decimal_index("AmountIndex", "Samples", "amount", true).unwrap();
    drop(db);
    for (path, nonce, mode) in
        [(&immediate, nonce, "unexpected"), (&nested, nested_nonce, "commit")]
    {
        let wal = path.join("rows.db.wal");
        let before = std::fs::read(&wal).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "api::connection::index_catalog::tests::catalog_crash_worker",
                "--nocapture",
            ])
            .env("KLEIO_INDEX_CATALOG_FIXTURE", path)
            .env("KLEIO_INDEX_CATALOG_NONCE", nonce)
            .env("KLEIO_INDEX_CATALOG_MODE", mode)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("SYNTHETIC CATALOG WORKER"));
        assert_eq!(before, std::fs::read(&wal).unwrap());
    }
}

#[test]
fn sql_index_ddl_and_named_api_share_one_authoritative_catalog() {
    use crate::core::query::executor::processors::CommandProcessor;
    let (dir, mut db) = setup();
    let path = dir.path().join("profile");
    db.execute("create unique index AmountIndex on Samples (amount);").unwrap();
    let sql_descriptor = db.executor.get(&CATALOG_KEY.to_vec()).unwrap().unwrap();
    assert_eq!(lookup(&db, C::Ge, "9999999999999999.9998"), [2, 3]);
    assert_eq!(
        db.with_named_decimal_index("AmountIndex", |index| Ok(index.null_primary_keys().to_vec()))
            .unwrap(),
        [4, 5]
    );
    assert!(db.execute("INSERT INTO Samples VALUES (8,9999999999999999.9998)").is_err());
    db.execute("INSERT INTO Samples VALUES (8,NULL)").unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount IS NULL"), [4, 5, 8]);
    db.drop_named_decimal_index("AmountIndex").unwrap();
    assert!(db.executor.get(&CATALOG_KEY.to_vec()).unwrap().is_none());
    db.create_named_decimal_index("AmountIndex", "Samples", "amount", true).unwrap();
    assert_eq!(db.executor.get(&CATALOG_KEY.to_vec()).unwrap().unwrap(), sql_descriptor);
    db.execute_with_params("DROP INDEX AmountIndex;", &[]).unwrap();
    assert!(db.with_named_decimal_index("AmountIndex", |_| Ok(())).is_err());
    // The public command processor and executor use the same dispatch, not a
    // legacy sidecar or an independent transaction.
    let create = Command::CreateIndex {
        name: "AmountIndex".into(),
        table: "Samples".into(),
        column: "amount".into(),
        unique: true,
    };
    create.process(&mut db.executor).unwrap();
    assert_eq!(db.executor.get(&CATALOG_KEY.to_vec()).unwrap().unwrap(), sql_descriptor);
    db.execute("DROP INDEX AmountIndex").unwrap();
    db.execute_with_params("CREATE INDEX AmountIndex ON Samples (amount)", &[]).unwrap();
    db.execute("INSERT INTO Samples VALUES (9,9999999999999999.9998)").unwrap();
    assert_eq!(lookup(&db, C::Eq, "9999999999999999.9998"), [2, 9]);
    drop(db);
    let mut db = Connection::open_indexed_decimal_transactional(&path).unwrap();
    assert_eq!(lookup(&db, C::Eq, "9999999999999999.9998"), [2, 9]);
    Command::DropIndex { name: "AmountIndex".into() }.process(&mut db.executor).unwrap();
    drop(db);
    let mut db = Connection::open_indexed_decimal_transactional(&path).unwrap();
    assert!(db.with_named_decimal_index("AmountIndex", |_| Ok(())).is_err());
    assert_eq!(ids(&mut db, "SELECT id FROM Samples"), [-1, 2, 3, 4, 5, 8, 9]);
    assert_eq!(ids(&mut db, "SELECT id FROM Samples2"), [33]);
    assert!(std::fs::read_dir(path.join("indexes")).unwrap().next().is_none());
}

#[test]
fn sql_index_ddl_rejects_shapes_without_mutation_and_preserves_active_tx() {
    use crate::core::query::executor::processors::CommandProcessor;
    let (dir, mut db) = setup();
    let wal = dir.path().join("profile/rows.db.wal");
    db.execute("INSERT INTO Samples VALUES (1,9999999999999999.9998)").unwrap();
    let before = std::fs::read(&wal).unwrap();
    for sql in [
        "CREATE INDEX",
        "CREATE INDEX x ON Samples ()",
        "CREATE INDEX x ON Samples (amount,id)",
        "CREATE INDEX x ON Samples (amount+1)",
        "CREATE INDEX x ON Samples (amount DESC)",
        "CREATE INDEX x ON Samples (amount) WHERE id=1",
        "CREATE INDEX x ON Samples USING btree (amount)",
        "CREATE INDEX x ON Samples (amount) INCLUDE (id)",
        "CREATE INDEX IF NOT EXISTS x ON Samples (amount)",
        "CREATE INDEX CONCURRENTLY x ON Samples (amount)",
        "CREATE UNIQUE INDEX x ON Samples (amount) NULLS NOT DISTINCT",
        "CREATE INDEX x ON Samples (amount); SELECT id FROM Samples",
        "CREATE INDEX x ON Samples (?)",
        "CREATE INDEX x ON Samples (id)",
        "CREATE INDEX x ON Samples (unknown)",
        "CREATE INDEX x ON samples (amount)",
        "CREATE INDEX bad_name ON Samples (amount)",
        "CREATE UNIQUE INDEX x ON Samples (amount)",
        "DROP INDEX missing",
        "DROP INDEX IF EXISTS missing",
        "DROP INDEX missing CASCADE",
        "DROP INDEX missing,another",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
        assert_eq!(before, std::fs::read(&wal).unwrap(), "{sql}");
    }
    assert!(db
        .execute_with_params("CREATE INDEX x ON Samples (amount)", &[Value::Integer(1)])
        .is_err());
    assert!(db
        .execute_with_params("CREATE INDEX x ON Samples (?)", &[Value::Text("amount".into())])
        .is_err());
    let direct = Command::CreateIndex {
        name: "Bad_Name".into(),
        table: "Samples".into(),
        column: "amount".into(),
        unique: false,
    };
    assert!(direct.process(&mut db.executor).is_err());
    let prepared = Command::ParameterizedSql {
        statement: crate::core::query::sql::ast::Statement::CreateIndex {
            name: "Other".into(),
            table: "Samples".into(),
            column: "amount".into(),
            unique: false,
        },
        parameters: vec![Value::Integer(42)],
    };
    assert!(prepared.process(&mut db.executor).is_err());
    assert!(db
        .executor
        .execute_parameterized_statement(
            "CREATE INDEX Other ON Samples (?)",
            &[crate::core::types::DataType::String("amount".into())],
        )
        .is_err());
    assert_eq!(before, std::fs::read(&wal).unwrap());
    db.execute("CREATE INDEX AmountIndex ON Samples (amount)").unwrap();
    let before = std::fs::read(&wal).unwrap();
    for sql in [
        "CREATE INDEX AmountIndex ON Samples (amount)",
        "CREATE INDEX Other ON Samples2 (amount)",
        "DROP INDEX amountindex",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
        assert_eq!(before, std::fs::read(&wal).unwrap());
    }
    db.begin_transaction().unwrap();
    db.execute("UPDATE Samples SET amount=2.0000 WHERE id=3").unwrap();
    let pending = std::fs::read(&wal).unwrap();
    assert!(db.execute("DROP INDEX AmountIndex").is_err());
    assert!(db.execute_with_params("CREATE INDEX Other ON Samples2 (amount)", &[]).is_err());
    assert!(Command::DropIndex { name: "AmountIndex".into() }.process(&mut db.executor).is_err());
    assert_eq!(pending, std::fs::read(&wal).unwrap());
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount=2"), [3]);
    db.rollback().unwrap();
    assert!(lookup(&db, C::Eq, "2").is_empty());
    assert_eq!(lookup(&db, C::Eq, "9999999999999999.9999"), [3]);
    db.drop_named_decimal_index("AmountIndex").unwrap();
    db.begin_transaction().unwrap();
    db.execute("UPDATE Samples SET amount=2.0000 WHERE id=3").unwrap();
    let pending = std::fs::read(&wal).unwrap();
    assert!(db.execute("CREATE INDEX AmountIndex ON Samples (amount)").is_err());
    assert_eq!(pending, std::fs::read(&wal).unwrap());
    db.commit().unwrap();
    assert!(db.with_named_decimal_index("AmountIndex", |_| Ok(())).is_err());
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount=2"), [3]);
}

#[test]
fn contextual_index_and_unique_names_remain_identifiers() {
    let dir = tempfile::tempdir().unwrap();
    let mut db =
        Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    db.execute("CREATE TABLE unique (id INTEGER PRIMARY KEY,index DECIMAL(20,4))").unwrap();
    db.execute("INSERT INTO unique VALUES (1,1.0000)").unwrap();
    db.execute("CREATE UNIQUE INDEX index ON unique (index)").unwrap();
    assert_eq!(
        db.with_named_decimal_index("index", |s| s.lookup(C::Eq, Some(exact("1")))).unwrap(),
        [1]
    );
    assert_eq!(ids(&mut db, "SELECT id FROM unique WHERE index=1"), [1]);
    db.execute("DROP INDEX index").unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM unique WHERE index=1"), [1]);
    let mut legacy = Connection::open_transactional(dir.path().join("old")).unwrap();
    legacy.execute("CREATE TABLE index (id INTEGER PRIMARY KEY,unique TEXT)").unwrap();
    legacy.execute("INSERT INTO index VALUES (1,'original')").unwrap();
    assert_eq!(
        legacy.query_all("SELECT unique FROM index").unwrap()[0].values,
        [Value::Text("original".into())]
    );
}

#[test]
fn direct_and_prepared_index_ddl_is_rejected_for_legacy_profiles_before_wal() {
    use crate::core::query::executor::processors::CommandProcessor;
    let dir = tempfile::tempdir().unwrap();
    for version in 0..=2 {
        let path = dir.path().join(format!("version{version}"));
        let (mut db, wal) = match version {
            0 => {
                std::fs::create_dir(&path).unwrap();
                (Connection::open(path.join("rows.db")).unwrap(), path.join("rows.db.wal"))
            }
            1 => (Connection::open_transactional(&path).unwrap(), path.join("rows.db.wal")),
            _ => (Connection::open_decimal_transactional(&path).unwrap(), path.join("rows.db.wal")),
        };
        db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,amount INTEGER)").unwrap();
        db.execute("INSERT INTO records VALUES (1,42)").unwrap();
        let before = std::fs::read(&wal).unwrap_or_default();
        for sql in ["CREATE INDEX indexname ON records (amount)", "DROP INDEX indexname"] {
            assert!(db.execute(sql).is_err());
            assert!(db.execute_with_params(sql, &[]).is_err());
        }
        let command = Command::CreateIndex {
            name: "indexname".into(),
            table: "records".into(),
            column: "amount".into(),
            unique: false,
        };
        assert!(db.executor.execute_command(command.clone()).is_err());
        assert!(command.process(&mut db.executor).is_err());
        assert!(Command::DropIndex { name: "indexname".into() }.process(&mut db.executor).is_err());
        assert_eq!(std::fs::read(&wal).unwrap_or_default(), before);
        assert!(db.executor.transaction_manager.current_active_transaction_id().is_none());
        assert_eq!(ids(&mut db, "SELECT id FROM records"), [1]);
    }
}

#[test]
fn acknowledged_sql_index_ddl_survives_abrupt_process_exit() {
    for mode in ["create-index", "drop-index"] {
        let (dir, mut db) = setup();
        let nonce = dir.path().file_name().unwrap().to_str().unwrap();
        std::fs::write(dir.path().join("fixture-marker"), nonce.as_bytes()).unwrap();
        if mode == "drop-index" {
            db.execute("CREATE UNIQUE INDEX AmountIndex ON Samples (amount)").unwrap();
        }
        drop(db);
        let path = dir.path().join("profile");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "api::connection::index_catalog::tests::catalog_crash_worker",
                "--nocapture",
            ])
            .env("KLEIO_INDEX_CATALOG_FIXTURE", &path)
            .env("KLEIO_INDEX_CATALOG_NONCE", nonce)
            .env("KLEIO_INDEX_CATALOG_MODE", mode)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains(&format!("SYNTHETIC CATALOG WORKER {mode}")));
        let mut db = Connection::open_indexed_decimal_transactional(&path).unwrap();
        if mode == "create-index" {
            assert_eq!(lookup(&db, C::Ge, "9999999999999999.9998"), [2, 3]);
            assert!(db.execute("INSERT INTO Samples VALUES (9,9999999999999999.9998)").is_err());
        } else {
            assert!(db.with_named_decimal_index("AmountIndex", |_| Ok(())).is_err());
            db.execute("INSERT INTO Samples VALUES (9,9999999999999999.9998)").unwrap();
        }
        assert!(std::fs::read_dir(path.join("indexes")).unwrap().next().is_none());
    }
}

fn condition(
    column: &str,
    op: &str,
    value: crate::core::types::DataType,
) -> crate::core::query::commands::SqlConditionTree {
    use crate::core::query::commands::{ConditionValue, SqlConditionTree, SqlSimpleCondition};
    SqlConditionTree::Comparison(SqlSimpleCondition {
        column: column.into(),
        operator: op.into(),
        value: ConditionValue::Literal(value),
    })
}

#[test]
fn named_read_plan_is_selected_only_for_idle_exact_owner_and_supported_condition() {
    use crate::core::types::DataType;
    let (dir, mut db) = setup();
    let good = condition("amount", ">=", DataType::Decimal(exact("9999999999999999.9998")));
    assert!(db.executor.plan_named_decimal_read("Samples", Some(&good)).unwrap().is_none());
    db.execute("CREATE INDEX AmountIndex ON Samples (amount)").unwrap();
    assert!(db.executor.plan_named_decimal_read("Samples", Some(&good)).unwrap().is_some());
    assert!(db.executor.plan_named_decimal_read("Samples2", Some(&good)).unwrap().is_none());
    assert!(db.executor.plan_named_decimal_read("samples", Some(&good)).unwrap().is_none());
    assert!(db.executor.plan_named_decimal_read("Samples", None).unwrap().is_none());
    for predicate in [
        condition("id", "=", DataType::Integer(2)),
        condition("amount", "=", DataType::Integer(1)),
        condition("amount", "LIKE", DataType::Decimal(exact("1"))),
        condition("amount", "IS NULL", DataType::Decimal(exact("1"))),
    ] {
        assert!(db
            .executor
            .plan_named_decimal_read("Samples", Some(&predicate))
            .unwrap()
            .is_none());
    }
    for op in ["=", "!=", "<", "<=", ">", ">=", "IS NULL", "IS NOT NULL"] {
        let c = condition("amount", op, DataType::Null);
        assert!(
            db.executor.plan_named_decimal_read("Samples", Some(&c)).unwrap().is_some(),
            "{op}"
        );
    }
    db.begin_transaction().unwrap();
    assert!(db.executor.plan_named_decimal_read("Samples", Some(&good)).unwrap().is_none());
    db.execute("UPDATE Samples SET amount=1.0000 WHERE id=3").unwrap();
    db.execute("DELETE FROM Samples WHERE id=2").unwrap();
    db.execute("INSERT INTO Samples VALUES (8,9999999999999999.9999)").unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount>=9999999999999999.9998"), [8]);
    db.rollback().unwrap();
    assert!(db.executor.plan_named_decimal_read("Samples", Some(&good)).unwrap().is_some());
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount>=9999999999999999.9998"), [2, 3]);
    db.begin_transaction().unwrap();
    db.execute("UPDATE Samples SET amount=1.0000 WHERE id=3").unwrap();
    db.commit().unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount>=9999999999999999.9998"), [2]);
    drop(db);
    let mut db =
        Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    assert!(db.executor.plan_named_decimal_read("Samples", Some(&good)).unwrap().is_some());
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount>=9999999999999999.9998"), [2]);
    db.execute("DROP INDEX AmountIndex").unwrap();
    assert!(db.executor.plan_named_decimal_read("Samples", Some(&good)).unwrap().is_none());
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount>=9999999999999999.9998"), [2]);
    drop(db);
    let db = Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    assert!(db.executor.plan_named_decimal_read("Samples", Some(&good)).unwrap().is_none());
}

#[test]
fn indexed_select_matches_active_scan_independent_integer_oracle_and_typed_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile");
    let mut db = Connection::open_indexed_decimal_transactional(&path).unwrap();
    db.execute("CREATE TABLE Ledger (memo TEXT,id INTEGER PRIMARY KEY,amount DECIMAL(20,4),aux DECIMAL(20,4))").unwrap();
    db.execute("CREATE TABLE Ledger2 (memo TEXT,id INTEGER PRIMARY KEY,amount DECIMAL(20,4),aux DECIMAL(20,4))").unwrap();
    let rows = [
        (i64::MIN, Some(-99999999999999999999_i128), "negative limit"),
        (-4, Some(-1), "negative tiny"),
        (7, Some(99999999999999999999), "high"),
        (i64::MAX, Some(99999999999999999999), "same high"),
        (2, Some(99999999999999999998), "adjacent"),
        (5, None, "missing"),
        (6, None, "missing 2"),
    ];
    for (id, coefficient, memo) in rows {
        let value = coefficient.map_or(Value::Null, |coefficient| {
            Value::Decimal(Decimal::from_coefficient(coefficient, 4).unwrap())
        });
        db.execute_with_params(
            "INSERT INTO Ledger VALUES (?,?,?,?)",
            &[Value::Text(memo.into()), Value::Integer(id), value, Value::Decimal(exact("1.0000"))],
        )
        .unwrap();
    }
    db.execute("INSERT INTO Ledger2 VALUES ('foreign',2,9999999999999999.9998,1.0000)").unwrap();
    db.execute("CREATE INDEX AmountIndex ON Ledger (amount)").unwrap();
    let wal = path.join("rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    let mut queries: Vec<(String, Vec<(i64, Option<i128>, &str)>)> = Vec::new();
    for (op, predicate) in [
        ("=", (|a, b| a == b) as fn(i128, i128) -> bool),
        ("!=", (|a, b| a != b)),
        ("<", (|a, b| a < b)),
        ("<=", (|a, b| a <= b)),
        (">", (|a, b| a > b)),
        (">=", (|a, b| a >= b)),
    ] {
        for (threshold, text) in [
            (-1000000000000000000000_i128, "-10000000000000000.00000"),
            (-10_i128, "-0.00010"),
            (999999999999999999985, "9999999999999999.99985"),
            (999999999999999999990, "9999999999999999.99990"),
            (1000000000000000000000, "10000000000000000.00000"),
        ] {
            let expected = rows
                .iter()
                .filter_map(|&(id, coefficient, memo)| {
                    coefficient
                        .filter(|c| predicate(*c * 10, threshold))
                        .map(|c| (id, Some(c), memo))
                })
                .collect();
            queries.push((format!("amount {op} {text}"), expected));
        }
    }
    queries.push((
        "amount IS NULL".into(),
        rows.iter().copied().filter(|row| row.1.is_none()).collect(),
    ));
    queries.push((
        "amount IS NOT NULL".into(),
        rows.iter().copied().filter(|row| row.1.is_some()).collect(),
    ));
    queries.push(("amount = NULL".into(), Vec::new()));
    queries.push(("amount != NULL".into(), Vec::new()));
    for (where_clause, expected) in &mut queries {
        // PostgreSQL DESC places NULL first, then descending coefficient,
        // then ascending primary key; the model never invokes Decimal Ord.
        expected.sort_by(|a, b| match (a.1, b.1) {
            (None, None) => a.0.cmp(&b.0),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some(a_coef), Some(b_coef)) => b_coef.cmp(&a_coef).then(a.0.cmp(&b.0)),
        });
        let sql=format!("SELECT memo,amount,id,amount FROM Ledger WHERE {where_clause} ORDER BY amount DESC,id ASC");
        let result = db.query(&sql).unwrap();
        let crate::api::types::QueryResult::Data(data) = result else {
            assert!(false, "expected indexed data");
            continue;
        };
        assert_eq!(data.columns, ["memo", "amount", "id", "amount"]);
        assert_eq!(data.rows.len(), expected.len(), "{where_clause}");
        for (row, (id, coefficient, memo)) in data.rows.iter().zip(expected.iter()) {
            assert_eq!(row.values[0], Value::Text((*memo).into()));
            assert_eq!(row.values[2], Value::Integer(*id));
            for index in [1, 3] {
                match (&row.values[index], coefficient) {
                    (Value::Decimal(value), Some(coefficient)) => {
                        assert_eq!((value.coefficient(), value.scale()), (*coefficient, 4));
                    }
                    (Value::Null, None) => {}
                    _ => assert!(false, "unexpected typed cell"),
                }
            }
        }
    }
    assert_eq!(before, std::fs::read(&wal).unwrap());
    // Same actual SQL queries forced through existing transaction-visible scans.
    db.begin_transaction().unwrap();
    for (where_clause, expected) in &queries {
        let sql = format!(
            "SELECT id,amount FROM Ledger WHERE {where_clause} ORDER BY amount DESC,id ASC"
        );
        let observed = db.query_all(&sql).unwrap();
        assert_eq!(observed.len(), expected.len());
        for (row, (id, coef, _)) in observed.iter().zip(expected.iter()) {
            assert_eq!(row.values[0], Value::Integer(*id));
            match (&row.values[1], coef) {
                (Value::Decimal(value), Some(coefficient)) => {
                    assert_eq!((value.coefficient(), value.scale()), (*coefficient, 4))
                }
                (Value::Null, None) => {}
                _ => assert!(false, "unexpected scan cell"),
            }
        }
    }
    db.rollback().unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM Ledger2 WHERE amount=9999999999999999.9998"), [2]);
    assert_eq!(ids(&mut db, "SELECT id FROM Ledger WHERE aux=1.0000").len(), rows.len());
    let prepared = db
        .execute_with_params(
            "SELECT id,amount FROM Ledger WHERE amount > ? ORDER BY amount ASC,id DESC",
            &[Value::Decimal(exact("9999999999999999.99985"))],
        )
        .unwrap();
    let crate::api::types::QueryResult::Data(prepared) = prepared else {
        assert!(false, "expected result");
        return;
    };
    assert_eq!(prepared.rows[0].values[0], Value::Integer(i64::MAX));
    assert_eq!(prepared.rows[1].values[0], Value::Integer(7));
    assert!(db.query("SELECT missing FROM Ledger WHERE amount=0.0000").is_err());
    assert!(db.query("SELECT missing FROM Ledger WHERE amount=9999999999999999.9999").is_err());
    assert!(db.query("SELECT id FROM Ledger WHERE amount=0.0000 ORDER BY amount").is_err());
    assert!(db.query("SELECT id FROM Ledger WHERE amount=1.0000 AND id=2").is_err());
    let malformed = Command::Select {
        columns: crate::core::query::commands::SelectColumnSpec::Specific(vec![]),
        source: "Ledger".into(),
        condition: Some(condition(
            "amount",
            "=",
            crate::core::types::DataType::Decimal(exact("0")),
        )),
        order_by: None,
        limit: None,
    };
    assert!(db.executor.execute_command(malformed).is_err());
}

#[test]
fn indexed_mutations_match_literal_scan_oracle_and_reopen() {
    use crate::api::types::QueryResult;
    use crate::core::query::commands::Command;
    use crate::core::types::DataType;
    let (dir, mut indexed) = setup();
    let (scan_dir, mut scan) = setup();
    let sample_rows = |db: &mut Connection| {
        let mut rows = db.query_all("SELECT id,amount FROM Samples").unwrap();
        rows.sort_by_key(|row| match row.values[0] {
            Value::Integer(id) => id,
            _ => unreachable!("canonical integer PK"),
        });
        rows
    };
    indexed.execute("CREATE INDEX AmountIndex ON Samples (amount)").unwrap();
    let selective = Command::SqlDelete {
        table_name: "Samples".into(),
        condition: Some(condition(
            "amount",
            "=",
            DataType::Decimal(exact("9999999999999999.9999")),
        )),
    };
    assert!(indexed.executor.prepare_named_decimal_mutation(&selective).unwrap().is_some());
    assert!(scan.executor.prepare_named_decimal_mutation(&selective).unwrap().is_none());
    let commands = [
        ("UPDATE Samples SET amount=-2.0000 WHERE amount<0", 1),
        ("UPDATE Samples SET amount=0.0000 WHERE amount>9999999999999999.99985", 1),
        ("UPDATE Samples SET amount=1.0000 WHERE amount IS NULL", 2),
        ("UPDATE Samples SET amount=NULL WHERE amount=1", 2),
        ("UPDATE Samples SET amount=2.0000 WHERE amount=NULL", 0),
        ("DELETE FROM Samples WHERE amount<=-1", 1),
        ("DELETE FROM Samples WHERE amount>9999999999999999.99985", 0),
        ("DELETE FROM Samples WHERE amount=9999999999999999.9998", 1),
        ("DELETE FROM Samples WHERE amount IS NULL", 2),
    ];
    for (sql, count) in commands {
        assert_eq!(indexed.execute(sql).unwrap(), QueryResult::RowsAffected(count), "{sql}");
        assert_eq!(scan.execute(sql).unwrap(), QueryResult::RowsAffected(count), "{sql}");
        assert_eq!(sample_rows(&mut indexed), sample_rows(&mut scan), "{sql}");
    }
    let expected = sample_rows(&mut indexed);
    assert_eq!(expected.len(), 1);
    assert_eq!(expected[0].values, [Value::Integer(3), Value::Decimal(exact("0.0000"))]);
    indexed.begin_transaction().unwrap();
    assert!(indexed.executor.prepare_named_decimal_mutation(&selective).unwrap().is_none());
    indexed.execute("UPDATE Samples SET amount=5 WHERE amount IS NOT NULL").unwrap();
    indexed.execute("DELETE FROM Samples WHERE amount=5").unwrap();
    assert!(sample_rows(&mut indexed).is_empty());
    indexed.rollback().unwrap();
    assert_eq!(sample_rows(&mut indexed), expected);
    // Sibling owner has the same indexed value but must never enter this plan.
    assert_eq!(
        indexed.execute("DELETE FROM Samples2 WHERE amount=9999999999999999.9999").unwrap(),
        QueryResult::RowsAffected(1)
    );
    indexed.execute("DROP INDEX AmountIndex").unwrap();
    assert!(indexed.executor.prepare_named_decimal_mutation(&selective).unwrap().is_none());
    drop(indexed);
    drop(scan);
    let mut indexed =
        Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    let mut scan =
        Connection::open_indexed_decimal_transactional(scan_dir.path().join("profile")).unwrap();
    assert_eq!(sample_rows(&mut indexed), expected);
    assert_eq!(sample_rows(&mut scan), expected);
    assert!(ids(&mut indexed, "SELECT id FROM Samples2").is_empty());
    assert_eq!(ids(&mut scan, "SELECT id FROM Samples2"), [33]);
}

#[test]
fn all_indexed_mutation_comparisons_match_independent_coefficients() {
    let dir = tempfile::tempdir().unwrap();
    let mut db =
        Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    db.execute("CREATE TABLE Ledger (id INTEGER PRIMARY KEY,amount DECIMAL(20,4),memo TEXT)")
        .unwrap();
    let high = 99999999999999999999_i128;
    let fixture = [
        (i64::MIN, Some(-high)),
        (-5, Some(-1)),
        (0, Some(0)),
        (2, Some(high - 1)),
        (7, Some(high)),
        (11, None),
        (i64::MAX, None),
    ];
    let insert = |db: &mut Connection, (id, coef): (i64, Option<i128>)| {
        let amount =
            coef.map_or(Value::Null, |n| Value::Decimal(Decimal::from_coefficient(n, 4).unwrap()));
        db.execute_with_params(
            "INSERT INTO Ledger VALUES (?,?,?)",
            &[Value::Integer(id), amount, Value::Text("seed".into())],
        )
        .unwrap();
    };
    db.begin_transaction().unwrap();
    for row in fixture {
        insert(&mut db, row);
    }
    db.commit().unwrap();
    db.execute("CREATE INDEX AmountIndex ON Ledger (amount)").unwrap();
    let check = |db: &mut Connection, matching: &[i64], deleted: bool| {
        let rows = db.query_all("SELECT id,amount,memo FROM Ledger").unwrap();
        let expected = fixture.iter().filter(|(id, _)| !deleted || !matching.contains(id));
        assert_eq!(rows.len(), expected.clone().count());
        for &(id, coef) in expected {
            let row = rows.iter().find(|row| row.values[0] == Value::Integer(id)).unwrap();
            match (&row.values[1], coef) {
                (Value::Decimal(value), Some(c)) => {
                    assert_eq!((value.coefficient(), value.scale()), (c, 4))
                }
                (Value::Null, None) => {}
                _ => assert!(false, "incorrect typed cell"),
            }
            assert_eq!(
                row.values[2],
                Value::Text(
                    if !deleted && matching.contains(&id) { "changed" } else { "seed" }.into()
                )
            );
        }
    };
    // Compare signed integer numerators on scale five, including thresholds
    // between representable column values; no reuse of Decimal ordering.
    for (op, threshold) in [
        ("=", -10_i128),
        ("!=", -10),
        ("<", 0),
        ("<=", 0),
        (">", high * 10 - 5),
        (">=", high * 10 - 10),
        ("=", high * 10 - 5),
    ] {
        let matching: Vec<_> = fixture
            .iter()
            .filter_map(|&(id, coef)| {
                let lhs = coef? * 10;
                let yes = match op {
                    "=" => lhs == threshold,
                    "!=" => lhs != threshold,
                    "<" => lhs < threshold,
                    "<=" => lhs <= threshold,
                    ">" => lhs > threshold,
                    ">=" => lhs >= threshold,
                    _ => unreachable!(),
                };
                yes.then_some(id)
            })
            .collect();
        let amount = Value::Decimal(Decimal::from_coefficient(threshold, 5).unwrap());
        let update = format!("UPDATE Ledger SET memo='changed' WHERE amount{op}?");
        assert_eq!(
            db.execute_with_params(&update, &[amount.clone()]).unwrap().row_count(),
            matching.len()
        );
        check(&mut db, &matching, false);
        let reset = format!("UPDATE Ledger SET memo='seed' WHERE amount{op}?");
        db.execute_with_params(&reset, &[amount.clone()]).unwrap();
        let delete = format!("DELETE FROM Ledger WHERE amount{op}?");
        assert_eq!(db.execute_with_params(&delete, &[amount]).unwrap().row_count(), matching.len());
        check(&mut db, &matching, true);
        db.begin_transaction().unwrap();
        for row in fixture {
            if matching.contains(&row.0) {
                insert(&mut db, row);
            }
        }
        db.commit().unwrap();
        check(&mut db, &[], false);
    }
}
#[test]
fn indexed_mutation_unique_failure_does_not_publish_any_row() {
    let (dir, mut db) = setup();
    db.execute("CREATE UNIQUE INDEX AmountIndex ON Samples (amount)").unwrap();
    let wal = dir.path().join("profile/rows.db.wal");
    let snapshot = db.query_all("SELECT id,amount FROM Samples ORDER BY amount,id").unwrap();
    for sql in [
        "UPDATE Samples SET amount=9999999999999999.9998 WHERE amount=9999999999999999.9999",
        "UPDATE Samples SET amount=0 WHERE amount IS NULL",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
        assert!(db.executor.transaction_manager.current_active_transaction_id().is_none());
        assert_eq!(
            db.query_all("SELECT id,amount FROM Samples ORDER BY amount,id").unwrap(),
            snapshot
        );
    }
    let before = std::fs::read(&wal).unwrap();
    drop(db);
    let mut reopened =
        Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    assert_eq!(
        reopened.query_all("SELECT id,amount FROM Samples ORDER BY amount,id").unwrap(),
        snapshot
    );
    assert_eq!(before, std::fs::read(&wal).unwrap());
}

#[test]
fn named_select_rejects_grafted_same_owner_old_zero_hit_capsule() {
    let (_dir, mut db) = setup();
    db.execute("DELETE FROM Samples WHERE amount IS NULL").unwrap();
    db.execute("CREATE INDEX AmountIndex ON Samples (amount)").unwrap();
    let dense = condition("amount", "IS NOT NULL", crate::core::types::DataType::Null);
    assert!(db.executor.plan_named_decimal_read("Samples", Some(&dense)).unwrap().is_none());
    assert!(db.query_all("SELECT id FROM Samples WHERE amount=0").unwrap().is_empty());
    let mut old = db.executor.decimal_catalog.take().unwrap();
    db.execute("INSERT INTO Samples VALUES (8,0.0000)").unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount=0"), [8]);
    // Only the immutable snapshot+owner+stamp moves. The current outer
    // catalog/descriptor remains in place; old zero candidates must not
    // bypass the revision check even though no point hydration would occur.
    db.executor.decimal_catalog.as_mut().unwrap().swap_committed_capsule_for_test(&mut old);
    assert!(db.query_all("SELECT id FROM Samples WHERE amount=0").is_err());
    assert!(db.query_all("SELECT id FROM Samples WHERE amount IS NOT NULL").is_err());
    let wal = _dir.path().join("profile/rows.db.wal");
    let before = std::fs::read(&wal).unwrap();
    for sql in [
        "UPDATE Samples SET amount=5 WHERE amount=0",
        "DELETE FROM Samples WHERE amount=0",
        "DELETE FROM Samples WHERE amount IS NOT NULL",
    ] {
        assert!(db.execute(sql).is_err());
        assert_eq!(before, std::fs::read(&wal).unwrap());
        assert!(db.executor.transaction_manager.current_active_transaction_id().is_none());
    }
    assert!(db.with_named_decimal_index("AmountIndex", |_| Ok(())).is_err());
    db.begin_transaction().unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount=0"), [8]);
    db.rollback().unwrap();
    db.executor.decimal_catalog.as_mut().unwrap().swap_committed_capsule_for_test(&mut old);
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount=0"), [8]);

    // Same name, owner table and committed ordinal, different leased instance:
    // its independent capsule must also fail instead of returning foreign data.
    let (_other_dir, mut other_db) = setup();
    other_db.execute("DELETE FROM Samples WHERE amount IS NULL").unwrap();
    other_db.execute("CREATE INDEX AmountIndex ON Samples (amount)").unwrap();
    other_db.execute("INSERT INTO Samples VALUES (9,1.0000)").unwrap();
    assert_eq!(
        db.executor.transaction_manager.latest_committed_tx_id(),
        other_db.executor.transaction_manager.latest_committed_tx_id()
    );
    let mut foreign = other_db.executor.decimal_catalog.take().unwrap();
    db.executor.decimal_catalog.as_mut().unwrap().swap_committed_capsule_for_test(&mut foreign);
    assert!(db.query_all("SELECT id FROM Samples WHERE amount=0").is_err());
    db.executor.decimal_catalog.as_mut().unwrap().swap_committed_capsule_for_test(&mut foreign);
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount=0"), [8]);
}

#[test]
fn named_select_fails_closed_if_authoritative_selected_point_is_missing_or_mismatched() {
    use crate::core::common::serialization::{deserialize_data_type, serialize_data_type};
    use crate::core::query::executor::utils::legacy_sql_primary_key;
    use crate::core::types::DataType;
    let (_dir, mut db) = setup();
    db.execute("CREATE INDEX AmountIndex ON Samples (amount)").unwrap();
    let key = legacy_sql_primary_key("Samples", "id", &DataType::Integer(3));
    let check_mutation = |db: &mut Connection| {
        let wal = _dir.path().join("profile/rows.db.wal");
        let before = std::fs::read(&wal).unwrap();
        for sql in [
            "UPDATE Samples SET amount=5 WHERE amount>=9999999999999999.9998",
            "DELETE FROM Samples WHERE amount>=9999999999999999.9998",
        ] {
            assert!(db.execute(sql).is_err());
            assert_eq!(before, std::fs::read(&wal).unwrap());
            assert!(db.executor.transaction_manager.current_active_transaction_id().is_none());
        }
    };
    // Synthetic test-only storage fault injection: corrupt the authoritative
    // point cache without modifying WAL bytes or the immutable index stamp.
    let original = db
        .executor
        .store
        .write()
        .unwrap()
        .replace_cache_entry_for_test(key.clone(), Vec::new())
        .unwrap();
    assert!(db.query_all("SELECT id FROM Samples WHERE amount=9999999999999999.9999").is_err());
    check_mutation(&mut db);
    let mut corrupt = original.clone();
    let row = corrupt.last_mut().unwrap();
    let crate::core::storage::engine::traits::RowMutation::Put(value) = &mut row.mutation else {
        assert!(false, "expected value event");
        return;
    };
    let DataType::Map(mut map) = deserialize_data_type(value).unwrap() else {
        assert!(false, "row not map");
        return;
    };
    map.0.insert(b"amount".to_vec(), DataType::Decimal(exact("2.0000")));
    *value = serialize_data_type(&DataType::Map(map)).unwrap();
    db.executor.store.write().unwrap().replace_cache_entry_for_test(key.clone(), corrupt);
    assert!(db.query_all("SELECT id FROM Samples WHERE amount=9999999999999999.9999").is_err());
    check_mutation(&mut db);
    let mut wrong_owner = original.clone();
    let row = wrong_owner.last_mut().unwrap();
    let crate::core::storage::engine::traits::RowMutation::Put(value) = &mut row.mutation else {
        assert!(false, "expected value event");
        return;
    };
    let DataType::Map(mut map) = deserialize_data_type(value).unwrap() else {
        assert!(false, "row not map");
        return;
    };
    map.0.insert(b"id".to_vec(), DataType::Integer(333));
    *value = serialize_data_type(&DataType::Map(map)).unwrap();
    db.executor.store.write().unwrap().replace_cache_entry_for_test(key.clone(), wrong_owner);
    assert!(db.query_all("SELECT id FROM Samples WHERE amount=9999999999999999.9999").is_err());
    check_mutation(&mut db);
    db.executor.store.write().unwrap().replace_cache_entry_for_test(key, original);
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount=9999999999999999.9999"), [3]);
}

#[test]
fn exact_selectivity_cutoff_counts_null_owners_before_materializing_keys() {
    use crate::core::types::DataType;
    let dir = tempfile::tempdir().unwrap();
    let mut db =
        Connection::open_indexed_decimal_transactional(dir.path().join("profile")).unwrap();
    db.execute("CREATE TABLE Samples (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("INSERT INTO Samples VALUES (1,1),(2,2),(3,3),(4,4),(5,5),(6,6),(7,7),(8,NULL)")
        .unwrap();
    db.execute("CREATE INDEX AmountIndex ON Samples (amount)").unwrap();
    // Five of eight, six of eight (exactly 75%), seven of eight (above).
    for (threshold, expected, selected) in [(5, 5, true), (6, 6, true), (7, 7, false)] {
        let cond = condition(
            "amount",
            "<=",
            DataType::Decimal(Decimal::from_coefficient(threshold, 0).unwrap()),
        );
        assert_eq!(
            db.executor.plan_named_decimal_read("Samples", Some(&cond)).unwrap().is_some(),
            selected
        );
        assert_eq!(
            ids(&mut db, &format!("SELECT id FROM Samples WHERE amount<={threshold}")).len(),
            expected
        );
    }
    let null = condition("amount", "IS NULL", DataType::Null);
    let nonnull = condition("amount", "IS NOT NULL", DataType::Null);
    assert!(db.executor.plan_named_decimal_read("Samples", Some(&null)).unwrap().is_some());
    assert!(db.executor.plan_named_decimal_read("Samples", Some(&nonnull)).unwrap().is_none());
    assert_eq!(ids(&mut db, "SELECT id FROM Samples WHERE amount IS NULL"), [8]);
    assert_eq!(
        ids(&mut db, "SELECT id FROM Samples WHERE amount IS NOT NULL"),
        [1, 2, 3, 4, 5, 6, 7]
    );
}
