use kleio::{Connection, Value};
const WORKER_ROOT: &str = "KLEIO_EPHEMERAL_WITNESS_ROOT";
const WORKER_NONCE: &str = "KLEIO_EPHEMERAL_WITNESS_NONCE";
const MARKER: &str = ".kleio-ephemeral-witness";

fn worker(root: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "ephemeral_subprocess_worker", "--nocapture"])
        .current_dir(root)
        .env_remove(WORKER_ROOT)
        .env_remove(WORKER_NONCE);
    command
}

#[test]
fn ephemeral_open_never_reuses_historical_pid_file() {
    let root = tempfile::tempdir().unwrap();
    // Running all ignored tests directly must not create a fixture in the caller's cwd.
    let direct = worker(root.path()).output().unwrap();
    assert!(direct.status.success());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

    let nonce = uuid::Uuid::new_v4().to_string();
    std::fs::write(root.path().join(MARKER), &nonce).unwrap();
    let unrelated = tempfile::tempdir().unwrap();
    std::fs::write(unrelated.path().join("sentinel"), b"unrelated fixture").unwrap();
    let wrong_root = worker(unrelated.path())
        .env(WORKER_ROOT, root.path())
        .env(WORKER_NONCE, &nonce)
        .output()
        .unwrap();
    assert!(!wrong_root.status.success());
    assert_eq!(std::fs::read(unrelated.path().join("sentinel")).unwrap(), b"unrelated fixture");
    assert_eq!(std::fs::read_dir(unrelated.path()).unwrap().count(), 1);

    let output = worker(root.path())
        .env(WORKER_ROOT, root.path())
        .env(WORKER_NONCE, &nonce)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "subprocess fixture"]
fn ephemeral_subprocess_worker() {
    let (Some(root), Ok(nonce)) = (std::env::var_os(WORKER_ROOT), std::env::var(WORKER_NONCE))
    else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let metadata = std::fs::symlink_metadata(&root).unwrap();
    assert!(metadata.is_dir() && !metadata.file_type().is_symlink());
    assert_eq!(
        std::fs::canonicalize(&root).unwrap(),
        std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap()
    );
    let marker = root.join(MARKER);
    let metadata = std::fs::symlink_metadata(&marker).unwrap();
    assert!(metadata.is_file() && !metadata.file_type().is_symlink());
    assert_eq!(std::fs::read_to_string(marker).unwrap(), nonce);
    assert_eq!(
        std::fs::read_dir(&root).unwrap().count(),
        1,
        "worker requires a pristine parent-owned fixture directory"
    );
    let old = root.join(format!("temp_oxidb_{}_0.db", std::process::id()));
    let mut prior = Connection::open(&old).unwrap();
    prior.execute("CREATE TABLE old_table (id INTEGER)").unwrap();
    prior.execute("INSERT INTO old_table VALUES (9)").unwrap();
    drop(prior);
    let before = std::fs::read(&old).unwrap();
    let mut first = Connection::open_in_memory().unwrap();
    let mut second = Connection::open_in_memory().unwrap();
    for (db, label) in [(&mut first, "first"), (&mut second, "second")] {
        db.execute("CREATE TABLE fresh (id INTEGER PRIMARY KEY,name TEXT)").unwrap();
        db.execute(&format!("INSERT INTO fresh VALUES (1,'{label}')")).unwrap();
    }
    for (db, label) in [(&mut first, "first"), (&mut second, "second")] {
        let result = db.query_all("SELECT name FROM fresh WHERE id=1").unwrap();
        assert_eq!(result[0].values, vec![Value::Text(label.into())]);
        assert!(db.query_all("SELECT id FROM old_table").is_err());
    }
    drop(first);
    drop(second);
    assert_eq!(std::fs::read(old).unwrap(), before);
}
