use kleio::{Connection, Value};
use std::collections::BTreeMap;
use std::path::Path;

fn rows(conn: &mut Connection, sql: &str) -> BTreeMap<i64, String> {
    conn.query_all(sql)
        .unwrap()
        .into_iter()
        .map(|row| {
            let [Value::Integer(id), Value::Text(name)] = row.values.as_slice() else {
                panic!("unexpected row {row:?}");
            };
            (*id, name.clone())
        })
        .collect()
}

fn seed(path: &Path) -> Connection {
    seed_with_constraint(path, "")
}

fn seed_with_constraint(path: &Path, constraint: &str) -> Connection {
    let mut conn = Connection::open(path).unwrap();
    conn.execute(&format!("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT{constraint})"))
        .unwrap();
    conn.execute("INSERT INTO records VALUES (1,'seed'),(2,'other')").unwrap();
    conn
}

#[test]
fn explicit_rollback_preserves_committed_rows_and_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seed(&dir.path().join("legacy.db"));
    conn.execute("BEGIN").unwrap();
    conn.execute("UPDATE records SET name='changed' WHERE id=1").unwrap();
    conn.execute("DELETE FROM records WHERE id=2").unwrap();
    conn.execute("INSERT INTO records VALUES (3,'new')").unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "changed".into()), (3, "new".into())])
    );
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records WHERE id=1"),
        BTreeMap::from([(1, "changed".into())])
    );
    conn.execute("ROLLBACK").unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "seed".into()), (2, "other".into())])
    );
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records WHERE id=2"),
        BTreeMap::from([(2, "other".into())])
    );
    assert!(rows(&mut conn, "SELECT id,name FROM records WHERE id=3").is_empty());
    conn.execute("BEGIN").unwrap();
    conn.execute("INSERT INTO records VALUES (3,'committed')").unwrap();
    conn.execute("COMMIT").unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records WHERE id=3"),
        BTreeMap::from([(3, "committed".into())])
    );
}

#[test]
fn duplicate_explicit_insert_aborts_without_overwriting_existing_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seed(&dir.path().join("legacy.db"));
    conn.execute("BEGIN").unwrap();
    conn.execute("INSERT INTO records VALUES (3,'new')").unwrap();
    assert!(conn.execute("INSERT INTO records VALUES (1,'wrong')").is_err());
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "seed".into()), (2, "other".into())])
    );
    assert!(rows(&mut conn, "SELECT id,name FROM records WHERE id=3").is_empty());
}

#[test]
fn active_legacy_transaction_cannot_persist_or_mutate_schema() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seed(&dir.path().join("legacy.db"));
    conn.execute("BEGIN").unwrap();
    conn.execute("UPDATE records SET name='pending' WHERE id=1").unwrap();
    assert!(conn.persist().is_err());
    assert!(conn.execute("CREATE TABLE unexpected (id INTEGER PRIMARY KEY)").is_err());
    assert!(conn.execute("DROP TABLE records").is_err());
    conn.execute("ROLLBACK").unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "seed".into()), (2, "other".into())])
    );
    assert!(conn.query_all("SELECT id FROM unexpected").is_err());
}

#[test]
fn explicit_commit_and_abandon_reopen_preserve_last_acknowledged_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let mut conn = seed(&path);
    conn.persist().unwrap();
    conn.execute("BEGIN").unwrap();
    conn.execute("UPDATE records SET name='committed' WHERE id=1").unwrap();
    conn.execute("DELETE FROM records WHERE id=2").unwrap();
    conn.execute("COMMIT").unwrap();
    conn.execute("BEGIN").unwrap();
    conn.execute("DELETE FROM records WHERE id=1").unwrap();
    drop(conn);
    let mut conn = Connection::open(&path).unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "committed".into())])
    );
}

#[test]
fn legacy_worker() {
    let Some(path) = std::env::var_os("KLEIO_LEGACY_PHASE_PATH") else {
        return;
    };
    let mut conn = seed_with_constraint(Path::new(&path), " UNIQUE");
    if std::env::var_os("KLEIO_LEGACY_WAL_ONLY").is_none() {
        conn.persist().unwrap();
    }
    conn.execute("BEGIN").unwrap();
    conn.execute("UPDATE records SET name='updated' WHERE id=1").unwrap();
    conn.execute("DELETE FROM records WHERE id=2").unwrap();
    conn.execute("INSERT INTO records VALUES (3,'inserted')").unwrap();
    match std::env::var("KLEIO_LEGACY_PHASE_MODE").unwrap().as_str() {
        "commit" => {
            conn.execute("COMMIT").unwrap();
        }
        "abort" => {
            conn.execute("ROLLBACK").unwrap();
        }
        "pending" => {}
        _ => panic!("unknown worker phase"),
    }
    if std::env::var_os("KLEIO_CLEAN_CLOSE").is_some() {
        drop(conn);
        return;
    }
    // Deliberately do not run Rust destructors or the file store checkpoint.
    std::process::exit(0);
}

#[test]
fn legacy_physical_decisions_survive_abrupt_process_exit() {
    for checkpoint in [true, false] {
        for clean in [true, false] {
            for phase in ["commit", "abort", "pending"] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("legacy.db");
                let mut worker = std::process::Command::new(std::env::current_exe().unwrap());
                if checkpoint {
                    worker.env_remove("KLEIO_LEGACY_WAL_ONLY");
                } else {
                    worker.env("KLEIO_LEGACY_WAL_ONLY", "1");
                }
                if clean {
                    worker.env("KLEIO_CLEAN_CLOSE", "1");
                } else {
                    worker.env_remove("KLEIO_CLEAN_CLOSE");
                }
                let result = worker
                    .args(["--exact", "legacy_worker"])
                    .env("KLEIO_LEGACY_PHASE_PATH", &path)
                    .env("KLEIO_LEGACY_PHASE_MODE", phase)
                    .output()
                    .unwrap();
                assert!(result.status.success(), "{phase}: {:?}", result);
                if !clean {
                    assert_eq!(path.exists(), checkpoint, "precondition for {phase}");
                }
                let mut conn = Connection::open(&path).unwrap();
                let (expected, free) = if phase == "commit" {
                    ([(1, "updated"), (3, "inserted")], (2, "other"))
                } else {
                    ([(1, "seed"), (2, "other")], (3, "inserted"))
                };
                let query = "SELECT id,name FROM records";
                let want = BTreeMap::from(expected.map(|(id, s)| (id, s.to_owned())));
                assert_eq!(conn.query_all(query).unwrap().len(), want.len());
                assert_eq!(rows(&mut conn, query), want);
                for (id, name) in [(1, "seed"), (2, "other"), (1, "updated"), (3, "inserted")] {
                    for (predicate, by_id) in
                        [(format!("id={id}"), true), (format!("name='{name}'"), false)]
                    {
                        let found = rows(&mut conn, &format!("{query} WHERE {predicate}"));
                        let matching = want
                            .iter()
                            .filter(|(k, v)| if by_id { **k == id } else { v.as_str() == name })
                            .map(|(&k, v)| (k, v.clone()))
                            .collect::<BTreeMap<_, _>>();
                        assert_eq!(found, matching, "{phase} clean={clean} {predicate}");
                    }
                }
                assert!(conn
                    .execute(&format!("INSERT INTO records VALUES (4,'{}')", expected[0].1))
                    .is_err());
                conn.execute(&format!("INSERT INTO records VALUES ({},'{}')", free.0, free.1))
                    .unwrap();
                drop(conn);
                let mut reopened = Connection::open(&path).unwrap();
                assert_eq!(
                    rows(&mut reopened, &format!("{query} WHERE name='{}'", free.1)),
                    BTreeMap::from([(free.0, free.1.to_owned())])
                );
            }
        }
    }
}

#[test]
fn secondary_unique_update_rollback_restores_index_entries() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open(dir.path().join("legacy.db")).unwrap();
    conn.execute("CREATE TABLE records (id INTEGER PRIMARY KEY,name TEXT UNIQUE)").unwrap();
    conn.execute("INSERT INTO records VALUES (1,'seed')").unwrap();
    conn.execute("BEGIN").unwrap();
    conn.execute("UPDATE records SET name='temporary' WHERE id=1").unwrap();
    conn.execute("ROLLBACK").unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "seed".into())])
    );
    assert_eq!(
        rows(&mut conn, "SELECT id,name FROM records WHERE name='seed'"),
        BTreeMap::from([(1, "seed".into())])
    );
    assert!(rows(&mut conn, "SELECT id,name FROM records WHERE name='temporary'").is_empty());
}

#[test]
fn competing_legacy_worker() {
    let Some(path) = std::env::var_os("KLEIO_CONTENDED_LEGACY") else { return };
    assert!(matches!(Connection::open(path), Err(kleio::OxidbError::LockConflict { .. })));
    std::process::exit(47);
}

#[test]
fn directory_lease_excludes_competing_connections_until_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    drop(seed(&path));
    let mut writer = Connection::open(&path).unwrap();
    writer.persist().unwrap();
    writer.execute("BEGIN").unwrap();
    writer.execute("INSERT INTO records VALUES (3,'private')").unwrap();
    let before = std::fs::read(&path).unwrap();
    let wal = std::fs::read(path.with_extension("db.wal")).unwrap();
    let sibling = dir.path().join("other.db");
    for candidate in [path.clone(), dir.path().join("./legacy.db"), sibling.clone()] {
        assert!(matches!(
            Connection::open(&candidate),
            Err(kleio::OxidbError::LockConflict { .. })
        ));
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "competing_legacy_worker"])
            .env("KLEIO_CONTENDED_LEGACY", candidate)
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(47), "{child:?}");
    }
    #[cfg(unix)]
    {
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        assert!(matches!(
            Connection::open(alias.join("legacy.db")),
            Err(kleio::OxidbError::LockConflict { .. })
        ));
    }
    assert!(!sibling.exists());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read(path.with_extension("db.wal")).unwrap(), wal);
    let other = tempfile::tempdir().unwrap();
    drop(seed(&other.path().join("legacy.db")));
    writer.execute("ROLLBACK").unwrap();
    drop(writer);
    let mut reader = Connection::open(&path).unwrap();
    assert_eq!(
        rows(&mut reader, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "seed".into()), (2, "other".into())])
    );
}

#[test]
fn reserved_lock_path_is_never_a_database_or_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join(".kleio-legacy.lock");
    assert!(Connection::open(&marker).is_err());
    assert!(!marker.exists());
    std::fs::write(&marker, b"unrelated").unwrap();
    assert!(Connection::open(dir.path().join("legacy.db")).is_err());
    assert_eq!(std::fs::read(&marker).unwrap(), b"unrelated");
}

#[test]
fn ambiguous_database_names_never_share_a_checkpoint_or_log_path() {
    for name in ["case.tmp", "case.TMP", "oxidb", "OXIDB"] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(name);
        let opened = Connection::open(&path);
        assert!(matches!(opened, Err(kleio::OxidbError::Storage(_))), "admitted {name}");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}

#[test]
fn checkpoint_preserves_unowned_staging_and_the_authoritative_wal() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("case.db");
    let mut db = seed(&path);
    db.persist().unwrap();
    let snapshot = std::fs::read(&path).unwrap();
    assert!(!snapshot.is_empty());
    db.execute("INSERT INTO records VALUES (3,'later')").unwrap();
    let wal = std::fs::read(path.with_extension("db.wal")).unwrap();
    let staging = path.with_extension("tmp");
    std::fs::write(&staging, b"preserve this file").unwrap();
    let result = db.persist();
    drop(db);
    assert!(result.is_err(), "checkpoint overwrote existing staging");
    assert_eq!(std::fs::read(staging).unwrap(), b"preserve this file");
    assert_eq!(std::fs::read(&path).unwrap(), snapshot);
    assert_eq!(std::fs::read(path.with_extension("db.wal")).unwrap(), wal);
}

#[test]
fn explicit_checkpoint_publishes_before_close_and_resumes_wal_decisions() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("case.db");
    let log = path.with_extension("db.wal");
    let mut db = seed(&path);
    assert!(std::fs::metadata(&log).unwrap().len() > 0);
    db.persist().unwrap();
    let first = std::fs::read(&path).unwrap();
    assert!(!first.is_empty());
    assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM records WHERE id=2").unwrap();
    assert!(db.persist().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), first);
    assert!(std::fs::metadata(&log).unwrap().len() > 0);
    db.execute("ROLLBACK").unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE records SET name='next' WHERE id=1").unwrap();
    db.execute("COMMIT").unwrap();
    db.persist().unwrap();
    assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
    // Examine exactly the published bytes without using Drop or the source WAL.
    let detached = tempfile::tempdir().unwrap();
    let copy = detached.path().join("copy.db");
    std::fs::copy(&path, &copy).unwrap();
    let mut other = Connection::open(copy).unwrap();
    assert_eq!(
        rows(&mut other, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "next".into()), (2, "other".into())])
    );
}

#[cfg(unix)]
#[test]
fn native_wal_filename_is_consistent_across_process_restart() {
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(std::ffi::OsStr::from_bytes(b"legacy.\xff"));
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "legacy_worker"])
        .env("KLEIO_LEGACY_PHASE_PATH", &path)
        .env("KLEIO_LEGACY_PHASE_MODE", "commit")
        .env_remove("KLEIO_CLEAN_CLOSE")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let wal = root.path().join(std::ffi::OsStr::from_bytes(b"legacy.\xff.wal"));
    let original = std::fs::read(&wal).unwrap();
    assert!(!original.is_empty());
    let ambiguous = root.path().join("legacy.wal");
    assert!(!ambiguous.exists());
    std::fs::write(&ambiguous, b"historical").unwrap();
    assert!(Connection::open(&path).is_err());
    assert_eq!(std::fs::read(&ambiguous).unwrap(), b"historical");
    assert_eq!(std::fs::read(&wal).unwrap(), original);
    std::fs::remove_file(ambiguous).unwrap();
    let mut db = Connection::open(&path).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,name FROM records"),
        BTreeMap::from([(1, "updated".into()), (3, "inserted".into())])
    );
}
