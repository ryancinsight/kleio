use kleio::{Connection, QueryResult, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn read(root: &Path, path: &Path, result: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let child = entry.path();
            let kind = entry.file_type().unwrap();
            assert!(!kind.is_symlink());
            result.insert(
                child.strip_prefix(root).unwrap().to_path_buf(),
                if kind.is_file() {
                    Some(if entry.file_name() == "writer.lock" {
                        assert_eq!(entry.metadata().unwrap().len(), 0);
                        vec![]
                    } else {
                        std::fs::read(&child).unwrap()
                    })
                } else {
                    None
                },
            );
            if kind.is_dir() {
                read(root, &child, result);
            }
        }
    }
    let mut result = BTreeMap::new();
    read(root, root, &mut result);
    result
}
fn seeded(profile: &Path) -> Connection {
    let mut db = Connection::open_transactional(profile).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'original')").unwrap();
    db
}
fn assert_row(db: &mut Connection) {
    let QueryResult::Data(ds) = db.query("SELECT id,name FROM records WHERE id=1").unwrap() else {
        panic!("missing data")
    };
    assert_eq!(ds.rows[0].values, vec![Value::Integer(1), Value::Text("original".into())]);
}
#[test]
fn leased_directory_cannot_be_opened_as_legacy_under_any_name() {
    let mut defects = Vec::new();
    for active in [false, true] {
        for name in ["rows.db", "other.db", "ROWS.DB", "indexes/other.db", "missing/sub/other.db"] {
            let dir = tempfile::tempdir().unwrap();
            let profile = dir.path().join("leased");
            let mut writer = Some(seeded(&profile));
            if !active {
                drop(writer.take());
            }
            let before = snapshot(&profile);
            let opened = Connection::open(profile.join(name));
            let succeeded = opened.is_ok();
            drop(opened);
            let intact = snapshot(&profile) == before;
            if succeeded || !intact {
                defects.push((active, name, succeeded, intact));
            }
            if intact {
                if let Some(ref mut live) = writer {
                    assert_row(live);
                }
                drop(writer);
                assert_row(&mut Connection::open_transactional(&profile).unwrap());
            }
        }
    }
    assert!(defects.is_empty(), "legacy profile admission failures: {defects:?}");
}
#[test]
fn unrelated_manifest_and_external_legacy_directory_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("leased");
    drop(seeded(&profile));
    let legacy = dir.path().join("legacy");
    std::fs::create_dir(&legacy).unwrap();
    std::fs::write(legacy.join("manifest"), b"UNRELATED application metadata\n").unwrap();
    let mut db = Connection::open(legacy.join("rows.db")).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'original')").unwrap();
    assert_row(&mut db);
    drop(db);
    assert_eq!(
        std::fs::read(legacy.join("manifest")).unwrap(),
        b"UNRELATED application metadata\n"
    );
    assert_row(&mut Connection::open_transactional(&profile).unwrap());
}

#[test]
fn future_profile_and_ambiguous_manifest_fail_before_writes() {
    let dir = tempfile::tempdir().unwrap();
    for (name, marker) in [
        ("future", b"KLEIO_SQL_TX_V99\n".as_slice()),
        ("v2", b"KLEIO_SQL_TX_V2_DECIMAL\n".as_slice()),
        ("interrupted_marker", b"KLEIO_SQL_TX".as_slice()),
    ] {
        let path = dir.path().join(name);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("manifest"), marker).unwrap();
        let before = snapshot(&path);
        assert!(Connection::open(path.join("any.db")).is_err());
        assert_eq!(snapshot(&path), before);
    }
    for (name, marker) in
        [("empty_marker", b"".as_slice()), ("short_marker", b"KLEIO_SQL".as_slice())]
    {
        let path = dir.path().join(name);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("manifest"), marker).unwrap();
        std::fs::write(path.join("writer.lock"), b"").unwrap();
        let before = snapshot(&path);
        assert!(Connection::open(path.join("any.db")).is_err());
        assert_eq!(snapshot(&path), before);
    }
    let path = dir.path().join("ambiguity");
    std::fs::create_dir_all(path.join("manifest")).unwrap();
    let before = snapshot(&path);
    assert!(Connection::open(path.join("any.db")).is_err());
    assert_eq!(snapshot(&path), before);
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

#[cfg(any(unix, windows))]
#[test]
fn lexical_and_canonical_directory_alias_ancestors_cannot_hide_a_profile() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("leased");
    drop(seeded(&profile));
    let before = snapshot(&profile);
    let external_alias = dir.path().join("alias-to-indexes");
    directory_alias(&profile.join("indexes"), &external_alias);
    let direct = Connection::open(external_alias.join("other.db"));
    let missing = Connection::open(external_alias.join("missing/sub/other.db"));
    remove_directory_alias(&external_alias);
    assert!(direct.is_err());
    assert!(missing.is_err());
    assert_eq!(snapshot(&profile), before);

    let unrelated = dir.path().join("unrelated");
    std::fs::create_dir(&unrelated).unwrap();
    let unrelated_before = snapshot(&unrelated);
    let internal_alias = profile.join("alias-to-outside");
    directory_alias(&unrelated, &internal_alias);
    let opened = Connection::open(internal_alias.join("other.db"));
    remove_directory_alias(&internal_alias);
    assert!(opened.is_err());
    assert_eq!(snapshot(&unrelated), unrelated_before);
    assert_eq!(snapshot(&profile), before);
    assert_row(&mut Connection::open_transactional(&profile).unwrap());
}

fn open_profile(version: u8, path: &Path) -> Result<Connection, kleio::OxidbError> {
    match version {
        1 => Connection::open_transactional(path),
        2 => Connection::open_decimal_transactional(path),
        3 => Connection::open_indexed_decimal_transactional(path),
        4 => Connection::open_sql_transactional(path),
        _ => unreachable!(),
    }
}
fn seed_profile(version: u8, path: &Path) -> Connection {
    let mut db = open_profile(version, path).unwrap();
    db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    db.execute("INSERT INTO records VALUES (1,'original')").unwrap();
    db
}
#[test]
fn leased_directory_cannot_be_nested_across_profile_versions() {
    let mut defects = Vec::new();
    for ancestor_version in 1..=3 {
        for child_version in 1..=3 {
            for active in [false, true] {
                for name in ["child", "indexes", "indexes/child", "missing/sub"] {
                    let dir = tempfile::tempdir().unwrap();
                    let profile = dir.path().join("ancestor");
                    let mut writer = Some(seed_profile(ancestor_version, &profile));
                    if !active {
                        drop(writer.take());
                    }
                    let before = snapshot(&profile);
                    let opened = open_profile(child_version, &profile.join(name));
                    let succeeded = opened.is_ok();
                    drop(opened);
                    let intact = snapshot(&profile) == before;
                    if succeeded || !intact {
                        defects.push((
                            ancestor_version,
                            child_version,
                            active,
                            name,
                            succeeded,
                            intact,
                        ));
                    }
                    if intact {
                        if let Some(ref mut live) = writer {
                            assert_row(live);
                        }
                        drop(writer);
                        assert_row(&mut open_profile(ancestor_version, &profile).unwrap());
                    }
                }
            }
        }
    }
    assert!(defects.is_empty(), "nested leased profile admission failures: {defects:?}");
}
#[cfg(any(unix, windows))]
#[test]
fn leased_profile_ancestor_aliases_do_not_admit_descendants() {
    let mut defects = Vec::new();
    for ancestor_version in 1..=3 {
        for child_version in 1..=3 {
            for active in [false, true] {
                for name in ["child", "missing/sub", ""] {
                    let dir = tempfile::tempdir().unwrap();
                    let profile = dir.path().join("ancestor");
                    let mut writer = Some(seed_profile(ancestor_version, &profile));
                    if !active {
                        drop(writer.take());
                    }
                    let before = snapshot(&profile);
                    let alias = dir.path().join("alias-to-indexes");
                    directory_alias(&profile.join("indexes"), &alias);
                    let opened = open_profile(child_version, &alias.join(name));
                    let succeeded = opened.is_ok();
                    drop(opened);
                    remove_directory_alias(&alias);
                    let intact = snapshot(&profile) == before;
                    if succeeded || !intact {
                        defects.push((
                            ancestor_version,
                            child_version,
                            active,
                            name,
                            succeeded,
                            intact,
                        ));
                    }
                    if intact {
                        if let Some(ref mut live) = writer {
                            assert_row(live);
                        }
                        drop(writer);
                        assert_row(&mut open_profile(ancestor_version, &profile).unwrap());
                    }
                }
            }
        }
    }
    assert!(defects.is_empty(), "alias nested leased profile admission failures: {defects:?}");
}
#[cfg(any(unix, windows))]
#[test]
fn lexical_profile_ancestor_cannot_be_hidden_by_outward_alias() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("ancestor");
    drop(seed_profile(3, &profile));
    let outer = dir.path().join("outside");
    std::fs::create_dir(&outer).unwrap();
    let original = snapshot(&outer);
    let before = snapshot(&profile);
    let alias = profile.join("outward-alias");
    directory_alias(&outer, &alias);
    let opened = Connection::open_indexed_decimal_transactional(alias.join("child"));
    let succeeded = opened.is_ok();
    drop(opened);
    let imported = Connection::migrate_vendor_logical_v1(
        include_bytes!("fixtures/logical-migration/v1/import-manifest.json"),
        include_bytes!("fixtures/logical-migration/v1/projection.expected.tsv"),
        alias.join("import"),
    )
    .is_ok();
    remove_directory_alias(&alias);
    assert!(!succeeded);
    assert!(!imported);
    assert_eq!(snapshot(&outer), original);
    assert_eq!(snapshot(&profile), before);
    assert_row(&mut open_profile(3, &profile).unwrap());
}
#[test]
fn valid_exact_profile_reopen_and_unrelated_parent_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("unrelated");
    std::fs::create_dir(&parent).unwrap();
    std::fs::write(parent.join("manifest"), b"UNRELATED application metadata\n").unwrap();
    for version in 1..=3 {
        let path = parent.join(format!("version{version}"));
        drop(seed_profile(version, &path));
        let old = snapshot(&path);
        assert_row(&mut open_profile(version, &path).unwrap());
        assert_eq!(snapshot(&path), old);
    }
    #[cfg(any(unix, windows))]
    {
        // The exact profile root reached through an unrelated parent alias
        // is not itself mistaken for a forbidden ancestor.
        let alias = dir.path().join("parent-alias");
        directory_alias(&parent, &alias);
        for version in 1..=3 {
            let name = format!("version{version}");
            let old = snapshot(&parent.join(&name));
            assert_row(&mut open_profile(version, &alias.join(&name)).unwrap());
            assert_eq!(snapshot(&parent.join(&name)), old);
        }
        remove_directory_alias(&alias);
    }
    assert_eq!(
        std::fs::read(parent.join("manifest")).unwrap(),
        b"UNRELATED application metadata\n"
    );
}

#[test]
fn import_destinations_cannot_be_nested_in_leased_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let source_path = source.join("rows.db");
    let mut legacy = Connection::open(&source_path).unwrap();
    legacy.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    legacy.execute("INSERT INTO records VALUES (1,'original')").unwrap();
    drop(legacy);
    let reviewed = dir.path().join("reviewed");
    std::fs::create_dir(&reviewed).unwrap();
    let reviewed_file = reviewed.join("snapshot.db");
    std::fs::copy(&source_path, &reviewed_file).unwrap();
    let original_source = std::fs::read(&reviewed_file).unwrap();
    let mut defects = Vec::new();
    for version in 1..=3 {
        for vendor in [false, true] {
            for active in [false, true] {
                for shape in ["direct", "index-child", "alias"] {
                    #[cfg(not(any(unix, windows)))]
                    if shape == "alias" {
                        continue;
                    }
                    let path = dir.path().join(format!("v{version}-{vendor}-{active}-{shape}"));
                    let mut writer = Some(seed_profile(version, &path));
                    if !active {
                        drop(writer.take());
                    }
                    let before = snapshot(&path);
                    #[cfg(any(unix, windows))]
                    let alias =
                        dir.path().join(format!("alias-{version}-{vendor}-{active}-{shape}"));
                    let destination = match shape {
                        "direct" => path.join("import"),
                        "index-child" => path.join("indexes/import"),
                        #[cfg(any(unix, windows))]
                        "alias" => {
                            directory_alias(&path.join("indexes"), &alias);
                            alias.join("import")
                        }
                        _ => unreachable!(),
                    };
                    let success = if vendor {
                        Connection::migrate_vendor_logical_v1(
                            include_bytes!("fixtures/logical-migration/v1/import-manifest.json"),
                            include_bytes!("fixtures/logical-migration/v1/projection.expected.tsv"),
                            &destination,
                        )
                        .is_ok()
                    } else {
                        Connection::migrate_reviewed_legacy_snapshot(&reviewed_file, &destination)
                            .is_ok()
                    };
                    let absent = !destination.exists();
                    #[cfg(any(unix, windows))]
                    if shape == "alias" {
                        remove_directory_alias(&alias);
                    }
                    let intact = snapshot(&path) == before;
                    if success || !intact || !absent {
                        defects.push((version, vendor, active, shape, success, intact, absent));
                    }
                    if intact {
                        if let Some(ref mut live) = writer {
                            assert_row(live);
                        }
                        drop(writer);
                        assert_row(&mut open_profile(version, &path).unwrap());
                    }
                }
            }
        }
    }
    assert_eq!(std::fs::read(&reviewed_file).unwrap(), original_source);
    assert!(defects.is_empty(), "nested import admission failures: {defects:?}");
}

#[test]
fn future_and_interrupted_enclosing_profiles_fail_before_child_creation() {
    let dir = tempfile::tempdir().unwrap();
    for (name, manifest, writer) in [
        ("future", b"KLEIO_SQL_TX_V99\n".as_slice(), false),
        ("partial", b"KLEIO_SQL".as_slice(), true),
    ] {
        let path = dir.path().join(name);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("manifest"), manifest).unwrap();
        if writer {
            std::fs::write(path.join("writer.lock"), b"").unwrap();
        }
        let before = snapshot(&path);
        for version in 1..=3 {
            assert!(open_profile(version, &path.join("child")).is_err());
        }
        assert!(Connection::migrate_vendor_logical_v1(
            include_bytes!("fixtures/logical-migration/v1/import-manifest.json"),
            include_bytes!("fixtures/logical-migration/v1/projection.expected.tsv"),
            path.join("import")
        )
        .is_err());
        assert_eq!(snapshot(&path), before);
    }
}

// Compare the whole typed scan independently of storage iteration order, then
// confirm every individual PK lookup returns exactly one matching row.
fn assert_exact_records(db: &mut Connection, expected: &[(i64, &str)]) {
    let mut scan: Vec<_> = db
        .query_all("SELECT id,name FROM records")
        .unwrap()
        .into_iter()
        .map(|row| row.values)
        .collect();
    scan.sort_by_key(|values| match values.as_slice() {
        [Value::Integer(id), Value::Text(_)] => *id,
        _ => panic!("unexpected typed scan row: {values:?}"),
    });
    let values = |(id, name): &(i64, &str)| vec![Value::Integer(*id), Value::Text((*name).into())];
    assert_eq!(scan, expected.iter().map(values).collect::<Vec<_>>());
    for row in expected {
        let actual: Vec<_> = db
            .query_all(&format!("SELECT id,name FROM records WHERE id={}", row.0))
            .unwrap()
            .into_iter()
            .map(|row| row.values)
            .collect();
        assert_eq!(actual, vec![values(row)], "PK {} must return exactly one row", row.0);
    }
    assert!(db.query_all("SELECT id,name FROM records WHERE id=999").unwrap().is_empty());
}

fn assert_rejected_without_writes(path: &Path) {
    let before = snapshot(path);
    for version in 1..=4 {
        assert!(open_profile(version, path).is_err(), "accepted damaged profile as v{version}");
        assert_eq!(snapshot(path), before, "v{version} rewrote rejected profile");
    }
    for name in ["rows.db", "nested/other.db"] {
        assert!(Connection::open(path.join(name)).is_err(), "legacy accepted {name}");
        assert_eq!(snapshot(path), before, "legacy rewrote rejected profile");
    }
}

#[test]
fn damaged_profiles_cannot_turn_into_empty_or_legacy_databases() {
    let original = [(1, "original"), (3, "retained")];
    let continued = [(1, "original"), (2, "continued"), (3, "retained")];
    for version in 1..=4 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leased");
        let mut writer = seed_profile(version, &path);
        writer.execute("INSERT INTO records VALUES (3,'retained')").unwrap();
        assert_exact_records(&mut writer, &original);
        drop(writer);
        let established = snapshot(&path);
        for missing in ["rows.db.wal", "manifest"] {
            let target = path.join(missing);
            let saved = dir.path().join("saved");
            std::fs::rename(&target, &saved).unwrap();
            let saved_bytes = std::fs::read(&saved).unwrap();
            assert_rejected_without_writes(&path);
            if missing == "manifest" {
                std::fs::write(&target, b"foreign").unwrap();
                assert_rejected_without_writes(&path);
                std::fs::remove_file(&target).unwrap();
            }
            assert_eq!(std::fs::read(&saved).unwrap(), saved_bytes);
            std::fs::rename(saved, target).unwrap();
            assert_eq!(snapshot(&path), established);
            assert_exact_records(&mut open_profile(version, &path).unwrap(), &original);
            assert_eq!(snapshot(&path), established);
        }
        // Neither a legacy-looking snapshot nor an unknown index file may
        // authorize a profile rewrite/checkpoint. Use only synthetic bytes.
        for sidecar in ["rows.db", "indexes/foreign.idx"] {
            let foreign = path.join(sidecar);
            std::fs::write(&foreign, b"synthetic foreign sidecar").unwrap();
            assert_rejected_without_writes(&path);
            assert_eq!(std::fs::read(&foreign).unwrap(), b"synthetic foreign sidecar");
            std::fs::remove_file(foreign).unwrap();
            assert_eq!(snapshot(&path), established);
            assert_exact_records(&mut open_profile(version, &path).unwrap(), &original);
        }
        let mut db = open_profile(version, &path).unwrap();
        db.execute("INSERT INTO records VALUES (2,'continued')").unwrap();
        drop(db);
        let committed = snapshot(&path);
        assert_exact_records(&mut open_profile(version, &path).unwrap(), &continued);
        assert_eq!(snapshot(&path), committed);
    }
}

#[test]
fn checkpointed_profiles_reject_displaced_authority_and_recover_after_restore() {
    let expected = [(1, "original"), (2, "after checkpoint")];
    for version in 1..=4 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("checkpointed");
        let mut db = seed_profile(version, &path);
        let receipt = db.checkpoint().unwrap();
        assert!(receipt.checkpoint_bytes > 0);
        db.execute("INSERT INTO records VALUES (2,'after checkpoint')").unwrap();
        drop(db);
        let established = snapshot(&path);
        // The checkpoint covers row 1, not the subsequently committed row 2.
        // A valid checkpoint must not authorize recreating an absent WAL.
        for name in ["rows.db.wal", "manifest"] {
            let source = path.join(name);
            let saved = dir.path().join("saved");
            std::fs::rename(&source, &saved).unwrap();
            let original = std::fs::read(&saved).unwrap();
            assert_rejected_without_writes(&path);
            assert_eq!(std::fs::read(&saved).unwrap(), original);
            std::fs::rename(&saved, &source).unwrap();
            assert_eq!(snapshot(&path), established);
            assert_exact_records(&mut open_profile(version, &path).unwrap(), &expected);
            assert_eq!(snapshot(&path), established);
        }
        let mut db = open_profile(version, &path).unwrap();
        db.execute("INSERT INTO records VALUES (3,'continued')").unwrap();
        drop(db);
        assert_exact_records(
            &mut open_profile(version, &path).unwrap(),
            &[(1, "original"), (2, "after checkpoint"), (3, "continued")],
        );
    }
}

#[test]
fn incomplete_initialization_with_wal_remains_unadmitted() {
    let dir = tempfile::tempdir().unwrap();
    // Synthetic directory states, not a simulation of physical power failure.
    // The empty WAL reflects eager creation; arbitrary nonempty bytes are
    // retained alongside it as a distinct rejection/no-rewrite control.
    for (i, marker) in [None, Some(b"KLEIO_SQL".as_slice()), Some(b"KLEIO_SQL_TX_V1".as_slice())]
        .into_iter()
        .enumerate()
    {
        for (j, wal) in
            [b"".as_slice(), b"synthetic unfinished payload".as_slice()].into_iter().enumerate()
        {
            let path = dir.path().join(format!("interrupted-{i}-{j}"));
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("writer.lock"), b"").unwrap();
            std::fs::write(path.join("rows.db.wal"), wal).unwrap();
            if let Some(marker) = marker {
                std::fs::write(path.join("manifest"), marker).unwrap();
            }
            assert_rejected_without_writes(&path);
        }
    }
}

#[test]
fn lock_only_initialization_can_retry_without_ambiguous_wal() {
    for version in 1..=4 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock-only");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("writer.lock"), b"").unwrap();
        drop(open_profile(version, &path).unwrap());
        assert_eq!(std::fs::read(path.join("rows.db.wal")).unwrap(), b"");
        let initialized = snapshot(&path);
        drop(open_profile(version, &path).unwrap());
        assert_eq!(snapshot(&path), initialized);
        let mut db = open_profile(version, &path).unwrap();
        db.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, name TEXT)").unwrap();
        db.execute("INSERT INTO records VALUES (1,'original')").unwrap();
        drop(db);
        assert_exact_records(&mut open_profile(version, &path).unwrap(), &[(1, "original")]);
    }
}

#[test]
fn fresh_empty_profiles_establish_their_wal_before_reopen() {
    for version in 1..=4 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leased");
        drop(open_profile(version, &path).unwrap());
        let wal = path.join("rows.db.wal");
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        drop(open_profile(version, &path).unwrap());
        std::fs::remove_file(&wal).unwrap();
        let before = snapshot(&path);
        assert!(open_profile(version, &path).is_err());
        assert_eq!(snapshot(&path), before);
    }
}
