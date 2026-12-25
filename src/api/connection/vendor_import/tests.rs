use super::super::migration::write_import_transaction;
use super::*;
use crate::api::types::QueryResult;
use crate::core::common::types::Value;

const MANIFEST: &[u8] =
    include_bytes!("../../../../tests/fixtures/logical-migration/v1/import-manifest.json");
const PROJECTION: &[u8] =
    include_bytes!("../../../../tests/fixtures/logical-migration/v1/projection.expected.tsv");
const EXPECTED: &str =
    include_str!("../../../../tests/fixtures/logical-migration/v1/expected.json");

fn manifest_json() -> serde_json::Value {
    serde_json::from_slice(MANIFEST).unwrap()
}
fn encoded_manifest(value: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

#[test]
fn import_both_vendor_provenances_preserves_five_independent_exact_rows() {
    let reference: serde_json::Value = serde_json::from_str(EXPECTED).unwrap();
    for (engine, version, namespace) in [
        ("postgresql", "17 reviewed fixture", "public"),
        ("mariadb", "11.4 reviewed fixture", "app"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("destination");
        let mut manifest = manifest_json();
        manifest["source"] =
            serde_json::json!({"engine":engine,"version":version,"namespace":namespace});
        let manifest = encoded_manifest(&manifest);
        let receipt =
            Connection::migrate_vendor_logical_v1(&manifest, PROJECTION, &destination).unwrap();
        assert_eq!(receipt.source_engine, engine);
        assert_eq!(receipt.source_version, version);
        assert_eq!(receipt.source_namespace, namespace);
        assert_eq!(receipt.rows, 5);
        assert_eq!(receipt.table, "ledger");
        assert_eq!(receipt.profile_directory, destination.join("profile"));
        assert!(!destination.join("staging").exists());
        assert!(Connection::open_transactional(&receipt.profile_directory).is_err());
        let mut db = Connection::open_decimal_transactional(&receipt.profile_directory).unwrap();
        let schema = db.executor.get_table_schema("ledger").unwrap().unwrap();
        assert_eq!(
            schema.columns[1].data_type,
            ColumnType::Decimal(DecimalType::new(20, 4).unwrap())
        );
        assert!(!schema.columns[1].is_nullable && schema.columns[2].is_nullable);
        let all = match db.query("SELECT id,amount,memo FROM ledger").unwrap() {
            QueryResult::Data(all) => Some(all),
            _ => None,
        }
        .expect("expected typed row set");
        assert_eq!(all.columns, vec!["id", "amount", "memo"]);
        assert_eq!(all.rows.len(), 5);
        for expected in reference["rows"].as_array().unwrap() {
            let id = expected[0].as_str().unwrap().parse::<i64>().unwrap();
            let row = db
                .query_first(&format!("SELECT amount,memo FROM ledger WHERE id={id}"))
                .unwrap()
                .unwrap();
            let actual = match row.values[0] {
                Value::Decimal(value) => Some(value),
                _ => None,
            }
            .expect("exact Decimal missing");
            let expected_decimal = DecimalType::new(20, 4)
                .unwrap()
                .parse_exact(expected[1].as_str().unwrap())
                .unwrap();
            assert_eq!(
                (actual.coefficient(), actual.scale()),
                (expected_decimal.coefficient(), expected_decimal.scale())
            );
            assert_eq!(
                row.values[1],
                expected[2].as_str().map_or(Value::Null, |s| Value::Text(s.into()))
            );
        }
        let sorted = db.query_all("SELECT id,amount FROM ledger ORDER BY amount,id").unwrap();
        let expected_ids = [1, 9007199254740993, 9007199254740994, 9007199254740995, 2];
        assert_eq!(
            sorted
                .iter()
                .filter_map(|row| match row.values[0] {
                    Value::Integer(id) => Some(id),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            expected_ids
        );
    }
}

#[test]
fn bounded_file_import_preserves_reviewed_source_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("manifest.json");
    let projection = dir.path().join("projection.tsv");
    std::fs::write(&manifest, MANIFEST).unwrap();
    std::fs::write(&projection, PROJECTION).unwrap();
    let destination = dir.path().join("destination");
    let receipt =
        Connection::migrate_vendor_logical_files_v1(&manifest, &projection, &destination).unwrap();
    assert_eq!(receipt.rows, 5);
    assert_eq!(std::fs::read(&manifest).unwrap(), MANIFEST);
    assert_eq!(std::fs::read(&projection).unwrap(), PROJECTION);
    let excessive = dir.path().join("too-big-manifest.json");
    std::fs::write(&excessive, vec![b'x'; MAX_MANIFEST_BYTES + 1]).unwrap();
    let absent = dir.path().join("absent");
    assert!(Connection::migrate_vendor_logical_files_v1(&excessive, &projection, &absent).is_err());
    assert!(!absent.exists());
}
#[test]
fn invalid_inventory_schema_projection_and_destination_reject_before_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let absent = dir.path().join("absent");
    let reject_manifest = |edit: fn(&mut serde_json::Value)| {
        let mut manifest = manifest_json();
        edit(&mut manifest);
        assert!(Connection::migrate_vendor_logical_v1(
            &encoded_manifest(&manifest),
            PROJECTION,
            &absent
        )
        .is_err());
        assert!(!absent.exists());
    };
    for edit in [
        (|m: &mut serde_json::Value| m["format_version"] = 2.into()) as fn(&mut serde_json::Value),
        |m| m["source"]["engine"] = "unknown".into(),
        |m| m["inventory"] = serde_json::json!([]),
        |m| m["inventory"][0]["name"] = "sibling".into(),
        |m| m["table"] = "bad_name".into(),
        |m| m["columns"][1]["type"]["precision"] = 39.into(),
        |m| m["columns"][1]["type"]["scale"] = 21.into(),
        |m| m["columns"][2]["name"] = "id".into(),
        |m| m["columns"][1]["primary_key"] = true.into(),
        |m| m["columns"][0]["nullable"] = true.into(),
        |m| m["columns"][2]["sql"] = "DROP TABLE ledger".into(),
        |m| m["row_count"] = 6.into(),
        |m| m["row_count"] = 10001.into(),
    ] {
        reject_manifest(edit);
    }
    for kind in ["trigger", "event"] {
        let mut manifest = manifest_json();
        manifest["inventory"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"kind":kind,"name":"unsupported"}));
        let result = Connection::migrate_vendor_logical_v1(
            &encoded_manifest(&manifest),
            PROJECTION,
            &absent,
        );
        assert!(
            matches!(result,Err(OxidbError::NotImplemented{feature}) if feature==format!("unsupported_object.{kind}"))
        );
        assert!(!absent.exists());
    }
    let text = std::str::from_utf8(PROJECTION).unwrap();
    for malformed in [
        text.replace("1\t-0.0100", "01\t-0.0100"),
        text.replace("1\t-0.0100", "1\t-0.010"),
        text.replace("1\t-0.0100", "1\t-0.01000"),
        text.replace("1\t-0.0100", "1\t10000000000000000.0000"),
        text.replace("1\t-0.0100", "1\tN"),
        text.replace("1\t-0.0100\tN", "1\t-0.0100\tTFF"),
        text.replace("1\t-0.0100\tN", "1\t-0.0100\tT0"),
        text.replace("1\t-0.0100\tN", "1\t-0.0100\tTaa"),
        text.replace("1\t-0.0100\tN", "1\t-0.0100\tN\tEXTRA"),
        text.replace("1\t-0.0100\tN", "1\t-0.0100"),
        text.replace("2\t9999999999999999.9999", "1\t9999999999999999.9999"),
        format!("{text}6\t0.0000\tN\n"),
    ] {
        assert!(
            Connection::migrate_vendor_logical_v1(MANIFEST, malformed.as_bytes(), &absent).is_err()
        );
        assert!(!absent.exists());
    }
    let existing = dir.path().join("existing");
    std::fs::create_dir(&existing).unwrap();
    std::fs::write(existing.join("sentinel"), b"keep").unwrap();
    assert!(Connection::migrate_vendor_logical_v1(MANIFEST, PROJECTION, &existing).is_err());
    assert_eq!(std::fs::read(existing.join("sentinel")).unwrap(), b"keep");
    assert_eq!(std::fs::read_dir(existing).unwrap().count(), 1);
}

#[test]
fn staged_vendor_import_rolls_back_real_written_rows() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging");
    let (_, tables) = prepare(MANIFEST, PROJECTION).unwrap();
    let mut db = Connection::open_decimal_transactional(&staging).unwrap();
    let seen = std::cell::Cell::new(0);
    let result = write_import_transaction(&mut db, &tables, |count| {
        seen.set(count);
        Err(reject("synthetic post-write failure"))
    });
    assert!(result.is_err());
    assert_eq!(seen.get(), 1);
    assert!(db.query_all("SELECT id FROM ledger").is_err());
    drop(db);
    let mut db = Connection::open_decimal_transactional(&staging).unwrap();
    assert!(db.query_all("SELECT id FROM ledger").is_err());
    assert!(!dir.path().join("profile").exists());
}

#[test]
#[ignore = "guarded synthetic subprocess import abandonment"]
fn vendor_import_abandon_worker() {
    let Some(raw) = std::env::var_os("KLEIO_VENDOR_IMPORT_FIXTURE") else {
        return;
    };
    let Ok(nonce) = std::env::var("KLEIO_VENDOR_IMPORT_NONCE") else {
        return;
    };
    let staging = PathBuf::from(raw);
    let parent = staging.parent().unwrap();
    assert_eq!(staging.file_name().unwrap(), "staging");
    assert!(
        nonce.starts_with("kleio-import-crash-") && parent.file_name().unwrap() == nonce.as_str()
    );
    let marker = parent.join("fixture-marker");
    assert!(std::fs::symlink_metadata(&marker).unwrap().file_type().is_file());
    assert_eq!(std::fs::read(&marker).unwrap(), nonce.as_bytes());
    assert!(!staging.exists());
    let canonical_parent = parent.canonicalize().unwrap();
    assert!(canonical_parent.starts_with(std::env::temp_dir().canonicalize().unwrap()));
    assert!(std::fs::symlink_metadata(parent).unwrap().file_type().is_dir());
    let staging = canonical_parent.join("staging");
    let (_, tables) = prepare(MANIFEST, PROJECTION).unwrap();
    let mut db = Connection::open_decimal_transactional(&staging).unwrap();
    write_import_transaction(&mut db, &tables, |count| {
        assert_eq!(count, 1);
        eprintln!("SYNTHETIC VENDOR WRITE BEFORE COMMIT");
        std::process::exit(0);
    })
    .unwrap();
    std::process::exit(1);
}

#[test]
fn abandoned_staged_vendor_import_is_unpublished_and_reopens_without_partial_rows() {
    let dir = tempfile::Builder::new().prefix("kleio-import-crash-").tempdir().unwrap();
    let nonce = dir.path().file_name().unwrap().to_str().unwrap();
    std::fs::write(dir.path().join("fixture-marker"), nonce.as_bytes()).unwrap();
    let staging = dir.path().join("staging");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "api::connection::vendor_import::tests::vendor_import_abandon_worker",
            "--nocapture",
        ])
        .env("KLEIO_VENDOR_IMPORT_FIXTURE", &staging)
        .env("KLEIO_VENDOR_IMPORT_NONCE", nonce)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("SYNTHETIC VENDOR WRITE BEFORE COMMIT")
    );
    assert!(!dir.path().join("profile").exists());
    let mut db = Connection::open_decimal_transactional(&staging).unwrap();
    assert!(db.query_all("SELECT id FROM ledger").is_err());
    db.execute("CREATE TABLE recovered (id INTEGER PRIMARY KEY,amount DECIMAL(20,4))").unwrap();
    db.execute("INSERT INTO recovered VALUES (1,1.0000)").unwrap();
    assert_eq!(db.query_all("SELECT id FROM recovered").unwrap().len(), 1);
}

#[test]
fn bounded_projection_handles_empty_table_exact_identifiers_and_nullable_numeric() {
    let dir = tempfile::tempdir().unwrap();
    let mut manifest = manifest_json();
    manifest["table"] = "Ledger".into();
    manifest["inventory"][0]["name"] = "Ledger".into();
    manifest["columns"][1]["nullable"] = true.into();
    manifest["row_count"] = 0.into();
    let first = dir.path().join("empty");
    let receipt =
        Connection::migrate_vendor_logical_v1(&encoded_manifest(&manifest), b"", &first).unwrap();
    let mut db = Connection::open_decimal_transactional(&receipt.profile_directory).unwrap();
    assert!(db.query_all("SELECT * FROM Ledger").unwrap().is_empty());
    assert!(db.query_all("SELECT * FROM ledger").is_err());
    manifest["row_count"] = 1.into();
    let second = dir.path().join("nullable");
    let receipt =
        Connection::migrate_vendor_logical_v1(&encoded_manifest(&manifest), b"-1\tN\tT\n", &second)
            .unwrap();
    let mut db = Connection::open_decimal_transactional(&receipt.profile_directory).unwrap();
    assert_eq!(
        db.query_first("SELECT amount,memo FROM Ledger WHERE id=-1").unwrap().unwrap().values,
        vec![Value::Null, Value::Text(String::new())]
    );
    let absent = dir.path().join("absent");
    let oversized = vec![b'x'; MAX_PROJECTION_BYTES + 1];
    assert!(Connection::migrate_vendor_logical_v1(MANIFEST, &oversized, &absent).is_err());
    assert!(!absent.exists());
    let huge_text = format!("-1\tN\tT{}\n", "41".repeat(MAX_TEXT_BYTES + 1));
    assert!(Connection::migrate_vendor_logical_v1(
        &encoded_manifest(&manifest),
        huge_text.as_bytes(),
        &absent
    )
    .is_err());
    assert!(!absent.exists());
}

#[test]
fn write_import_transaction_rolls_back_cleanly_on_preflight_rejections() {
    use super::super::migration::ReviewedTable;
    use crate::core::types::{ColumnDef, DataType, Schema};
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging");
    let mut db = Connection::open_decimal_transactional(&staging).unwrap();
    // Pre-create `ledger` so importing `alpha` then `ledger` hits preflight AlreadyExists
    // after `alpha` and its row were already written inside BEGIN.
    db.execute("CREATE TABLE ledger (id INTEGER PRIMARY KEY, amount DECIMAL(20, 4) NOT NULL)")
        .unwrap();
    db.execute("INSERT INTO ledger VALUES (99, 1.0000)").unwrap();

    let (_, mut tables) = prepare(MANIFEST, PROJECTION).unwrap();
    tables.insert(
        "alpha".into(),
        ReviewedTable {
            schema: Schema::new(vec![
                ColumnDef::primary_key("id".into(), ColumnType::Integer),
                ColumnDef::new("label".into(), ColumnType::Text, false),
            ]),
            rows: BTreeMap::from([(1, vec![DataType::Integer(1), DataType::String("ok".into())])]),
        },
    );
    let err = write_import_transaction(&mut db, &tables, |_| Ok(())).unwrap_err();
    assert!(
        matches!(err, OxidbError::AlreadyExists { .. }),
        "expected clean AlreadyExists (not rollback uncertainty), got {err:?}"
    );
    assert!(matches!(db.query_all("SELECT id FROM alpha"), Err(OxidbError::TableNotFound(_))));
    assert_eq!(db.query_all("SELECT id FROM ledger").unwrap().len(), 1);

    // Explicit NULL into a NOT NULL column on the second row must also fail preflight
    // without dropping the active transaction, rolling back the first row and table.
    let mut bad_null = BTreeMap::new();
    bad_null.insert(
        "beta".into(),
        ReviewedTable {
            schema: Schema::new(vec![
                ColumnDef::primary_key("id".into(), ColumnType::Integer),
                ColumnDef::new("label".into(), ColumnType::Text, false),
            ]),
            rows: BTreeMap::from([
                (1, vec![DataType::Integer(1), DataType::String("good".into())]),
                (2, vec![DataType::Integer(2), DataType::Null]),
            ]),
        },
    );
    let err = write_import_transaction(&mut db, &bad_null, |_| Ok(())).unwrap_err();
    assert!(
        matches!(err, OxidbError::ConstraintViolation(_)),
        "expected clean ConstraintViolation (not rollback uncertainty), got {err:?}"
    );
    assert!(matches!(db.query_all("SELECT id FROM beta"), Err(OxidbError::TableNotFound(_))));
}
