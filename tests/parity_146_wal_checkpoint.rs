//! Integration tests for Issue #146: crash-safe WAL checkpointing and compaction
//! across leased transactional profiles (v1, v2, v3).

use kleio::core::common::traits::{DataDeserializer, DataSerializer};
use kleio::core::common::types::Decimal;
use kleio::core::storage::engine::wal::WalEntry;
use kleio::{CommittedSnapshot, Connection, OxidbError, QueryResult, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

fn v1_rows(db: &mut Connection, sql: &str) -> BTreeMap<i64, String> {
    let QueryResult::Data(data) = db.query(sql).expect("query should succeed") else {
        panic!("expected query result data");
    };
    data.rows
        .into_iter()
        .map(|row| match row.values.as_slice() {
            [Value::Integer(id), Value::Text(name)] => (*id, name.clone()),
            other => panic!("unexpected row shape: {other:?}"),
        })
        .collect()
}

fn decimal_val(text: &str) -> Decimal {
    Decimal::parse_literal(text).expect("valid decimal literal")
}

fn read_wal_entries(path: &Path) -> Vec<WalEntry> {
    let file = File::open(path).expect("open WAL");
    let mut reader = BufReader::new(file);
    let mut entries = Vec::new();
    while !reader.fill_buf().expect("fill buf").is_empty() {
        entries.push(WalEntry::deserialize(&mut reader).expect("valid WAL entry"));
    }
    entries
}

#[test]
fn checkpoint_compacts_v1_preserves_watermarks_and_reopens_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("v1");
    let mut db = Connection::open_transactional(&profile).expect("open v1");
    db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)").expect("create table");
    db.execute("INSERT INTO items VALUES (1, 'initial')").expect("insert 1");
    for step in 0..40 {
        db.execute_with_params(
            "UPDATE items SET name = ? WHERE id = 1",
            &[Value::Text(format!("rev-{step}-{}", "x".repeat(512)))],
        )
        .expect("update");
    }
    db.execute("INSERT INTO items VALUES (2, 'second')").expect("insert 2");
    db.execute("DELETE FROM items WHERE id = 2").expect("delete 2");
    db.execute("BEGIN").expect("begin");
    db.execute("INSERT INTO items VALUES (3, 'rolled_back')").expect("insert 3");
    db.execute("ROLLBACK").expect("rollback");

    let wal_path = profile.join("rows.db.wal");
    let before_size = fs::metadata(&wal_path).expect("wal meta").len();
    assert!(before_size > 16_000, "expected substantial WAL before compaction: {before_size}");

    let receipt = db.checkpoint().expect("checkpoint v1");
    assert_eq!(receipt.wal_bytes_before, before_size);
    assert!(receipt.checkpoint_bytes > 0);
    assert_eq!(fs::metadata(&wal_path).expect("wal meta after").len(), 0);
    assert!(profile.join("checkpoint.snap").is_file());

    // Subsequent writes continue strictly past checkpoint watermarks.
    db.execute("INSERT INTO items VALUES (4, 'post-ckpt')").expect("insert post-ckpt");
    let post_entries = read_wal_entries(&wal_path);
    assert!(!post_entries.is_empty());
    for entry in &post_entries {
        let (lsn, tx) = match entry {
            WalEntry::Put { lsn, transaction_id, .. }
            | WalEntry::Delete { lsn, transaction_id, .. }
            | WalEntry::TransactionCommit { lsn, transaction_id }
            | WalEntry::TransactionRollback { lsn, transaction_id } => (*lsn, *transaction_id),
        };
        assert!(lsn >= receipt.base_lsn, "LSN {lsn} regressed below {}", receipt.base_lsn);
        assert!(
            tx > receipt.highest_tx_id,
            "tx {tx} reused or fell below {}",
            receipt.highest_tx_id
        );
    }

    // Second checkpoint + reopen.
    let second = db.checkpoint().expect("second checkpoint");
    assert!(second.base_lsn > receipt.base_lsn);
    assert!(second.highest_tx_id > receipt.highest_tx_id);
    drop(db);

    let mut reopened = Connection::open_transactional(&profile).expect("reopen v1");
    let expected =
        BTreeMap::from([(1, format!("rev-39-{}", "x".repeat(512))), (4, "post-ckpt".to_owned())]);
    assert_eq!(v1_rows(&mut reopened, "SELECT id, name FROM items"), expected);
    reopened.execute("INSERT INTO items VALUES (5, 'after-reopen')").expect("insert 5");
    assert_eq!(
        v1_rows(&mut reopened, "SELECT id, name FROM items").get(&5).map(String::as_str),
        Some("after-reopen")
    );
}

#[test]
fn checkpoint_preserves_v2_decimal_and_v3_named_index() {
    let dir = tempfile::tempdir().expect("tempdir");
    let v2_path = dir.path().join("v2");
    let mut v2 = Connection::open_decimal_transactional(&v2_path).expect("open v2");
    v2.execute("CREATE TABLE ledger (id INTEGER PRIMARY KEY, amount DECIMAL(20, 4))")
        .expect("create v2");
    v2.execute("INSERT INTO ledger VALUES (1, 9999999999999999.9998)").expect("insert low");
    v2.execute("INSERT INTO ledger VALUES (2, 9999999999999999.9999)").expect("insert high");
    let ckpt2 = v2.checkpoint().expect("checkpoint v2");
    assert!(ckpt2.checkpoint_bytes > 0);
    drop(v2);

    let mut v2_reopen = Connection::open_decimal_transactional(&v2_path).expect("reopen v2");
    let QueryResult::Data(data) =
        v2_reopen.query("SELECT id, amount FROM ledger ORDER BY amount, id").expect("query v2")
    else {
        panic!("expected v2 rows");
    };
    assert_eq!(data.rows.len(), 2);
    assert_eq!(data.rows[0].values[1], Value::Decimal(decimal_val("9999999999999999.9998")));
    assert_eq!(data.rows[1].values[1], Value::Decimal(decimal_val("9999999999999999.9999")));

    let v3_path = dir.path().join("v3");
    let mut v3 = Connection::open_indexed_decimal_transactional(&v3_path).expect("open v3");
    v3.execute("CREATE TABLE prices (id INTEGER PRIMARY KEY, price DECIMAL(10, 2))")
        .expect("create v3");
    v3.execute("INSERT INTO prices VALUES (1, 10.50), (2, 20.75)").expect("insert v3");
    v3.create_named_decimal_index("idxprice", "prices", "price", true).expect("create index");
    v3.checkpoint().expect("checkpoint v3");
    drop(v3);

    let mut v3_reopen =
        Connection::open_indexed_decimal_transactional(&v3_path).expect("reopen v3");
    let QueryResult::Data(found) =
        v3_reopen.query("SELECT id, price FROM prices WHERE price = 20.75").expect("indexed query")
    else {
        panic!("expected indexed rows");
    };
    assert_eq!(found.rows.len(), 1);
    assert_eq!(found.rows[0].values[0], Value::Integer(2));
    assert!(matches!(
        v3_reopen.execute("INSERT INTO prices VALUES (3, 10.50)"),
        Err(OxidbError::ConstraintViolation(_))
    ));
}

#[test]
fn crash_recovery_handles_orphan_tmp_prerotation_wal_corrupt_ckpt_and_torn_tail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("crash");
    let mut db = Connection::open_transactional(&profile).expect("open");
    db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)").expect("create");
    db.execute("INSERT INTO items VALUES (1, 'one'), (2, 'two')").expect("insert");
    let wal_path = profile.join("rows.db.wal");
    let old_wal = fs::read(&wal_path).expect("read old wal");
    db.checkpoint().expect("checkpoint");
    drop(db);

    // 1. Orphan truncated checkpoint.snap.tmp and rows.db.wal.next are cleaned up.
    fs::write(profile.join("checkpoint.snap.tmp"), b"partial garbage").expect("write tmp");
    fs::write(profile.join("rows.db.wal.next"), b"").expect("write wal next");
    let mut reopened = Connection::open_transactional(&profile).expect("reopen with orphans");
    assert!(!profile.join("checkpoint.snap.tmp").exists());
    assert!(!profile.join("rows.db.wal.next").exists());
    assert_eq!(
        v1_rows(&mut reopened, "SELECT id, name FROM items"),
        BTreeMap::from([(1, "one".to_owned()), (2, "two".to_owned())])
    );
    drop(reopened);

    // 2. Simulate crash between checkpoint rename and WAL rotation: old pre-ckpt WAL still present.
    fs::write(&wal_path, &old_wal).expect("restore pre-rotation wal");
    let mut reopened =
        Connection::open_transactional(&profile).expect("reopen with pre-rotation wal");
    assert_eq!(
        v1_rows(&mut reopened, "SELECT id, name FROM items"),
        BTreeMap::from([(1, "one".to_owned()), (2, "two".to_owned())])
    );
    reopened.execute("INSERT INTO items VALUES (3, 'three')").expect("insert post-crash");
    reopened.checkpoint().expect("re-checkpoint");
    drop(reopened);

    // 3. Torn unfinished WAL record appended after a checkpoint is cleanly trimmed.
    let before_torn = fs::read(&wal_path).expect("read empty wal");
    let mut partial = Vec::new();
    WalEntry::serialize(
        &WalEntry::Put {
            lsn: 999_999,
            transaction_id: 999_999,
            key: b"items_pk_id_99".to_vec(),
            value: b"{}".to_vec(),
        },
        &mut partial,
    )
    .expect("serialize entry");
    let truncated = &partial[..12];
    {
        let mut f = OpenOptions::new().append(true).open(&wal_path).expect("open wal append");
        f.write_all(truncated).expect("append partial");
    }
    let mut trimmed = Connection::open_transactional(&profile).expect("reopen trims torn tail");
    assert_eq!(trimmed.removed_log_bytes(), truncated.len() as u64);
    assert_eq!(fs::read(&wal_path).expect("wal after trim"), before_torn);
    assert_eq!(
        v1_rows(&mut trimmed, "SELECT id, name FROM items"),
        BTreeMap::from([(1, "one".to_owned()), (2, "two".to_owned()), (3, "three".to_owned())])
    );
    drop(trimmed);

    // 4. Corrupt checkpoint.snap fails closed without altering the file.
    let ckpt_path = profile.join("checkpoint.snap");
    let original_ckpt = fs::read(&ckpt_path).expect("read ckpt");
    let mut corrupt_ckpt = original_ckpt.clone();
    corrupt_ckpt[24] ^= 0xff;
    fs::write(&ckpt_path, &corrupt_ckpt).expect("write corrupt ckpt");
    assert!(matches!(Connection::open_transactional(&profile), Err(OxidbError::Storage(_))));
    assert_eq!(fs::read(&ckpt_path).expect("ckpt unchanged"), corrupt_ckpt);
}

#[test]
fn committed_snapshot_works_before_and_after_checkpoint_and_rejects_tampering() {
    let key = [7u8; 32];
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("obs");
    let mut db = Connection::open_transactional(&profile).expect("open");
    db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)").expect("create");
    db.execute("INSERT INTO items VALUES (1, 'alpha')").expect("insert alpha");

    let pre_receipt = db.committed_snapshot_receipt(&key).expect("pre receipt");
    let pre_snap = CommittedSnapshot::open(&profile, &pre_receipt, &key).expect("open pre");
    assert_eq!(
        pre_snap.table("items").expect("items").rows[0].values,
        vec![Value::Integer(1), Value::Text("alpha".into())]
    );

    db.execute("UPDATE items SET name = 'beta' WHERE id = 1").expect("update beta");
    db.checkpoint().expect("checkpoint");

    // Pre-checkpoint receipt no longer matches rotated WAL.
    assert!(matches!(
        CommittedSnapshot::open(&profile, &pre_receipt, &key),
        Err(OxidbError::Storage(_))
    ));

    let post_receipt = db.committed_snapshot_receipt(&key).expect("post receipt");
    let post_snap = CommittedSnapshot::open(&profile, &post_receipt, &key).expect("open post");
    assert_eq!(
        post_snap.table("items").expect("items").rows[0].values,
        vec![Value::Integer(1), Value::Text("beta".into())]
    );

    // Post-checkpoint writes append cleanly on top of the checkpointed receipt.
    db.execute("INSERT INTO items VALUES (2, 'gamma')").expect("insert gamma");
    let post_write_receipt = db.committed_snapshot_receipt(&key).expect("post write receipt");
    let post_write_snap =
        CommittedSnapshot::open(&profile, &post_write_receipt, &key).expect("open post write");
    assert_eq!(post_write_snap.table("items").expect("items").rows.len(), 2);
    // Earlier checkpoint receipt stays valid after later WAL appends.
    let replayed_post =
        CommittedSnapshot::open(&profile, &post_receipt, &key).expect("reopen post");
    assert_eq!(replayed_post.table("items").expect("items").rows.len(), 1);
    drop(db);

    // Tampering checkpoint.snap is rejected by the observer.
    let ckpt_path = profile.join("checkpoint.snap");
    let mut ckpt_bytes = fs::read(&ckpt_path).expect("read ckpt");
    let last = ckpt_bytes.len() - 1;
    ckpt_bytes[last] ^= 0x01;
    fs::write(&ckpt_path, &ckpt_bytes).expect("tamper ckpt");
    assert!(matches!(
        CommittedSnapshot::open(&profile, &post_receipt, &key),
        Err(OxidbError::Storage(_))
    ));
}
