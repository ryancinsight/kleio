use kleio::{CommittedSnapshot, Connection, QueryResult, Value};
use std::collections::BTreeMap;

/// Escaped in the log, two bytes long, and stored as it is.
const SECOND: &str = "\u{1}\u{e9}\u{7f}";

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

/// A profile whose log holds two committed rows, that log, and its length after the first.
fn two_committed_rows(profile: &std::path::Path) -> (std::path::PathBuf, Vec<u8>, usize) {
    let wal = profile.join("rows.db.wal");
    let mut db = Connection::open_transactional(profile).unwrap();
    db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO durable VALUES (1,'first')").unwrap();
    let first = std::fs::read(&wal).unwrap().len();
    db.execute(&format!("INSERT INTO durable VALUES (2,'{SECOND}')")).unwrap();
    drop(db);
    let log = std::fs::read(&wal).unwrap();
    (wal, log, first)
}

/// Open the profile on `log`, which must be refused and left as it is.
fn assert_refused(profile: &std::path::Path, log: &[u8], damage: &str) {
    let wal = profile.join("rows.db.wal");
    std::fs::write(&wal, log).unwrap();
    assert!(Connection::open_transactional(profile).is_err(), "{damage}");
    assert!(std::fs::read(&wal).unwrap() == log, "{damage}: the log changed");
}

/// Cut the log after every byte of the second statement, as a crash during its appends does.
#[test]
fn profile_reopens_after_a_crash_at_any_byte_of_the_last_statement() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("torn");
    let (wal, log, first) = two_committed_rows(&profile);
    let scan = "SELECT id, name FROM durable";
    for end in first..=log.len() {
        std::fs::write(&wal, &log[..end]).unwrap();
        let mut expected = BTreeMap::from([(1, "first".to_owned())]);
        if end == log.len() {
            expected.insert(2, SECOND.into());
        }
        let mut db = Connection::open_transactional(&profile).unwrap();
        assert_eq!(rows(&mut db, scan), expected, "cut at {end}");
        // Only the unfinished record is gone, and the log accepts records again.
        let kept = std::fs::read(&wal).unwrap();
        assert!(log[..end].starts_with(&kept), "cut at {end}");
        assert_eq!(db.removed_log_bytes(), (end - kept.len()) as u64, "cut at {end}");
        db.execute("INSERT INTO durable VALUES (3,'third')").unwrap();
        drop(db);
        expected.insert(3, "third".into());
        let mut db = Connection::open_transactional(&profile).unwrap();
        assert_eq!(rows(&mut db, scan), expected, "cut at {end}, reopened");
    }
}

/// Damage is not a torn append. It must not cost an acknowledged row in silence.
#[test]
fn profile_rejects_damage_and_leaves_the_log_alone() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("damaged");
    let (_, log, first) = two_committed_rows(&profile);
    let changed = |changes: &[(usize, u8)]| {
        let mut log = log.clone();
        changes.iter().for_each(|&(index, change)| log[index] ^= change);
        log
    };
    for index in 0..log.len() {
        for change in [0x01, 0x02, 0x04, 0x80, 0xff] {
            let damage = format!("byte {index} changed by {change:#04x}");
            assert_refused(&profile, &changed(&[(index, change)]), &damage);
        }
    }
    // The last commit takes 21 bytes. With another type it reads as an unfinished row.
    let commit = log.len() - 21;
    for index in commit + 1..log.len() {
        for operation in [0x03 ^ 0x01, 0x03 ^ 0x02] {
            let damage = format!("the last commit's type and byte {index}");
            assert_refused(&profile, &changed(&[(commit, operation), (index, 0x01)]), &damage);
        }
    }
    // A longer length swallows the commit behind it.
    for index in first + 17..first + 60 {
        for byte in commit..log.len() {
            let damage = format!("byte {index} of the last row and byte {byte} of its commit");
            assert_refused(&profile, &changed(&[(index, 0x01), (byte, 0x01)]), &damage);
        }
    }
    for fill in [0x00, 0x01, 0xff] {
        for start in 0..log.len() {
            let mut log = log.clone();
            log[start..].fill(fill);
            assert_refused(&profile, &log, &format!("{fill:#04x} from byte {start}"));
        }
    }
    assert_refused(&profile, &[&log[..], &[0x00]].concat(), "a trailing zero byte");
    assert_refused(&profile, &[&log[..], &[0xff]].concat(), "a stray byte");
    assert!(!profile.join("rows.db").exists());
    assert!(!profile.join("rows.tmp").exists());
}

/// A log that the profile does not admit stays whole, also when its end is torn.
#[test]
fn profile_validates_the_rows_before_it_removes_a_torn_record() {
    let dir = tempfile::tempdir().unwrap();
    let (decimal, plain) = (dir.path().join("decimal"), dir.path().join("plain"));
    let mut db = Connection::open_decimal_transactional(&decimal).unwrap();
    db.execute("CREATE TABLE prices (id INTEGER PRIMARY KEY, price DECIMAL(6,2))").unwrap();
    drop(db);
    drop(Connection::open_transactional(&plain).unwrap());
    let mut log = std::fs::read(decimal.join("rows.db.wal")).unwrap();
    log.extend([0x03, 0xff]);
    assert_refused(&plain, &log, "a decimal table in a plain profile");
}

/// Cut the log after every byte of an explicit multi-operation transaction, verifying
/// atomicity (all-or-nothing) and healthy reopening at every possible torn-append offset.
#[test]
fn profile_reopens_after_a_crash_at_any_byte_of_an_explicit_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("torn-explicit");
    let wal = profile.join("rows.db.wal");
    let mut db = Connection::open_transactional(&profile).unwrap();
    db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO durable VALUES (1,'first')").unwrap();
    let before_tx = std::fs::read(&wal).unwrap().len();
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE durable SET name='updated' WHERE id=1").unwrap();
    db.execute("INSERT INTO durable VALUES (2,'second')").unwrap();
    db.execute("COMMIT").unwrap();
    drop(db);
    let log = std::fs::read(&wal).unwrap();
    let scan = "SELECT id, name FROM durable";
    for end in before_tx..=log.len() {
        std::fs::write(&wal, &log[..end]).unwrap();
        let mut expected = if end == log.len() {
            BTreeMap::from([(1, "updated".to_owned()), (2, "second".to_owned())])
        } else {
            BTreeMap::from([(1, "first".to_owned())])
        };
        let mut db = Connection::open_transactional(&profile).unwrap();
        assert_eq!(rows(&mut db, scan), expected, "explicit tx cut at {end}");
        assert!(log[..end].starts_with(&std::fs::read(&wal).unwrap()), "explicit tx cut at {end}");
        db.execute("INSERT INTO durable VALUES (3,'after-recovery')").unwrap();
        drop(db);
        expected.insert(3, "after-recovery".into());
        let mut db = Connection::open_transactional(&profile).unwrap();
        assert_eq!(rows(&mut db, scan), expected, "explicit tx cut at {end}, reopened");
    }
}

/// A previously issued snapshot receipt remains valid across a subsequent torn append
/// and after reopening trims the incomplete tail.
#[test]
fn committed_snapshot_receipt_survives_subsequent_torn_append_and_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("torn-observer");
    let wal = profile.join("rows.db.wal");
    let key = [0x99u8; 32];

    let mut db = Connection::open_transactional(&profile).unwrap();
    db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO durable VALUES (1,'committed')").unwrap();
    let receipt = db.committed_snapshot_receipt(&key).unwrap();
    let before = std::fs::read(&wal).unwrap();
    db.execute("INSERT INTO durable VALUES (2,'second')").unwrap();
    drop(db);

    let full = std::fs::read(&wal).unwrap();
    let cut = before.len() + (full.len() - before.len()) / 2;
    let file = std::fs::OpenOptions::new().write(true).open(&wal).unwrap();
    file.set_len(cut as u64).unwrap();
    file.sync_all().unwrap();
    drop(file);

    let snap_before = CommittedSnapshot::open(&profile, &receipt, &key).unwrap();
    let rows_before: Vec<&[Value]> =
        snap_before.table("durable").unwrap().rows().map(|r| r.values.as_slice()).collect();
    assert_eq!(rows_before, vec![&[Value::Integer(1), Value::Text("committed".into())][..]]);

    let mut reopened = Connection::open_transactional(&profile).unwrap();
    assert_eq!(
        rows(&mut reopened, "SELECT id, name FROM durable"),
        BTreeMap::from([(1, "committed".to_owned())])
    );
    let snap_after = CommittedSnapshot::open(&profile, &receipt, &key).unwrap();
    let rows_after: Vec<&[Value]> =
        snap_after.table("durable").unwrap().rows().map(|r| r.values.as_slice()).collect();
    assert_eq!(rows_after, vec![&[Value::Integer(1), Value::Text("committed".into())][..]]);
}

/// Torn first-record append (at offset 0), torn DELETE, and torn ROLLBACK all reopen cleanly,
/// while flipping the op tag on a ROLLBACK record is still rejected without truncation.
#[test]
fn torn_first_record_delete_and_rollback_recover_cleanly() {
    // 1. Crash during the very first CREATE TABLE record (starting at WAL offset 0).
    let dir0 = tempfile::tempdir().unwrap();
    let p0 = dir0.path().join("first-record");
    let wal0 = p0.join("rows.db.wal");
    let mut db = Connection::open_transactional(&p0).unwrap();
    db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    drop(db);
    let create_log = std::fs::read(&wal0).unwrap();
    for cut in 1..create_log.len() {
        std::fs::write(&wal0, &create_log[..cut]).unwrap();
        let mut reopened = Connection::open_transactional(&p0).unwrap();
        assert!(reopened.query("SELECT id, name FROM durable").is_err(), "cut {cut}");
        reopened.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
        reopened.execute("INSERT INTO durable VALUES (1,'ok')").unwrap();
        assert_eq!(
            rows(&mut reopened, "SELECT id, name FROM durable"),
            BTreeMap::from([(1, "ok".to_owned())])
        );
    }

    // 2. Torn DELETE at every byte.
    let dir1 = tempfile::tempdir().unwrap();
    let p1 = dir1.path().join("torn-delete");
    let wal1 = p1.join("rows.db.wal");
    let mut db = Connection::open_transactional(&p1).unwrap();
    db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO durable VALUES (1,'keep')").unwrap();
    let before_del = std::fs::read(&wal1).unwrap().len();
    db.execute("DELETE FROM durable WHERE id = 1").unwrap();
    drop(db);
    let del_log = std::fs::read(&wal1).unwrap();
    for cut in before_del..=del_log.len() {
        std::fs::write(&wal1, &del_log[..cut]).unwrap();
        let mut reopened = Connection::open_transactional(&p1).unwrap();
        let expected = if cut == del_log.len() {
            BTreeMap::new()
        } else {
            BTreeMap::from([(1, "keep".to_owned())])
        };
        assert_eq!(rows(&mut reopened, "SELECT id, name FROM durable"), expected, "del cut {cut}");
    }

    // 3. Torn ROLLBACK at every byte, plus corrupted ROLLBACK op-tag rejection.
    let dir2 = tempfile::tempdir().unwrap();
    let p2 = dir2.path().join("torn-rollback");
    let wal2 = p2.join("rows.db.wal");
    let mut db = Connection::open_transactional(&p2).unwrap();
    db.execute("CREATE TABLE durable (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO durable VALUES (1,'seed')").unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO durable VALUES (2,'aborted')").unwrap();
    let before_rb = std::fs::read(&wal2).unwrap().len();
    db.execute("ROLLBACK").unwrap();
    drop(db);
    let rb_log = std::fs::read(&wal2).unwrap();
    assert!(rb_log.len() > before_rb);
    for cut in before_rb..=rb_log.len() {
        std::fs::write(&wal2, &rb_log[..cut]).unwrap();
        let mut reopened = Connection::open_transactional(&p2).unwrap();
        assert_eq!(
            rows(&mut reopened, "SELECT id, name FROM durable"),
            BTreeMap::from([(1, "seed".to_owned())]),
            "rb cut {cut}"
        );
        reopened.execute("INSERT INTO durable VALUES (3,'next')").unwrap();
    }
    let mut damaged_rb = rb_log.clone();
    damaged_rb[before_rb] = 0x01; // Flip ROLLBACK (0x04) to PUT (0x01).
    std::fs::write(&wal2, &damaged_rb).unwrap();
    assert!(Connection::open_transactional(&p2).is_err());
    assert_eq!(std::fs::read(&wal2).unwrap(), damaged_rb);
}

/// Torn WAL recovery also holds on v2 decimal and v3 indexed-decimal leased profiles,
/// keeping the derived named decimal index consistent after reopen.
#[test]
fn torn_append_recovers_cleanly_for_decimal_and_indexed_decimal_profiles() {
    for indexed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join(if indexed { "v3-torn" } else { "v2-torn" });
        let wal = profile.join("rows.db.wal");
        let open = |p: &std::path::Path| {
            if indexed {
                Connection::open_indexed_decimal_transactional(p)
            } else {
                Connection::open_decimal_transactional(p)
            }
        };

        let mut db = open(&profile).unwrap();
        db.execute("CREATE TABLE ledger (id INTEGER PRIMARY KEY, amount DECIMAL(10, 2))").unwrap();
        if indexed {
            db.execute("CREATE INDEX AmountIndex ON ledger (amount)").unwrap();
        }
        db.execute("INSERT INTO ledger VALUES (1, 10.50)").unwrap();
        let before = std::fs::read(&wal).unwrap().len();
        db.execute("INSERT INTO ledger VALUES (2, 25.00)").unwrap();
        drop(db);

        let full = std::fs::read(&wal).unwrap();
        let cut = before + (full.len() - before) / 2;
        std::fs::write(&wal, &full[..cut]).unwrap();

        let mut reopened = open(&profile).unwrap();
        let rows_after =
            reopened.query_all("SELECT id, amount FROM ledger WHERE amount = 10.50").unwrap();
        assert_eq!(rows_after.len(), 1);
        assert_eq!(rows_after[0].values[0], Value::Integer(1));
        assert!(reopened
            .query_all("SELECT id, amount FROM ledger WHERE amount = 25.00")
            .unwrap()
            .is_empty());

        reopened.execute("INSERT INTO ledger VALUES (2, 25.00)").unwrap();
        drop(reopened);

        let mut verified = open(&profile).unwrap();
        assert_eq!(
            verified.query_all("SELECT id, amount FROM ledger WHERE amount = 25.00").unwrap().len(),
            1
        );
    }
}
