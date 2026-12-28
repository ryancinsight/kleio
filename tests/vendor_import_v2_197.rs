//! Integration tests for version-2 multi-table vendor logical importer (#197).

use kleio::{Connection, QueryResult, Value};
use std::io::Write;
use tempfile::tempdir;

fn query_rows(conn: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    match conn.query(sql).expect("query failed") {
        QueryResult::Data(ds) => ds.rows.into_iter().map(|r| r.values).collect(),
        other => panic!("expected Data result, got {other:?}"),
    }
}

#[test]
fn pg_multitable_all_v4_types_constraints_and_sequences_roundtrip() {
    let dir = tempdir().expect("tempdir");
    let dest = dir.path().join("migrated");

    let manifest = serde_json::json!({
        "format_version": 2,
        "source": {
            "engine": "postgresql",
            "version": "16.4",
            "namespace": "public"
        },
        "tables": [
            {
                "table_name": "orgs",
                "row_count": 2,
                "columns": [
                    {
                        "name": "id",
                        "type": { "kind": "int64" },
                        "nullable": false,
                        "primary_key": true,
                        "sequence": { "kind": "serial" }
                    },
                    {
                        "name": "code",
                        "type": { "kind": "varchar", "max_len": 16 },
                        "nullable": false,
                        "unique": true
                    },
                    {
                        "name": "tier",
                        "type": { "kind": "utf8" },
                        "nullable": false,
                        "default_expr": "'standard'"
                    }
                ]
            },
            {
                "table_name": "records",
                "row_count": 2,
                "columns": [
                    {
                        "name": "id",
                        "type": { "kind": "int64" },
                        "nullable": false,
                        "sequence": { "kind": "identity", "always": true }
                    },
                    {
                        "name": "orgid",
                        "type": { "kind": "int64" },
                        "nullable": false
                    },
                    {
                        "name": "flag",
                        "type": { "kind": "boolean" },
                        "nullable": false
                    },
                    {
                        "name": "score",
                        "type": { "kind": "float64" },
                        "nullable": true,
                        "check_expr": "score >= 0"
                    },
                    {
                        "name": "amount",
                        "type": { "kind": "decimal", "precision": 10, "scale": 2 },
                        "nullable": false
                    },
                    {
                        "name": "ratio",
                        "type": { "kind": "numeric" },
                        "nullable": true
                    },
                    {
                        "name": "raw",
                        "type": { "kind": "bytes" },
                        "nullable": false
                    },
                    {
                        "name": "d",
                        "type": { "kind": "date" },
                        "nullable": false
                    },
                    {
                        "name": "t",
                        "type": { "kind": "time" },
                        "nullable": false
                    },
                    {
                        "name": "ts",
                        "type": { "kind": "timestamp" },
                        "nullable": false
                    },
                    {
                        "name": "tstz",
                        "type": { "kind": "timestamp_tz" },
                        "nullable": false
                    },
                    {
                        "name": "dur",
                        "type": { "kind": "interval" },
                        "nullable": false
                    },
                    {
                        "name": "uid",
                        "type": { "kind": "uuid" },
                        "nullable": false
                    },
                    {
                        "name": "meta",
                        "type": { "kind": "json" },
                        "nullable": true
                    },
                    {
                        "name": "metab",
                        "type": { "kind": "jsonb" },
                        "nullable": true
                    }
                ],
                "primary_key_columns": ["id", "orgid"],
                "foreign_keys": [
                    {
                        "columns": ["orgid"],
                        "ref_table": "orgs",
                        "ref_columns": ["id"],
                        "on_delete": "restrict",
                        "on_update": "no_action"
                    }
                ]
            }
        ],
        "sequences": [
            { "table": "orgs", "column": "id", "current_value": 100 },
            { "table": "records", "column": "id", "current_value": 500 }
        ]
    });

    let orgs_rows = concat!(
        r#"{"id":1,"code":"ALPHA"}"#,
        "\n",
        r#"{"id":2,"code":"BETA","tier":"pro"}"#,
        "\n",
    );
    let records_rows = concat!(
        r#"{"id":10,"orgid":1,"flag":true,"score":98.5,"amount":"123.45","ratio":"3.14159","raw":"\\xDEADBEEF","d":"2026-12-27","t":"14:30:00","ts":"2026-12-27 14:30:00","tstz":"2026-12-27T14:30:00+00:00","dur":"1 day 02:00:00","uid":"550e8400-e29b-41d4-a716-446655440000","meta":{"k":"v"},"metab":[1,2,3]}"#,
        "\n",
        r#"{"id":11,"orgid":2,"flag":false,"score":null,"amount":"0.00","ratio":null,"raw":"0A0B","d":"2026-01-01","t":"00:00:00","ts":"2026-01-01 00:00:00","tstz":"2026-01-01T00:00:00+00:00","dur":"30 seconds","uid":"6ba7b810-9dad-11d1-80b4-00c04fd430c8","meta":null,"metab":{"ok":true}}"#,
        "\n",
    );

    let receipt = Connection::migrate_vendor_logical_v2(
        serde_json::to_vec(&manifest).expect("json").as_slice(),
        &[("orgs", orgs_rows.as_bytes()), ("records", records_rows.as_bytes())],
        &dest,
    )
    .expect("v2 import failed");

    assert_eq!(receipt.format_version, 2);
    assert_eq!(receipt.storage_format, "v4");
    assert_eq!(receipt.source_engine, "postgresql");
    assert_eq!(receipt.total_rows, 4);
    assert_eq!(receipt.sequences_restored, 2);

    let mut conn =
        Connection::open_sql_transactional(&receipt.profile_directory).expect("reopen v4");
    let orgs = query_rows(&mut conn, "SELECT id, code, tier FROM orgs ORDER BY id");
    assert_eq!(
        orgs,
        vec![
            vec![Value::Integer(1), Value::Text("ALPHA".into()), Value::Text("standard".into())],
            vec![Value::Integer(2), Value::Text("BETA".into()), Value::Text("pro".into())],
        ]
    );

    let recs = query_rows(&mut conn, "SELECT id, orgid, flag FROM records ORDER BY id");
    assert_eq!(
        recs,
        vec![
            vec![Value::Integer(10), Value::Integer(1), Value::Boolean(true)],
            vec![Value::Integer(11), Value::Integer(2), Value::Boolean(false)],
        ]
    );

    // Sequence continuity after reopen: next omitted SERIAL insert gets 101.
    conn.execute("INSERT INTO orgs (code) VALUES ('GAMMA')").expect("serial insert");
    let gamma = query_rows(&mut conn, "SELECT id FROM orgs WHERE code = 'GAMMA'");
    assert_eq!(gamma, vec![vec![Value::Integer(101)]]);

    // Check constraint remains enforced on reopened v4 database.
    let err = conn.execute(
        "INSERT INTO records (orgid, flag, score, amount, raw, d, t, ts, tstz, dur, uid) VALUES (1, true, -5.0, '1.00', 'X''AA''', '2026-01-01', '00:00:00', '2026-01-01 00:00:00', '2026-01-01T00:00:00+00:00', '1 second', '550e8400-e29b-41d4-a716-446655440000')",
    );
    assert!(err.is_err(), "negative score must violate CHECK constraint");
}

#[test]
fn mariadb_file_streaming_import_batches_over_1200_rows() {
    let dir = tempdir().expect("tempdir");
    let src_dir = dir.path().join("src");
    std::fs::create_dir(&src_dir).expect("mkdir src");
    let dest = dir.path().join("dest");

    let row_count = 1205usize;
    let proj_path = src_dir.join("items.jsonl");
    {
        let mut f = std::fs::File::create(&proj_path).expect("create jsonl");
        for i in 1..=row_count {
            writeln!(f, r#"{{"id":{i},"name":"item{i}","active":{}}}"#, i % 2 == 0).expect("write");
        }
    }

    let manifest = serde_json::json!({
        "format_version": 2,
        "source": {
            "engine": "mariadb",
            "version": "11.4.2",
            "namespace": "appdb"
        },
        "tables": [
            {
                "table_name": "items",
                "projection_file": "items.jsonl",
                "row_count": row_count,
                "columns": [
                    { "name": "id", "type": { "kind": "int64" }, "nullable": false, "primary_key": true },
                    { "name": "name", "type": { "kind": "utf8" }, "nullable": false },
                    { "name": "active", "type": { "kind": "boolean" }, "nullable": false }
                ]
            }
        ]
    });
    let manifest_path = src_dir.join("manifest.json");
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).expect("json")).expect("write");

    let receipt =
        Connection::migrate_vendor_logical_files_v2(&manifest_path, &dest).expect("file import");
    assert_eq!(receipt.source_engine, "mariadb");
    assert_eq!(receipt.total_rows, row_count);
    assert_eq!(receipt.tables[0].rows, row_count);

    let mut conn =
        Connection::open_sql_transactional(&receipt.profile_directory).expect("reopen v4");
    let counted = query_rows(&mut conn, "SELECT COUNT(*) FROM items");
    assert_eq!(counted, vec![vec![Value::Integer(row_count as i64)]]);
}

#[test]
fn fail_closed_negative_cases_never_publish_destination() {
    let dir = tempdir().expect("tempdir");

    // 1. Wrong format_version
    let dest1 = dir.path().join("dest1");
    let bad_ver = br#"{"format_version":1,"source":{"engine":"postgresql","version":"16","namespace":"p"},"tables":[]}"#;
    assert!(Connection::migrate_vendor_logical_v2(bad_ver, &[], &dest1).is_err());
    assert!(!dest1.exists());

    // 2. Path traversal in projection_file
    let src_dir = dir.path().join("src2");
    std::fs::create_dir(&src_dir).expect("mkdir");
    let manifest_trav = serde_json::json!({
        "format_version": 2,
        "source": { "engine": "postgresql", "version": "16", "namespace": "p" },
        "tables": [{
            "table_name": "t",
            "projection_file": "../escape.jsonl",
            "row_count": 0,
            "columns": [{ "name": "id", "type": { "kind": "int64" }, "nullable": false, "primary_key": true }]
        }]
    });
    let mpath = src_dir.join("manifest.json");
    std::fs::write(&mpath, serde_json::to_vec(&manifest_trav).expect("json")).expect("write");
    let dest2 = dir.path().join("dest2");
    assert!(Connection::migrate_vendor_logical_files_v2(&mpath, &dest2).is_err());
    assert!(!dest2.exists());

    // 3. Unknown JSON key in row
    let single_manifest = serde_json::json!({
        "format_version": 2,
        "source": { "engine": "postgresql", "version": "16", "namespace": "p" },
        "tables": [{
            "table_name": "t",
            "row_count": 1,
            "columns": [
                { "name": "id", "type": { "kind": "int64" }, "nullable": false, "primary_key": true },
                { "name": "val", "type": { "kind": "int64" }, "nullable": false, "check_expr": "val > 0" }
            ]
        }]
    });
    let mb = serde_json::to_vec(&single_manifest).expect("json");
    let dest3 = dir.path().join("dest3");
    assert!(Connection::migrate_vendor_logical_v2(
        &mb,
        &[("t", br#"{"id":1,"val":5,"extra":9}"#)],
        &dest3
    )
    .is_err());
    assert!(!dest3.exists());

    // 4. CHECK constraint violation
    let dest4 = dir.path().join("dest4");
    assert!(Connection::migrate_vendor_logical_v2(&mb, &[("t", br#"{"id":1,"val":-1}"#)], &dest4)
        .is_err());
    assert!(!dest4.exists());

    // 5. Row count mismatch
    let dest5 = dir.path().join("dest5");
    assert!(Connection::migrate_vendor_logical_v2(
        &mb,
        &[("t", br#"{"id":1,"val":1}\n{"id":2,"val":2}"#)],
        &dest5
    )
    .is_err());
    assert!(!dest5.exists());

    // 6. FOREIGN KEY violation
    let fk_manifest = serde_json::json!({
        "format_version": 2,
        "source": { "engine": "postgresql", "version": "16", "namespace": "p" },
        "tables": [
            {
                "table_name": "parent",
                "row_count": 1,
                "columns": [{ "name": "id", "type": { "kind": "int64" }, "nullable": false, "primary_key": true }]
            },
            {
                "table_name": "child",
                "row_count": 1,
                "columns": [
                    { "name": "id", "type": { "kind": "int64" }, "nullable": false, "primary_key": true },
                    { "name": "pid", "type": { "kind": "int64" }, "nullable": false }
                ],
                "foreign_keys": [{ "columns": ["pid"], "ref_table": "parent", "ref_columns": ["id"] }]
            }
        ]
    });
    let dest6 = dir.path().join("dest6");
    assert!(Connection::migrate_vendor_logical_v2(
        serde_json::to_vec(&fk_manifest).expect("json").as_slice(),
        &[("parent", br#"{"id":1}"#), ("child", br#"{"id":1,"pid":999}"#)],
        &dest6
    )
    .is_err());
    assert!(!dest6.exists());
}
