//! Offline OpenSDT consumer contract. Only synthetic IDs and opaque revision
//! references cross the SQL boundary. RITK owns asset decoding and verification.
use anyhow::{bail, ensure, Result};
use kleio::{CommittedSnapshot, Connection, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

#[derive(Debug, PartialEq, Eq)]
struct Revision {
    subject: String,
    version: i64,
    reference: String,
}

struct Catalog(Connection);
impl Catalog {
    fn create(path: &Path) -> Result<Self> {
        let mut db = Connection::open_transactional(path)?;
        db.execute("CREATE TABLE revisions (id INTEGER PRIMARY KEY, subject TEXT, version INTEGER, asset TEXT)")?;
        Ok(Self(db))
    }

    fn open(path: &Path) -> Result<Self> {
        Ok(Self(Connection::open_transactional(path)?))
    }

    fn decode_row(values: &[Value]) -> Result<(i64, Revision)> {
        let [Value::Integer(key), Value::Text(subject), Value::Integer(version), Value::Text(asset)] =
            values
        else {
            bail!("invalid catalog types")
        };
        ensure!(*key > 0 && *version > 0 && !subject.is_empty() && !asset.is_empty());
        Ok((
            *key,
            Revision { subject: subject.clone(), version: *version, reference: asset.clone() },
        ))
    }

    fn rows(&mut self) -> Result<BTreeMap<i64, Revision>> {
        let mut entries = BTreeMap::new();
        for row in self.0.query_all("SELECT * FROM revisions")? {
            let (key, revision) = Self::decode_row(&row.values)?;
            ensure!(entries.insert(key, revision).is_none());
        }
        let mut latest = BTreeMap::new();
        for item in entries.values() {
            let last = latest.entry(&item.subject).or_insert(0_i64);
            ensure!(last.checked_add(1) == Some(item.version), "invalid revision sequence");
            *last = item.version;
        }
        Ok(entries)
    }

    fn by_id(&mut self, id: i64) -> Result<Option<Revision>> {
        let matches = self.0.query_all(&format!(
            "SELECT id, subject, version, asset FROM revisions WHERE id = {id}"
        ))?;
        ensure!(matches.len() <= 1, "duplicate primary key in catalog");
        matches
            .first()
            .map(|row| {
                let (key, rev) = Self::decode_row(&row.values)?;
                ensure!(key == id, "primary key mismatch");
                Ok(rev)
            })
            .transpose()
    }

    fn append(&mut self, subject: &str, expected: i64, reference: &str) -> Result<i64> {
        ensure!(!subject.is_empty() && !reference.is_empty());
        self.0.begin_transaction()?;
        let staged = (|| -> Result<i64> {
            let rows = self.rows()?;
            let current =
                rows.values().rev().find(|r| r.subject == subject).map_or(0, |r| r.version);
            ensure!(current == expected, "stale revision");
            let next =
                current.checked_add(1).ok_or_else(|| anyhow::anyhow!("revision overflow"))?;
            let key = rows
                .keys()
                .next_back()
                .copied()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("key overflow"))?;
            self.0.execute_with_params(
                "INSERT INTO revisions VALUES (?, ?, ?, ?)",
                &[
                    Value::Integer(key),
                    Value::Text(subject.into()),
                    Value::Integer(next),
                    Value::Text(reference.into()),
                ],
            )?;
            Ok(next)
        })();
        match staged {
            Ok(id) => {
                self.0.commit()?;
                Ok(id)
            }
            Err(err) => {
                self.0.rollback()?;
                Err(err)
            }
        }
    }
}

fn summary(history: &BTreeMap<i64, Revision>) -> Vec<(i64, &str, i64, &str)> {
    history
        .iter()
        .map(|(&id, r)| (id, r.subject.as_str(), r.version, r.reference.as_str()))
        .collect()
}

fn run_worker(path: &Path, mode: &str) -> String {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "catalog_worker", "--nocapture"])
        .env("KLEIO_CATALOG_PATH", path)
        .env("KLEIO_CATALOG_MODE", mode)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "worker {mode} failed: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

#[test]
#[ignore = "private subprocess entry point for synthetic catalog verification"]
fn catalog_worker() {
    let path = std::env::var_os("KLEIO_CATALOG_PATH").unwrap();
    let mode = std::env::var("KLEIO_CATALOG_MODE").unwrap();
    match mode.as_str() {
        "seed" => {
            let mut db = Catalog::create(Path::new(&path)).unwrap();
            assert_eq!(db.append("phantom-a", 0, "manifest-a1").unwrap(), 1);
            assert_eq!(db.append("phantom-b", 0, "manifest-b1").unwrap(), 1);
            assert_eq!(db.append("phantom-a", 1, "manifest-a2").unwrap(), 2);
        }
        "stale-clean" | "stale-abrupt" | "staged-abrupt" => {
            let mut db = Catalog::open(Path::new(&path)).unwrap();
            for (subject, expected) in [
                ("phantom-a", 0),
                ("phantom-a", 1),
                ("phantom-a", 3),
                ("phantom-b", 0),
                ("phantom-c", 1),
                ("phantom-a", -1),
            ] {
                assert_eq!(
                    db.append(subject, expected, "stale-ref").unwrap_err().to_string(),
                    "stale revision"
                );
            }
            if mode == "staged-abrupt" {
                db.0.begin_transaction().unwrap();
                db.0.execute("INSERT INTO revisions VALUES (4,'phantom-a',3,'uncommitted-crash')")
                    .unwrap();
                std::process::exit(0);
            }
            if mode == "stale-abrupt" {
                std::process::exit(0);
            }
        }
        "verify-and-advance" => {
            let mut db = Catalog::open(Path::new(&path)).unwrap();
            let history = db.rows().unwrap();
            assert_eq!(
                summary(&history),
                vec![
                    (1, "phantom-a", 1, "manifest-a1"),
                    (2, "phantom-b", 1, "manifest-b1"),
                    (3, "phantom-a", 2, "manifest-a2"),
                ]
            );
            assert_eq!(
                db.by_id(3).unwrap(),
                Some(Revision {
                    subject: "phantom-a".into(),
                    version: 2,
                    reference: "manifest-a2".into(),
                })
            );
            assert_eq!(db.by_id(4).unwrap(), None);
            assert_eq!(
                db.append("phantom-a", 1, "stale-after-reopen").unwrap_err().to_string(),
                "stale revision"
            );
            assert_eq!(db.append("phantom-a", 2, "manifest-a3").unwrap(), 3);
            println!("advanced=3");
        }
        other => panic!("unknown catalog worker mode: {other}"),
    }
}

#[test]
fn synthetic_revision_history_survives_conflicts_and_abandoned_publication() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("catalog");
    let mut db = Catalog::create(&path)?;
    assert_eq!(db.append("phantom-a", 0, "manifest-a1")?, 1);
    assert_eq!(db.append("phantom-b", 0, "manifest-b1")?, 1);
    assert_eq!(db.append("phantom-a", 0, "stale").unwrap_err().to_string(), "stale revision");
    assert_eq!(db.append("phantom-a", 1, "manifest-a2")?, 2);
    assert!(Connection::open_transactional(&path).is_err());
    db.0.begin_transaction()?;
    db.0.execute("INSERT INTO revisions VALUES (4,'phantom-a',3,'abandoned')")?;
    drop(db);
    let mut db = Catalog::open(&path)?;
    let history = db.rows()?;
    let actual: Vec<_> =
        history.values().map(|r| (r.subject.as_str(), r.version, r.reference.as_str())).collect();
    assert_eq!(
        actual,
        [
            ("phantom-a", 1, "manifest-a1"),
            ("phantom-b", 1, "manifest-b1"),
            ("phantom-a", 2, "manifest-a2")
        ]
    );
    assert_eq!(db.append("phantom-a", 2, "manifest-a3")?, 3);
    Ok(())
}

#[test]
fn stale_revision_rejection_preserves_committed_state_across_reopen() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("catalog-stale-reopen");

    let mut db = Catalog::create(&path)?;
    assert_eq!(db.append("phantom-a", 0, "manifest-a1")?, 1);
    assert_eq!(db.append("phantom-b", 0, "manifest-b1")?, 1);
    assert_eq!(db.append("phantom-a", 1, "manifest-a2")?, 2);

    // Reject stale, future, missing-subject, and negative expected revisions.
    for (subject, expected) in [
        ("phantom-a", 0),
        ("phantom-a", 1),
        ("phantom-a", 3),
        ("phantom-b", 0),
        ("phantom-c", 1),
        ("phantom-a", -1),
    ] {
        assert_eq!(
            db.append(subject, expected, "rejected-ref").unwrap_err().to_string(),
            "stale revision"
        );
    }
    drop(db);

    // Reopen and verify exact committed state via both full scan and primary-key lookups.
    let mut reopened = Catalog::open(&path)?;
    let expected_rows = vec![
        (1, "phantom-a", 1, "manifest-a1"),
        (2, "phantom-b", 1, "manifest-b1"),
        (3, "phantom-a", 2, "manifest-a2"),
    ];
    assert_eq!(summary(&reopened.rows()?), expected_rows);
    assert_eq!(
        reopened.by_id(1)?,
        Some(Revision { subject: "phantom-a".into(), version: 1, reference: "manifest-a1".into() })
    );
    assert_eq!(
        reopened.by_id(2)?,
        Some(Revision { subject: "phantom-b".into(), version: 1, reference: "manifest-b1".into() })
    );
    assert_eq!(
        reopened.by_id(3)?,
        Some(Revision { subject: "phantom-a".into(), version: 2, reference: "manifest-a2".into() })
    );
    assert_eq!(reopened.by_id(4)?, None);

    // Stale revision rejection must still hold after reopen, then reopen again.
    assert_eq!(
        reopened.append("phantom-a", 1, "stale-after-reopen").unwrap_err().to_string(),
        "stale revision"
    );
    drop(reopened);

    let mut reopened_again = Catalog::open(&path)?;
    assert_eq!(summary(&reopened_again.rows()?), expected_rows);
    assert_eq!(reopened_again.append("phantom-a", 2, "manifest-a3")?, 3);
    drop(reopened_again);

    let mut final_db = Catalog::open(&path)?;
    assert_eq!(
        summary(&final_db.rows()?),
        vec![
            (1, "phantom-a", 1, "manifest-a1"),
            (2, "phantom-b", 1, "manifest-b1"),
            (3, "phantom-a", 2, "manifest-a2"),
            (4, "phantom-a", 3, "manifest-a3"),
        ]
    );
    assert_eq!(
        final_db.by_id(4)?,
        Some(Revision { subject: "phantom-a".into(), version: 3, reference: "manifest-a3".into() })
    );
    Ok(())
}

#[test]
fn stale_revision_rejection_verified_across_subprocesses() -> Result<()> {
    for stale_mode in ["stale-clean", "stale-abrupt", "staged-abrupt"] {
        let root = tempfile::tempdir()?;
        let path = root.path().join(stale_mode);
        run_worker(&path, "seed");
        run_worker(&path, stale_mode);
        let out = run_worker(&path, "verify-and-advance");
        assert!(out.contains("advanced=3"), "{stale_mode}: {out}");

        let mut db = Catalog::open(&path)?;
        assert_eq!(
            summary(&db.rows()?),
            vec![
                (1, "phantom-a", 1, "manifest-a1"),
                (2, "phantom-b", 1, "manifest-b1"),
                (3, "phantom-a", 2, "manifest-a2"),
                (4, "phantom-a", 3, "manifest-a3"),
            ]
        );
    }
    Ok(())
}

#[test]
fn staged_write_and_pk_conflict_rollback_preserve_committed_catalog_across_reopen() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("catalog-staged-conflict");
    let mut db = Catalog::create(&path)?;
    assert_eq!(db.append("phantom-a", 0, "manifest-a1")?, 1);
    assert_eq!(db.append("phantom-a", 1, "manifest-a2")?, 2);

    // 1. Stale caller tries an optimistic INSERT with an already-committed primary key, then rolls back.
    db.0.begin_transaction()?;
    assert!(db
        .0
        .execute_with_params(
            "INSERT INTO revisions VALUES (?, ?, ?, ?)",
            &[
                Value::Integer(2),
                Value::Text("phantom-a".into()),
                Value::Integer(2),
                Value::Text("stale-pk-collision".into()),
            ],
        )
        .is_err());
    db.0.rollback()?;

    // 2. Caller stages a new row inside a transaction, then rolls back after detecting staleness.
    db.0.begin_transaction()?;
    db.0.execute_with_params(
        "INSERT INTO revisions VALUES (?, ?, ?, ?)",
        &[
            Value::Integer(3),
            Value::Text("phantom-a".into()),
            Value::Integer(3),
            Value::Text("staged-then-rolled-back".into()),
        ],
    )?;
    db.0.rollback()?;
    drop(db);

    let mut reopened = Catalog::open(&path)?;
    assert_eq!(
        summary(&reopened.rows()?),
        vec![(1, "phantom-a", 1, "manifest-a1"), (2, "phantom-a", 2, "manifest-a2")]
    );
    assert_eq!(
        reopened.by_id(2)?,
        Some(Revision { subject: "phantom-a".into(), version: 2, reference: "manifest-a2".into() })
    );
    assert_eq!(reopened.by_id(3)?, None);
    assert_eq!(reopened.append("phantom-a", 2, "manifest-a3")?, 3);
    Ok(())
}

#[test]
fn synthetic_catalog_recovers_torn_append_and_preserves_revision_guard() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("catalog-torn");
    let wal = path.join("rows.db.wal");

    let mut db = Catalog::create(&path)?;
    assert_eq!(db.append("phantom-a", 0, "manifest-a1")?, 1);
    assert_eq!(db.append("phantom-b", 0, "manifest-b1")?, 1);
    let committed_end = std::fs::read(&wal)?.len();
    assert_eq!(db.append("phantom-a", 1, "manifest-a2")?, 2);
    drop(db);

    let full_log = std::fs::read(&wal)?;
    for cut in committed_end..=full_log.len() {
        std::fs::write(&wal, &full_log[..cut])?;
        let mut recovered = Catalog::open(&path)?;
        let history = recovered.rows()?;
        let (expected_version, expected_rows) = if cut == full_log.len() {
            (
                2,
                vec![
                    (1, "phantom-a", 1, "manifest-a1"),
                    (2, "phantom-b", 1, "manifest-b1"),
                    (3, "phantom-a", 2, "manifest-a2"),
                ],
            )
        } else {
            (1, vec![(1, "phantom-a", 1, "manifest-a1"), (2, "phantom-b", 1, "manifest-b1")])
        };
        assert_eq!(summary(&history), expected_rows, "cut at {cut}");
        assert_eq!(
            recovered.append("phantom-a", 0, "stale-after-crash").unwrap_err().to_string(),
            "stale revision",
            "cut at {cut}"
        );
        let next = recovered.append("phantom-a", expected_version, "manifest-post-recovery")?;
        assert_eq!(next, expected_version + 1, "cut at {cut}");
        drop(recovered);

        let mut reopened = Catalog::open(&path)?;
        let final_history = reopened.rows()?;
        assert_eq!(final_history.len(), expected_rows.len() + 1, "cut at {cut}");
        let last = final_history.values().next_back().unwrap();
        assert_eq!(last.subject, "phantom-a");
        assert_eq!(last.version, expected_version + 1);
        assert_eq!(last.reference, "manifest-post-recovery");
    }
    Ok(())
}

#[test]
fn cooperative_observer_sees_consistent_catalog_across_stale_rejection() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("catalog-observer");
    let key = [0x42u8; 32];

    let mut db = Catalog::create(&path)?;
    assert_eq!(db.append("phantom-a", 0, "manifest-a1")?, 1);
    let receipt_v1 = db.0.committed_snapshot_receipt(&key)?;

    assert_eq!(db.append("phantom-a", 0, "stale").unwrap_err().to_string(), "stale revision");

    let snap_v1 = CommittedSnapshot::open(&path, &receipt_v1, &key)?;
    let table_v1 = snap_v1.table("revisions").expect("revisions table in snapshot");
    let rows_v1: Vec<&[Value]> = table_v1.rows().map(|r| r.values.as_slice()).collect();
    assert_eq!(rows_v1.len(), 1);
    assert_eq!(
        rows_v1[0],
        &[
            Value::Integer(1),
            Value::Text("phantom-a".into()),
            Value::Integer(1),
            Value::Text("manifest-a1".into()),
        ]
    );

    assert_eq!(db.append("phantom-a", 1, "manifest-a2")?, 2);
    let receipt_v2 = db.0.committed_snapshot_receipt(&key)?;
    let snap_v2 = CommittedSnapshot::open(&path, &receipt_v2, &key)?;
    let table_v2 = snap_v2.table("revisions").expect("revisions table in v2 snapshot");
    let rows_v2: Vec<&[Value]> = table_v2.rows().map(|r| r.values.as_slice()).collect();
    assert_eq!(rows_v2.len(), 2);
    assert_eq!(
        rows_v2[1],
        &[
            Value::Integer(2),
            Value::Text("phantom-a".into()),
            Value::Integer(2),
            Value::Text("manifest-a2".into()),
        ]
    );
    Ok(())
}
