use kleio::{Connection, OxidbError, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn assert_reserved_profile<T>(result: Result<T, OxidbError>, context: &str) {
    match result {
        Err(OxidbError::Storage(message)) => {
            assert_eq!(message, "Reserved transactional profile markers", "{context}");
        }
        Err(other) => panic!("{context}: unexpected admission error: {other}"),
        Ok(_) => panic!("{context}: admitted a reserved transactional profile"),
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            assert!(!kind.is_symlink());
            let bytes = if kind.is_dir() {
                walk(root, &path, out);
                None
            } else if entry.file_name() == "writer.lock" {
                // The zero-length OS lock marker contains no payload.
                assert_eq!(entry.metadata().unwrap().len(), 0);
                Some(Vec::new())
            } else {
                assert!(kind.is_file());
                Some(fs::read(&path).unwrap())
            };
            out.insert(path.strip_prefix(root).unwrap().into(), bytes);
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[cfg(unix)]
fn directory_alias(target: &Path, alias: &Path) {
    std::os::unix::fs::symlink(target, alias).unwrap();
}

#[cfg(windows)]
fn directory_alias(target: &Path, alias: &Path) {
    if std::os::windows::fs::symlink_dir(target, alias).is_ok() {
        return;
    }
    // A junction does not require the symlink privilege of Windows hosted CI.
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:KLEIO_TEST_LINK -Target $env:KLEIO_TEST_TARGET | Out-Null"])
        .env("KLEIO_TEST_LINK", alias)
        .env("KLEIO_TEST_TARGET", target)
        .output().unwrap();
    assert!(output.status.success(), "{:?}", String::from_utf8_lossy(&output.stderr));
}

#[cfg(unix)]
fn remove_directory_alias(alias: &Path) {
    std::fs::remove_file(alias).unwrap();
}
#[cfg(windows)]
fn remove_directory_alias(alias: &Path) {
    std::fs::remove_dir(alias).unwrap();
}

fn open_profile(version: u8, path: &Path) -> Connection {
    match version {
        1 => Connection::open_transactional(path),
        2 => Connection::open_decimal_transactional(path),
        3 => Connection::open_indexed_decimal_transactional(path),
        4 => Connection::open_sql_transactional(path),
        _ => unreachable!(),
    }
    .unwrap()
}

fn assert_records(db: &mut Connection, expected: &[(i64, &str)]) {
    let row = |&(id, name): &(i64, &str)| vec![Value::Integer(id), Value::Text(name.into())];
    let mut actual: Vec<_> = db
        .query_all("SELECT id,name FROM records")
        .unwrap()
        .into_iter()
        .map(|r| r.values)
        .collect();
    actual.sort_by_key(|r| match r.as_slice() {
        [Value::Integer(id), Value::Text(_)] => *id,
        _ => panic!("unexpected row {r:?}"),
    });
    assert_eq!(actual, expected.iter().map(row).collect::<Vec<_>>());
    for r in expected {
        let found: Vec<_> = db
            .query_all(&format!("SELECT id,name FROM records WHERE id={}", r.0))
            .unwrap()
            .into_iter()
            .map(|r| r.values)
            .collect();
        assert_eq!(found, vec![row(r)]);
    }
    assert!(db.query_all("SELECT id,name FROM records WHERE id=99").unwrap().is_empty());
}

#[test]
fn checkpoint_remnant_excludes_legacy_and_nested_import_then_restores_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let reviewed = dir.path().join("reviewed");
    fs::create_dir(&reviewed).unwrap();
    let source = reviewed.join("snapshot.db");
    {
        let mut db = Connection::open(&source).unwrap();
        db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
        db.execute("INSERT INTO records VALUES (10,'reviewed')").unwrap();
    }
    // Legacy import requires a detached reviewed snapshot; preserve its source.
    let detached = dir.path().join("detached");
    fs::create_dir(&detached).unwrap();
    let reviewed_file = detached.join("snapshot.db");
    fs::copy(&source, &reviewed_file).unwrap();
    let reviewed_bytes = fs::read(&reviewed_file).unwrap();
    // Show that both import inputs are admissible away from the damaged root.
    Connection::migrate_reviewed_legacy_snapshot(
        &reviewed_file,
        dir.path().join("valid-legacy-import"),
    )
    .unwrap();
    Connection::migrate_vendor_logical_v1(
        include_bytes!("fixtures/logical-migration/v1/import-manifest.json"),
        include_bytes!("fixtures/logical-migration/v1/projection.expected.tsv"),
        dir.path().join("valid-vendor-import"),
    )
    .unwrap();
    assert_eq!(fs::read(&reviewed_file).unwrap(), reviewed_bytes);

    for version in 1..=4 {
        for corrupt_manifest in [false, true] {
            let path = dir.path().join(format!("v{version}-{corrupt_manifest}"));
            let mut writer = open_profile(version, &path);
            writer.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
            writer.execute("INSERT INTO records VALUES (1,'checkpoint')").unwrap();
            let receipt = writer.checkpoint().unwrap();
            assert!(receipt.checkpoint_bytes > 0);
            writer.execute("INSERT INTO records VALUES (2,'wal suffix')").unwrap();
            drop(writer);
            let established = snapshot(&path);
            assert!(fs::metadata(path.join("rows.db.wal")).unwrap().len() > 0);
            let wal = dir.path().join("saved-wal");
            let manifest = dir.path().join("saved-manifest");
            fs::rename(path.join("rows.db.wal"), &wal).unwrap();
            fs::rename(path.join("manifest"), &manifest).unwrap();
            let wal_bytes = fs::read(&wal).unwrap();
            let manifest_bytes = fs::read(&manifest).unwrap();
            if corrupt_manifest {
                fs::write(path.join("manifest"), b"unrelated-looking corruption").unwrap();
            }
            let damaged = snapshot(&path);
            for name in ["rows.db", "child/rows.db"] {
                let result = Connection::open(path.join(name));
                assert_reserved_profile(result, &format!("v{version} damaged profile: {name}"));
                assert_eq!(snapshot(&path), damaged);
            }
            assert_reserved_profile(
                Connection::open_transactional(path.join("nested")),
                "nested transactional",
            );
            assert_eq!(snapshot(&path), damaged);
            assert_reserved_profile(
                Connection::migrate_reviewed_legacy_snapshot(
                    &reviewed_file,
                    path.join("legacy-import"),
                ),
                "nested reviewed import",
            );
            assert_eq!(snapshot(&path), damaged);
            assert_reserved_profile(
                Connection::migrate_vendor_logical_v1(
                    include_bytes!("fixtures/logical-migration/v1/import-manifest.json"),
                    include_bytes!("fixtures/logical-migration/v1/projection.expected.tsv"),
                    path.join("vendor-import"),
                ),
                "nested vendor import",
            );
            assert_eq!(snapshot(&path), damaged);
            #[cfg(any(unix, windows))]
            {
                // Check both the damaged root itself and an alias whose
                // canonical ancestors (rather than lexical ones) expose it.
                for target in [path.clone(), path.join("indexes")] {
                    let alias = dir.path().join("damaged-alias");
                    directory_alias(&target, &alias);
                    let legacy = Connection::open(alias.join("alias-child/rows.db"));
                    let reviewed = Connection::migrate_reviewed_legacy_snapshot(
                        &reviewed_file,
                        alias.join("alias-import"),
                    );
                    let vendor = Connection::migrate_vendor_logical_v1(
                        include_bytes!("fixtures/logical-migration/v1/import-manifest.json"),
                        include_bytes!("fixtures/logical-migration/v1/projection.expected.tsv"),
                        alias.join("alias-vendor"),
                    );
                    remove_directory_alias(&alias);
                    assert_reserved_profile(legacy, "alias legacy open");
                    assert_reserved_profile(reviewed, "alias reviewed import");
                    assert_reserved_profile(vendor, "alias vendor import");
                    assert!(!target.join("alias-child").exists());
                    assert!(!target.join("alias-import").exists());
                    assert!(!target.join("alias-vendor").exists());
                    assert_eq!(snapshot(&path), damaged);
                }
            }
            assert_eq!(fs::read(&reviewed_file).unwrap(), reviewed_bytes);
            assert_eq!(fs::read(&wal).unwrap(), wal_bytes);
            assert_eq!(fs::read(&manifest).unwrap(), manifest_bytes);
            if corrupt_manifest {
                fs::remove_file(path.join("manifest")).unwrap();
            }
            fs::rename(wal, path.join("rows.db.wal")).unwrap();
            fs::rename(manifest, path.join("manifest")).unwrap();
            assert_eq!(snapshot(&path), established);
            let mut reopened = open_profile(version, &path);
            assert_records(&mut reopened, &[(1, "checkpoint"), (2, "wal suffix")]);
            drop(reopened);
            assert_eq!(snapshot(&path), established);
            let mut reopened = open_profile(version, &path);
            reopened.execute("INSERT INTO records VALUES (3,'continued')").unwrap();
            drop(reopened);
            assert_records(
                &mut open_profile(version, &path),
                &[(1, "checkpoint"), (2, "wal suffix"), (3, "continued")],
            );
        }
    }
}

#[test]
fn each_checkpoint_marker_with_writer_lock_excludes_legacy_admission() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["checkpoint.snap", "checkpoint.snap.tmp", "rows.db.wal.next"] {
        for corrupt_manifest in [false, true] {
            let path = dir.path().join(format!("{name}-{corrupt_manifest}"));
            fs::create_dir(&path).unwrap();
            fs::write(path.join("writer.lock"), []).unwrap();
            fs::write(path.join(name), b"partial or complete checkpoint artifact").unwrap();
            if corrupt_manifest {
                fs::write(path.join("manifest"), b"unrecognized").unwrap();
            }
            let before = snapshot(&path);
            assert_reserved_profile(Connection::open(path.join("other.db")), name);
            assert_eq!(snapshot(&path), before);
        }
    }
}

#[test]
fn isolated_marker_and_unrelated_manifest_do_not_exclude_legacy() {
    let dir = tempfile::tempdir().unwrap();
    for (index, name) in
        ["writer.lock", "rows.db.wal", "checkpoint.snap", "checkpoint.snap.tmp", "rows.db.wal.next"]
            .into_iter()
            .enumerate()
    {
        let path = dir.path().join(format!("control-{index}"));
        fs::create_dir(&path).unwrap();
        fs::write(path.join(name), []).unwrap();
        fs::write(path.join("manifest"), b"unrelated metadata").unwrap();
        let db_path = path.join("other.db");
        let mut db = Connection::open(&db_path).unwrap();
        db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
        db.execute("INSERT INTO records VALUES (1,'legacy')").unwrap();
        drop(db);
        assert_records(&mut Connection::open(&db_path).unwrap(), &[(1, "legacy")]);
        assert_eq!(fs::read(path.join(name)).unwrap(), b"");
        assert_eq!(fs::read(path.join("manifest")).unwrap(), b"unrelated metadata");
    }
}
