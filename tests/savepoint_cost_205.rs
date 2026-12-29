//! Measure synchronous SQL calls only. No transaction decisions, setup, or
//! assertions in the timed region. Requested bytes include full resize targets.
#![cfg(not(target_arch = "wasm32"))]

use kleio::{Connection, Value};
use std::time::Instant;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;

fn sample(db: &mut Connection, sql: &str) -> (u128, usize, usize) {
    let (elapsed, (calls, bytes)) = thread_alloc::measure(|| {
        let start = Instant::now();
        db.execute(sql).unwrap();
        start.elapsed().as_nanos()
    });
    (elapsed, calls, bytes)
}

fn median(mut samples: Vec<(u128, usize, usize)>) -> (u128, usize, usize) {
    let mid = samples.len() / 2;
    samples.sort_unstable();
    let ns = samples[mid].0;
    samples.sort_unstable_by_key(|x| x.1);
    let calls = samples[mid].1;
    samples.sort_unstable_by_key(|x| x.2);
    (ns, calls, samples[mid].2)
}

fn run<const N: usize>(deltas: [usize; N], padding: usize) -> [u128; N] {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.execute("CREATE TABLE cost (id INTEGER PRIMARY KEY, v INTEGER)").unwrap();
    db.execute("INSERT INTO cost VALUES (1,0)").unwrap();
    if padding > 0 {
        db.execute("CREATE TABLE padding (id INTEGER PRIMARY KEY, val TEXT)").unwrap();
        db.execute(&format!("INSERT INTO padding VALUES (1,'{}')", "x".repeat(padding))).unwrap();
    }
    db.begin_transaction().unwrap();
    // Alternate the order to distribute filesystem stalls and CPU load
    // across both sizes.
    let mut samples = deltas.map(|_| (Vec::new(), Vec::new()));
    for i in 0..10 {
        for step in 0..N {
            let index = if i % 2 == 0 { step } else { N - 1 - step };
            let marker = sample(&mut db, "SAVEPOINT measure");
            for _ in 0..deltas[index] {
                db.execute("UPDATE cost SET v=1 WHERE id=1").unwrap();
            }
            let undo = sample(&mut db, "ROLLBACK TO measure");
            if i != 0 {
                samples[index].0.push(marker);
                samples[index].1.push(undo);
            }
            db.execute("RELEASE measure").unwrap();
            let row = db.query_first("SELECT v FROM cost WHERE id=1").unwrap().unwrap();
            assert_eq!(row.values, [Value::Integer(0)]);
        }
    }
    db.rollback().unwrap();
    let mut elapsed = [0; N];
    for (index, (create, rollback)) in samples.into_iter().enumerate() {
        let delta = deltas[index];
        let (create_ns, create_calls, create_bytes) = median(create);
        let (undo_ns, undo_calls, undo_bytes) = median(rollback);
        eprintln!("delta={delta} padding={padding} create_ns={create_ns} create_calls={create_calls} create_bytes={create_bytes} undo_ns={undo_ns} undo_calls={undo_calls} undo_bytes={undo_bytes}");
        assert!(create_bytes < 4096 && create_calls <= 32);
        assert!(undo_bytes < 4096 + 448 * delta && undo_calls <= 32 + 7 * delta);
        elapsed[index] = undo_ns;
    }
    elapsed
}

#[test]
fn delta_cost() {
    run([0], 1 << 20);
    run([1], 0);
    let [small, large] = run([64, 256], 0);
    // A coarse tripwire for quadratic growth, not a throughput SLA.
    assert!(large <= small * 12 + 500_000);
}

#[test]
fn warmed_plain_marker_allocates_only_for_long_names() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Connection::open_sql_transactional(dir.path()).unwrap();
    db.begin_transaction().unwrap();
    db.execute("SAVEPOINT warm").unwrap();
    db.execute("RELEASE warm").unwrap();
    // Spare stack capacity and no sequence metadata in this fixture.
    let (_, calls, bytes) = sample(&mut db, "SAVEPOINT sample_42");
    assert_eq!((calls, bytes), (0, 0));
    let name = "long_name_".repeat(8);
    let (_, calls, bytes) = sample(&mut db, &format!("SAVEPOINT {name}"));
    assert_eq!((calls, bytes), (1, name.len()));
    db.execute(&format!("ROLLBACK TO {}", name.to_ascii_uppercase())).unwrap();
    db.execute(&format!("RELEASE {name}")).unwrap();
    for quoted in ["\"odd Æ\"".to_owned(), format!("\"{name} Æ\"")] {
        db.execute(&format!("SAVEPOINT {quoted}")).unwrap();
        db.execute(&format!("ROLLBACK TO SAVEPOINT {quoted}")).unwrap();
        db.execute(&format!("RELEASE {quoted}")).unwrap();
    }
    db.execute("ROLLBACK TO SAMPLE_42").unwrap();
    db.rollback().unwrap();
}
