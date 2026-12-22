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
