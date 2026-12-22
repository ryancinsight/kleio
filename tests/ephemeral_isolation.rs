use kleio::{Connection, Value};
#[test]
fn ephemeral_open_never_reuses_historical_pid_file() {
    let root = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "ephemeral_subprocess_worker", "--nocapture"])
        .current_dir(root.path())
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
    let old =
        std::env::current_dir().unwrap().join(format!("temp_oxidb_{}_0.db", std::process::id()));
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
