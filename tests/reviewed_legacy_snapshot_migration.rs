use kleio::{Connection, QueryResult, Value};
use std::path::Path;

fn typed_rows(db: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Data(rows) = db.query(sql).unwrap() else {
        panic!("expected typed data");
    };
    rows.rows.into_iter().map(|row| row.values).collect()
}

// Generate fixture via the existing legacy public entry point, not the new importer.
fn seed_legacy(root: &Path) -> std::path::PathBuf {
    let legacy = root.join("legacy");
    std::fs::create_dir(&legacy).unwrap();
    let source = legacy.join("original.db");
    let mut db = Connection::open(&source).unwrap();
    db.execute("CREATE TABLE durable (name TEXT, id INTEGER PRIMARY KEY, count INTEGER)").unwrap();
    db.execute_with_params(
        "INSERT INTO durable VALUES (?, ?, ?)",
        &[Value::Text("primær 'quote'".into()), Value::Integer(9007199254740993), Value::Null],
    )
    .unwrap();
    db.execute_with_params(
        "INSERT INTO durable VALUES (?, ?, ?)",
        &[Value::Text("ordinary".into()), Value::Integer(-7), Value::Integer(-9)],
    )
    .unwrap();
    db.execute("CREATE TABLE sibling (id INTEGER PRIMARY KEY, label TEXT)").unwrap();
    db.execute("INSERT INTO sibling VALUES (1,'independent')").unwrap();
    drop(db);
    source
}

fn detached_copy(source: &Path, root: &Path) -> std::path::PathBuf {
    let reviewed_dir = root.join("reviewed");
    std::fs::create_dir(&reviewed_dir).unwrap();
    let reviewed = reviewed_dir.join("snapshot.db");
    std::fs::copy(source, &reviewed).unwrap();
    reviewed
}

#[test]
fn actual_legacy_snapshot_migrates_typed_rows_and_rebuilds_index_without_touching_original() {
    let dir = tempfile::tempdir().unwrap();
    let source = seed_legacy(dir.path());
    let reviewed = detached_copy(&source, dir.path());
    let source_bytes = std::fs::read(&source).unwrap();
    let reviewed_bytes = std::fs::read(&reviewed).unwrap();

    let destination = dir.path().join("destination");
    let receipt = Connection::migrate_reviewed_legacy_snapshot(&reviewed, &destination).unwrap();
    assert_eq!(receipt.tables, 2);
    assert_eq!(receipt.rows, 3);
    assert_eq!(receipt.profile_directory, destination.join("profile"));
    assert!(!destination.join("staging").exists());
    assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
    assert_eq!(std::fs::read(&reviewed).unwrap(), reviewed_bytes);
    assert_eq!(std::fs::read_dir(reviewed.parent().unwrap()).unwrap().count(), 1);

    let mut migrated = Connection::open_transactional(&receipt.profile_directory).unwrap();
    let big =
        vec![Value::Text("primær 'quote'".into()), Value::Integer(9007199254740993), Value::Null];
    let small = vec![Value::Text("ordinary".into()), Value::Integer(-7), Value::Integer(-9)];
    let rows = typed_rows(&mut migrated, "SELECT * FROM durable");
    assert_eq!(rows.len(), 2);
    assert!(rows.contains(&big));
    assert!(rows.contains(&small));
    assert_eq!(
        typed_rows(&mut migrated, "SELECT * FROM durable WHERE id = 9007199254740993"),
        vec![big]
    );
    assert_eq!(
        typed_rows(&mut migrated, "SELECT * FROM sibling WHERE id=1"),
        vec![vec![Value::Integer(1), Value::Text("independent".into())]]
    );
    assert!(migrated.execute("INSERT INTO durable VALUES ('duplicate', -7, 1)").is_err());
    migrated.execute("INSERT INTO durable VALUES ('fresh', 4, 2)").unwrap();
    drop(migrated);
    let mut reopened = Connection::open_transactional(&receipt.profile_directory).unwrap();
    assert_eq!(
        typed_rows(&mut reopened, "SELECT * FROM durable WHERE id=4"),
        vec![vec![Value::Text("fresh".into()), Value::Integer(4), Value::Integer(2)]]
    );
    assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
    assert_eq!(std::fs::read(&reviewed).unwrap(), reviewed_bytes);
}

#[test]
fn legacy_sidecars_are_rejected_before_destination_creation() {
    let dir = tempfile::tempdir().unwrap();
    let source = seed_legacy(dir.path());
    let reviewed = detached_copy(&source, dir.path());
    let original = std::fs::read(&reviewed).unwrap();
    for (i, name) in
        ["snapshot.db.wal", "snapshot.tmp", "oxidb.wal", "oxidb_indexes"].iter().enumerate()
    {
        let sidecar = reviewed.parent().unwrap().join(name);
        std::fs::write(&sidecar, b"do not change").unwrap();
        let dest = dir.path().join(format!("reject{i}"));
        assert!(Connection::migrate_reviewed_legacy_snapshot(&reviewed, &dest).is_err());
        assert!(!dest.exists());
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"do not change");
        assert_eq!(std::fs::read(&reviewed).unwrap(), original);
        std::fs::remove_file(sidecar).unwrap();
    }

    let existing = dir.path().join("existing");
    std::fs::create_dir(&existing).unwrap();
    std::fs::write(existing.join("sentinel"), b"keep").unwrap();
    assert!(Connection::migrate_reviewed_legacy_snapshot(&reviewed, &existing).is_err());
    assert_eq!(std::fs::read(existing.join("sentinel")).unwrap(), b"keep");
    assert_eq!(std::fs::read_dir(existing).unwrap().count(), 1);
}

fn pair_bytes(key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut raw = Vec::new();
    for field in [key, value] {
        raw.extend((field.len() as u64).to_be_bytes());
        raw.extend(field);
    }
    raw
}

#[test]
fn invalid_or_ambiguous_reviewed_snapshots_never_create_destination() {
    let dir = tempfile::tempdir().unwrap();
    let schema = br#"{"columns":[{"name":"id","data_type":"Integer","is_primary_key":true,"is_unique":true,"is_nullable":false,"is_auto_increment":false}]}"#;
    let mut cases = vec![
        (u64::MAX.to_be_bytes().to_vec(), "oversized length"),
        (pair_bytes(b"schema:durable", b"malformed"), "malformed schema"),
        (pair_bytes(b"unknown", b"raw"), "unowned row"),
    ];
    let mut duplicate = pair_bytes(b"schema:durable", schema);
    duplicate.extend(pair_bytes(b"schema:durable", schema));
    cases.push((duplicate, "duplicate key"));
    let mut wrong_type = pair_bytes(b"schema:durable", schema);
    wrong_type.extend(pair_bytes(b"durable_pk_id_1", br#"{"Map":{"aWQ=":{"String":"1"}}}"#));
    cases.push((wrong_type, "typed primary key"));
    let mut dup_field = pair_bytes(b"schema:durable", schema);
    dup_field.extend(pair_bytes(
        b"durable_pk_id_1",
        br#"{"Map":{"aWQ=":{"Integer":2},"aWQ=":{"Integer":1}}}"#,
    ));
    cases.push((dup_field, "duplicate row field"));
    let unknown_schema = br#"{"columns":[{"name":"id","data_type":"Integer","is_primary_key":true,"is_unique":true,"is_nullable":false,"is_auto_increment":false}],"unsupported_constraint":true}"#;
    cases.push((pair_bytes(b"schema:durable", unknown_schema), "unknown schema metadata"));

    for (i, (bytes, label)) in cases.into_iter().enumerate() {
        let path = dir.path().join(format!("reviewed{i}.db"));
        std::fs::write(&path, &bytes).unwrap();
        let dest = dir.path().join(format!("destination{i}"));
        assert!(Connection::migrate_reviewed_legacy_snapshot(&path, &dest).is_err(), "{label}");
        assert!(!dest.exists(), "{label} created destination");
        assert_eq!(std::fs::read(path).unwrap(), bytes, "{label} modified source");
    }
}
