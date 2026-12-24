//! Offline OpenSDT consumer contract. Only synthetic IDs and opaque revision
//! references cross the SQL boundary. RITK owns asset decoding and verification.
use anyhow::{bail, ensure, Result};
use kleio::{Connection, Value};
use std::collections::BTreeMap;
use std::path::Path;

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

    fn rows(&mut self) -> Result<BTreeMap<i64, Revision>> {
        let mut entries = BTreeMap::new();
        for row in self.0.query_all("SELECT * FROM revisions")? {
            let [Value::Integer(key), Value::Text(subject), Value::Integer(version), Value::Text(asset)] =
                row.values.as_slice()
            else {
                bail!("invalid catalog types")
            };
            ensure!(*key > 0 && *version > 0 && !subject.is_empty() && !asset.is_empty());
            ensure!(entries
                .insert(
                    *key,
                    Revision {
                        subject: subject.clone(),
                        version: *version,
                        reference: asset.clone()
                    }
                )
                .is_none());
        }
        let mut latest = BTreeMap::new();
        for item in entries.values() {
            let last = latest.entry(&item.subject).or_insert(0_i64);
            ensure!(last.checked_add(1) == Some(item.version), "invalid revision sequence");
            *last = item.version;
        }
        Ok(entries)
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
    let mut db = Catalog(Connection::open_transactional(path)?);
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
