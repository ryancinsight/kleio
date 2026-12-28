use super::*;
use crate::core::common::types::TransactionId;
use crate::core::query::commands::Command;
use crate::core::query::executor::{processors::CommandProcessor, ExecutionResult};
use crate::core::query::sql::ast::Statement;
use crate::core::storage::engine::traits::RowEvent;
use crate::core::storage::engine::{traits::KeyValueStore, InMemoryKvStore};
use crate::core::types::DataType;
use std::collections::BTreeMap;

#[derive(Debug, PartialEq, Eq)]
enum FileEvidence {
    Bytes(Vec<u8>),
    LeaseMarker { len: u64, modified: std::time::SystemTime },
}

fn file_snapshot(root: &Path) -> BTreeMap<std::path::PathBuf, FileEvidence> {
    fn visit(
        root: &Path,
        directory: &Path,
        files: &mut BTreeMap<std::path::PathBuf, FileEvidence>,
    ) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            let is_marker = directory == root
                && (entry.file_name() == ".kleio-legacy.lock"
                    || entry.file_name() == "writer.lock");
            if is_marker {
                // Windows forbids byte reads of the exclusively locked marker.
                // Verify its empty regular-file contract without releasing the lease.
                assert!(kind.is_file());
                let metadata = entry.metadata().unwrap();
                assert_eq!(metadata.len(), 0);
                files.insert(
                    entry.path(),
                    FileEvidence::LeaseMarker {
                        len: metadata.len(),
                        modified: metadata.modified().unwrap(),
                    },
                );
            } else if kind.is_dir() {
                visit(root, &entry.path(), files);
            } else {
                assert!(kind.is_file(), "unexpected fixture entry: {:?}", entry.path());
                files.insert(
                    entry.path(),
                    FileEvidence::Bytes(std::fs::read(entry.path()).unwrap()),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

#[test]
fn file_snapshot_limits_metadata_to_root_lease_markers() {
    let dir = tempfile::tempdir().unwrap();
    for marker in [".kleio-legacy.lock", "writer.lock"] {
        std::fs::write(dir.path().join(marker), []).unwrap();
    }
    let nested = dir.path().join("indexes");
    std::fs::create_dir(&nested).unwrap();
    let nested_file = nested.join("writer.lock");
    std::fs::write(&nested_file, b"first").unwrap();
    let first = file_snapshot(dir.path());
    for marker in [".kleio-legacy.lock", "writer.lock"] {
        assert!(matches!(
            first[&dir.path().join(marker)],
            FileEvidence::LeaseMarker { len: 0, .. }
        ));
    }
    assert_eq!(first[&nested_file], FileEvidence::Bytes(b"first".to_vec()));
    std::fs::write(&nested_file, b"other").unwrap();
    assert_ne!(file_snapshot(dir.path()), first);
}

#[derive(Debug, PartialEq, Eq)]
struct Authority {
    lsn: u64,
    next_id: TransactionId,
    active: Option<TransactionId>,
    commits: Vec<TransactionId>,
    files: BTreeMap<std::path::PathBuf, FileEvidence>,
}

fn authority(db: &Connection, root: &Path) -> Authority {
    Authority {
        lsn: db.executor.log_manager.current_lsn(),
        next_id: db.executor.transaction_manager.get_next_transaction_id_peek(),
        active: db.executor.transaction_manager.current_active_transaction_id(),
        commits: db.executor.transaction_manager.get_committed_tx_ids_snapshot(),
        files: file_snapshot(root),
    }
}

fn retained(db: &Connection, key: &[u8]) -> usize {
    db.executor
        .store
        .read()
        .unwrap()
        .get_cache_for_test()
        .get(key)
        .map_or(0, |versions| versions.iter().filter_map(RowEvent::value).map(Vec::capacity).sum())
}

#[test]
fn bare_vacuum_reclaims_legacy_committed_expiry_on_all_execution_routes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vacuum.db");
    let mut db = Connection::open(&path).unwrap();
    // VACUUM remains a valid contextual identifier outside statement start.
    db.execute("CREATE TABLE vacuum (vacuum INTEGER PRIMARY KEY, name TEXT UNIQUE)").unwrap();
    db.execute("INSERT INTO vacuum VALUES (2,'other')").unwrap();
    let key = b"vacuum_pk_vacuum_1";
    for route in 0..8 {
        db.execute("INSERT INTO vacuum VALUES (1,'gone')").unwrap();
        db.execute("BEGIN").unwrap();
        db.execute("DELETE FROM vacuum WHERE vacuum=1").unwrap();
        db.execute("COMMIT").unwrap();
        let retained_before = retained(&db, key);
        assert!(retained_before > 0);
        let before = authority(&db, dir.path());
        match route {
            0 => assert!(matches!(db.execute("VACUUM").unwrap(), QueryResult::Success)),
            1 => assert!(matches!(db.execute(" \tVaCuUm ; \n").unwrap(), QueryResult::Success)),
            2 => assert!(matches!(
                db.execute_with_params("vacuum;", &[]).unwrap(),
                QueryResult::Success
            )),
            3 => assert!(matches!(
                db.executor.execute_parameterized_statement("VACUUM", &[]).unwrap(),
                ExecutionResult::Success
            )),
            4 => assert!(matches!(
                Command::ParameterizedSql { statement: Statement::Vacuum, parameters: vec![] }
                    .process(&mut db.executor)
                    .unwrap(),
                ExecutionResult::Success
            )),
            5 => assert!(matches!(
                Command::Vacuum.process(&mut db.executor).unwrap(),
                ExecutionResult::Success
            )),
            6 => assert!(matches!(db.query("VACUUM").unwrap(), QueryResult::Success)),
            7 => assert_eq!(db.execute_update("VACUUM").unwrap(), 0),
            _ => unreachable!(),
        }
        assert_eq!(authority(&db, dir.path()), before);
        assert_eq!(retained(&db, key), 0);
        println!("VACUUM_RETAINED,file,{route},{retained_before},0");
        assert!(db.query_all("SELECT vacuum FROM vacuum WHERE name='gone'").unwrap().is_empty());
        assert_eq!(
            db.query_all("SELECT vacuum FROM vacuum WHERE name='other'").unwrap()[0].values,
            [Value::Integer(2)]
        );
    }
    let crash_dir = tempfile::tempdir().unwrap();
    let crash = crash_dir.path().join("vacuum.db");
    std::fs::copy(dir.path().join("vacuum.db.wal"), crash_dir.path().join("vacuum.db.wal"))
        .unwrap();
    let mut recovered = Connection::open(&crash).unwrap();
    assert!(recovered.query_all("SELECT vacuum FROM vacuum WHERE name='gone'").unwrap().is_empty());
    assert_eq!(
        recovered.query_all("SELECT vacuum FROM vacuum WHERE name='other'").unwrap()[0].values,
        [Value::Integer(2)]
    );
    db.persist().unwrap();
    drop(db);
    let mut reopened = Connection::open(&path).unwrap();
    assert_eq!(
        reopened.query_all("SELECT vacuum FROM vacuum").unwrap()[0].values,
        [Value::Integer(2)]
    );
}

#[test]
fn malformed_and_active_vacuum_leave_authority_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open(dir.path().join("vacuum.db")).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'seed')").unwrap();
    let before = authority(&db, dir.path());
    for sql in [
        "VACUUM records",
        "VACUUM FULL",
        "VACUUM FULL records",
        "VACUUM (FULL)",
        "VACUUM ?",
        "VACUUM;;",
        "VACUUM; SELECT * FROM records",
    ] {
        assert!(matches!(db.execute(sql), Err(OxidbError::SqlParsing(_))), "{sql}");
        assert_eq!(authority(&db, dir.path()), before);
    }
    assert!(matches!(
        db.execute_with_params("VACUUM", &[Value::Integer(1)]),
        Err(OxidbError::InvalidInput { .. })
    ));
    assert!(matches!(
        db.executor.execute_parameterized_statement("VACUUM", &[DataType::Integer(1)]),
        Err(OxidbError::InvalidInput { .. })
    ));
    assert!(matches!(
        Command::ParameterizedSql {
            statement: Statement::Vacuum,
            parameters: vec![Value::Integer(1)]
        }
        .process(&mut db.executor),
        Err(OxidbError::InvalidInput { .. })
    ));
    assert_eq!(authority(&db, dir.path()), before);
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE records SET name='pending' WHERE id=1").unwrap();
    let active = authority(&db, dir.path());
    assert!(matches!(db.execute("VACUUM"), Err(OxidbError::Transaction(_))));
    assert!(matches!(db.execute_with_params("VACUUM", &[]), Err(OxidbError::Transaction(_))));
    assert!(matches!(Command::Vacuum.process(&mut db.executor), Err(OxidbError::Transaction(_))));
    assert_eq!(authority(&db, dir.path()), active);
    assert_eq!(
        db.query_all("SELECT name FROM records WHERE id=1").unwrap()[0].values,
        [Value::Text("pending".into())]
    );
    db.execute("ROLLBACK").unwrap();
    assert_eq!(
        db.query_all("SELECT name FROM records WHERE id=1").unwrap()[0].values,
        [Value::Text("seed".into())]
    );
}

#[test]
fn volatile_executor_vacuum_reclaims_explicit_expiration_without_log_records() {
    let dir = tempfile::tempdir().unwrap();
    let mut exec = QueryExecutor::new(
        InMemoryKvStore::new(),
        dir.path().join("indexes"),
        WalWriter::new(dir.path().join("logical.wal"), Default::default()),
        Arc::new(LogManager::new()),
    )
    .unwrap();
    for sql in [
        "CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT UNIQUE)",
        "INSERT INTO records VALUES (1,'gone'),(2,'kept')",
        "BEGIN",
        "DELETE FROM records WHERE id=1",
        "COMMIT",
    ] {
        exec.execute_command(parse_query(sql).unwrap()).unwrap();
    }
    let key = b"records_pk_id_1";
    let retained_before = exec
        .store
        .read()
        .unwrap()
        .get_cache_entry_for_test(key)
        .unwrap()
        .iter()
        .filter_map(RowEvent::value)
        .map(Vec::capacity)
        .sum::<usize>();
    assert!(retained_before > 0);
    let before = file_snapshot(dir.path());
    let lsn = exec.log_manager.current_lsn();
    let next = exec.transaction_manager.get_next_transaction_id_peek();
    assert!(matches!(Command::Vacuum.process(&mut exec).unwrap(), ExecutionResult::Success));
    assert!(exec.store.read().unwrap().get_cache_entry_for_test(key).is_none());
    println!("VACUUM_RETAINED,memory,{retained_before},0");
    assert_eq!(exec.log_manager.current_lsn(), lsn);
    assert_eq!(exec.transaction_manager.get_next_transaction_id_peek(), next);
    assert_eq!(file_snapshot(dir.path()), before);
    assert!(matches!(
        exec.execute_parameterized_statement("VACUUM", &[]).unwrap(),
        ExecutionResult::Success
    ));
}

#[test]
fn poisoned_executor_and_uncertain_physical_wal_reject_maintenance() {
    use crate::core::transaction::Transaction;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vacuum.db");
    let wal = dir.path().join("vacuum.db.wal");
    let mut db = Connection::open(&path).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'seed')").unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM records WHERE id=1").unwrap();
    db.execute("COMMIT").unwrap();
    let key = b"records_pk_id_1";
    let bytes = retained(&db, key);
    assert!(bytes > 0);
    let before = authority(&db, dir.path());
    db.executor.poisoned = true;
    assert!(matches!(db.execute("VACUUM"), Err(OxidbError::Storage(_))));
    assert!(matches!(Command::Vacuum.process(&mut db.executor), Err(OxidbError::Storage(_))));
    assert_eq!(authority(&db, dir.path()), before);
    assert_eq!(retained(&db, key), bytes);
    db.executor.poisoned = false;

    // A direct failed physical append poisons the store even if the executor
    // has not yet learned of the I/O failure. Restoring bytes does not restore
    // the uncertain in-memory write authority.
    let saved = dir.path().join("saved.wal");
    db.executor.store.read().unwrap().close_wal_handle_for_test();
    std::fs::rename(&wal, &saved).unwrap();
    std::fs::create_dir(&wal).unwrap();
    let tx0 = Transaction::new(TransactionId(0));
    assert!(db.executor.store.write().unwrap().put(b"new".to_vec(), vec![], &tx0, 100).is_err());
    std::fs::remove_dir(&wal).unwrap();
    std::fs::rename(&saved, &wal).unwrap();
    assert!(!db.executor.poisoned);
    assert!(matches!(db.execute("VACUUM"), Err(OxidbError::Storage(_))));
    assert_eq!(authority(&db, dir.path()), before);
    assert_eq!(retained(&db, key), bytes);
}

#[test]
fn vacuum_is_a_contextual_token_and_has_no_parameter_positions() {
    use crate::core::query::sql::{tokenizer::Token, SqlParser, Tokenizer};
    let tokens = Tokenizer::new(" \tVaCuUm ; ").tokenize().unwrap();
    assert_eq!(tokens, vec![Token::Vacuum, Token::Semicolon, Token::EOF]);
    assert_eq!(SqlParser::new(tokens).parse().unwrap(), Statement::Vacuum);
    let tokens = Tokenizer::new("SELECT vacuum FROM vacuum").tokenize().unwrap();
    assert!(matches!(&tokens[1],Token::Identifier(s) if s=="vacuum"));
    assert!(matches!(&tokens[3],Token::Identifier(s) if s=="vacuum"));
    assert!(matches!(parse_query("VACUUM"), Ok(Command::Vacuum)));
}

#[test]
fn all_unqualified_leased_profiles_reject_vacuum_before_authority_changes() {
    let dir = tempfile::tempdir().unwrap();
    for version in 1..=3 {
        let path = dir.path().join(format!("profile{version}"));
        let mut db = match version {
            1 => Connection::open_transactional(&path).unwrap(),
            2 => Connection::open_decimal_transactional(&path).unwrap(),
            3 => Connection::open_indexed_decimal_transactional(&path).unwrap(),
            _ => unreachable!(),
        };
        db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
        db.execute("INSERT INTO records VALUES (1,'gone'),(2,'kept')").unwrap();
        db.execute("BEGIN").unwrap();
        db.execute("DELETE FROM records WHERE id=1").unwrap();
        db.execute("COMMIT").unwrap();
        let key = b"records_pk_id_1";
        let bytes = retained(&db, key);
        assert!(bytes > 0);
        let before = authority(&db, &path);
        assert!(matches!(db.execute("VACUUM"), Err(OxidbError::NotImplemented { .. })));
        assert!(matches!(
            db.execute_with_params("VACUUM", &[]),
            Err(OxidbError::NotImplemented { .. })
        ));
        assert!(matches!(
            Command::Vacuum.process(&mut db.executor),
            Err(OxidbError::NotImplemented { .. })
        ));
        assert!(matches!(
            Command::ParameterizedSql { statement: Statement::Vacuum, parameters: vec![] }
                .process(&mut db.executor),
            Err(OxidbError::NotImplemented { .. })
        ));
        assert!(matches!(db.executor.handle_vacuum(), Err(OxidbError::NotImplemented { .. })));
        assert_eq!(authority(&db, &path), before);
        assert_eq!(retained(&db, key), bytes);
        db.execute("BEGIN").unwrap();
        db.execute("UPDATE records SET name='pending' WHERE id=2").unwrap();
        let active = authority(&db, &path);
        assert!(matches!(db.execute("VACUUM"), Err(OxidbError::NotImplemented { .. })));
        assert_eq!(authority(&db, &path), active);
        db.execute("ROLLBACK").unwrap();
        assert_eq!(
            db.query_all("SELECT name FROM records WHERE id=2").unwrap()[0].values,
            [Value::Text("kept".into())]
        );
        assert!(db.query_all("SELECT name FROM records WHERE id=1").unwrap().is_empty());
    }
}
